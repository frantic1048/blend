//! Concrete-syntax edits for literal arrays. Matching is deliberately stable:
//! exact values first, then same-key pairs, then remaining non-pair values in
//! occurrence order. Leading trivia and inline comments travel with an element;
//! comments after the last element stay with the array's closing bracket.
use std::ops::Range;

use nickel_lang_parser::{
    ErrorTolerantParser,
    ast::{Ast, AstAlloc, Node, StringChunk, primop::PrimOp},
    files::Files,
    grammar,
    lexer::Lexer,
};
use serde_json::Value;

use super::ast_utils::{FieldEdit, json_to_nickel, surgical_rewrite_with_structure};
use super::key_path::KeyPath;

/// Return a replacement for an array leaf, or None rather than erasing logic.
/// Other leaf types retain the existing serializer behavior.
pub(super) fn replacement(
    source: &str,
    expected: Option<&Value>,
    target: &Value,
    indent: usize,
) -> Option<String> {
    // The evaluated current value identifies non-array leaves without adding
    // a new standalone-parse requirement to their existing serializer path.
    if expected.is_some_and(|value| !value.is_array()) {
        return Some(json_to_nickel(target, indent));
    }
    let alloc = AstAlloc::new();
    let mut files = Files::empty();
    let id = files.add("value.ncl", source);
    let ast = grammar::TermParser::new()
        .parse_strict(&alloc, id, Lexer::new(source))
        .ok()?;
    if matches!(ast.node, Node::Array(_)) {
        let current = literal_value(&ast)?;
        if expected.is_some_and(|value| !values_equal(value, &current)) {
            return None;
        }
        let result = rewrite_literal(source, &current, target, indent)?;
        let result_id = files.add("rewritten.ncl", result.as_str());
        let rewritten = grammar::TermParser::new()
            .parse_strict(&alloc, result_id, Lexer::new(&result))
            .ok()?;
        values_equal(&literal_value(&rewritten)?, target).then_some(result)
    } else if expected.is_some() {
        // A current array must correspond to a literal array span. Never
        // flatten a different declaration if the source map disagrees.
        None
    } else {
        Some(json_to_nickel(target, indent))
    }
}

/// Validate the entire literal, including unchanged children, before any edit.
/// Field metadata, interpolation, includes, dynamic keys and expressions can
/// change its meaning and must not be flattened to evaluated JSON.
fn literal_value(ast: &Ast<'_>) -> Option<Value> {
    match &ast.node {
        Node::Null => Some(Value::Null),
        Node::Bool(b) => Some(Value::Bool(*b)),
        Node::Number(n) => number_value(n),
        // The parser desugars unary minus to subtraction from a synthetic
        // zero. Accept only that form applied to a numeric literal, not
        // arbitrary subtraction or another computed expression.
        Node::PrimOpApp {
            op: PrimOp::Sub,
            args,
        } if args.len() == 2 => match (&args[0].node, &args[1].node) {
            (Node::Number(zero), Node::Number(number))
                if args[0].pos.into_opt().is_none() && **zero == 0 =>
            {
                number_value(&-(*number))
            }
            _ => None,
        },
        Node::String(s) => Some(Value::String((*s).to_owned())),
        Node::StringChunks(chunks) => {
            let mut s = String::new();
            for chunk in *chunks {
                match chunk {
                    StringChunk::Literal(part) => s.push_str(part),
                    _ => return None,
                }
            }
            Some(Value::String(s))
        }
        Node::Array(items) => items
            .iter()
            .map(literal_value)
            .collect::<Option<Vec<_>>>()
            .map(Value::Array),
        Node::Record(record) if record.includes.is_empty() && !record.open => {
            let mut values = serde_json::Map::new();
            for field in record.field_defs {
                if !field.metadata.is_empty() {
                    return None;
                }
                let key = field.path_as_ident()?.label().to_string();
                if values
                    .insert(key, literal_value(field.value.as_ref()?)?)
                    .is_some()
                {
                    return None;
                }
            }
            Some(Value::Object(values))
        }
        _ => None,
    }
}

fn number_value(number: &nickel_lang_parser::ast::Number) -> Option<Value> {
    #[derive(serde::Serialize)]
    struct Number<'a>(
        #[serde(serialize_with = "nickel_lang_core::serialize::serialize_num")]
        &'a nickel_lang_parser::ast::Number,
    );
    serde_json::to_value(Number(number)).ok()
}

/// Nickel has one numeric type; JSON's integer/float storage distinction must
/// not cause false mismatches. Compare exact rational values to avoid rounding
/// large integers through f64 (e.g. 2^53 + 1 must not equal 2^53).
fn values_equal(left: &Value, right: &Value) -> bool {
    fn number(number: &serde_json::Number) -> Option<nickel_lang_parser::ast::Number> {
        if let Some(value) = number.as_i64() {
            Some(value.into())
        } else if let Some(value) = number.as_u64() {
            Some(value.into())
        } else {
            nickel_lang_parser::ast::Number::try_from(number.as_f64()?).ok()
        }
    }
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => {
            a == b || number(a).zip(number(b)).is_some_and(|(a, b)| a == b)
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| values_equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| values_equal(value, other)))
        }
        _ => left == right,
    }
}

fn parse(source: &str) -> Option<tree_sitter::Tree> {
    let mut parser = tree_sitter::Parser::new();
    parser
        .set_language(&tree_sitter_nickel::LANGUAGE.into())
        .ok()?;
    let tree = parser.parse(source, None)?;
    (!tree.root_node().has_error()).then_some(tree)
}

fn array_node(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    let mut cursor = node.walk();
    if node.kind() == "atom" && node.children(&mut cursor).any(|c| c.kind() == "[") {
        return Some(node);
    }
    // The caller has already validated a literal array, so wrappers cannot
    // hide a function, merge, or other expression containing an unrelated array.
    let mut cursor = node.walk();
    node.named_children(&mut cursor).find_map(array_node)
}

fn rewrite_literal(source: &str, current: &Value, target: &Value, indent: usize) -> Option<String> {
    if values_equal(current, target) {
        return Some(source.to_owned());
    }
    match (current, target) {
        (Value::Array(old), Value::Array(new)) => rewrite_array(source, old, new, indent),
        (Value::Object(old), Value::Object(new)) => {
            let structure = super::structure_map::literal_record_structure(source).ok()?;
            let mut leaves = Vec::new();
            let mut edits = Vec::new();
            for (key, value) in new {
                let path = KeyPath::root().child(key.clone());
                if let Some(previous) = old.get(key) {
                    if values_equal(previous, value) {
                        continue;
                    }
                    let field = structure.find_field(&path)?;
                    let replacement = rewrite_literal(
                        &source[field.value_range.clone()],
                        previous,
                        value,
                        indent + 1,
                    )?;
                    // Apply nested replacements ourselves so record-valued array
                    // elements preserve their own comments and layout too.
                    leaves.push((field.value_range.clone(), replacement));
                } else {
                    edits.push(FieldEdit::Insert {
                        path,
                        value: value.clone(),
                    });
                }
            }
            for key in old.keys().filter(|key| !new.contains_key(*key)) {
                edits.push(FieldEdit::Delete {
                    path: KeyPath::root().child(key.clone()),
                });
            }
            // Apply value ranges first, then reparse for insert/delete because
            // nested replacements may have shifted the structural offsets.
            let mut result = source.to_owned();
            leaves.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
            for (range, text) in leaves {
                result.replace_range(range, &text);
            }
            if !edits.is_empty() {
                let structure = super::structure_map::literal_record_structure(&result).ok()?;
                let outcome = surgical_rewrite_with_structure(
                    &result,
                    &structure,
                    &[],
                    &edits,
                    indent,
                    Some(current),
                )
                .ok()?;
                if !outcome.unapplied.is_empty() {
                    return None;
                }
                result = outcome.new_source;
            }
            Some(result)
        }
        _ => {
            // CST literal tokens exclude grouping parentheses and retain their
            // surrounding trivia when only the scalar value changes.
            fn scalar(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
                // Include the minus operator when replacing a signed number;
                // selecting only num_literal would retain the previous sign.
                if node.kind() == "infix_expr"
                    && node
                        .child_by_field_name("op")
                        .is_some_and(|op| op.kind() == "-")
                    && node.child_by_field_name("t").is_some()
                {
                    return Some(node);
                }
                if matches!(node.kind(), "str_chunks" | "num_literal" | "bool" | "null") {
                    return Some(node);
                }
                let mut cursor = node.walk();
                node.children(&mut cursor).find_map(scalar)
            }
            let tree = parse(source)?;
            fn record(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
                if node.kind() == "uni_record" {
                    return Some(node);
                }
                let mut cursor = node.walk();
                node.named_children(&mut cursor).find_map(record)
            }
            let node = if current.is_array() {
                array_node(tree.root_node())
            } else if current.is_object() {
                record(tree.root_node())
            } else {
                scalar(tree.root_node())
            };
            let range = node.map(|node| node.byte_range());
            let mut result = source.to_owned();
            result.replace_range(
                range.unwrap_or(0..source.len()),
                &json_to_nickel(target, indent),
            );
            Some(result)
        }
    }
}

struct Element<'a> {
    range: Range<usize>,
    leading: &'a str,
    before_comma: &'a str,
    has_comma: bool,
    trailing: &'a str,
}

fn pair_key(value: &Value) -> Option<&str> {
    let pair = value.as_array()?;
    (pair.len() == 2).then(|| pair[0].as_str()).flatten()
}

/// Exact duplicates are consumed in original occurrence order. Among remaining
/// pairs, only equal keys correspond; unmatched keys are deletions/insertions.
/// Other values correspond by remaining occurrence order. This preserves moves
/// without confusing repeated configuration keys with record fields.
fn correspondence(old: &[Value], new: &[Value]) -> Vec<Option<usize>> {
    let mut used = vec![false; old.len()];
    let mut matched = vec![None; new.len()];
    for (j, value) in new.iter().enumerate() {
        if let Some(i) = old
            .iter()
            .enumerate()
            .position(|(i, v)| !used[i] && values_equal(v, value))
        {
            used[i] = true;
            matched[j] = Some(i);
        }
    }
    for (j, value) in new
        .iter()
        .enumerate()
        .filter(|(j, _)| matched[*j].is_none())
        .collect::<Vec<_>>()
    {
        if let Some(i) = old.iter().enumerate().position(|(i, previous)| {
            !used[i]
                && match (pair_key(previous), pair_key(value)) {
                    (Some(a), Some(b)) => a == b,
                    (None, None) => true,
                    _ => false,
                }
        }) {
            used[i] = true;
            matched[j] = Some(i);
        }
    }
    matched
}

fn rewrite_array(source: &str, old: &[Value], new: &[Value], indent: usize) -> Option<String> {
    let tree = parse(source)?;
    let array = array_node(tree.root_node())?;
    let mut cursor = array.walk();
    let children: Vec<_> = array.children(&mut cursor).collect();
    let terms: Vec<_> = children.iter().filter(|n| n.kind() == "term").collect();
    if terms.len() != old.len() {
        return None;
    }
    let open = children.iter().find(|n| n.kind() == "[")?.end_byte();
    let close = children.iter().find(|n| n.kind() == "]")?.start_byte();
    let mut elements = Vec::new();
    let mut boundary = open;
    let mut trailing_comma = false;
    for (i, term) in terms.iter().enumerate() {
        let limit = terms.get(i + 1).map_or(close, |n| n.start_byte());
        let comma = children.iter().find(|n| {
            n.kind() == "," && n.start_byte() >= term.end_byte() && n.end_byte() <= limit
        });
        trailing_comma = comma.is_some();
        let comma_end = comma.map_or(term.end_byte(), |n| n.end_byte());
        let inline_end = children
            .iter()
            .filter(|n| {
                n.kind() == "comment" && n.start_byte() >= comma_end && n.end_byte() <= limit
            })
            .find(|n| !source[comma_end..n.start_byte()].contains('\n'))
            .map_or(comma_end, |n| n.end_byte());
        elements.push(Element {
            range: term.byte_range(),
            leading: &source[boundary..term.start_byte()],
            before_comma: &source
                [term.end_byte()..comma.map_or(term.end_byte(), |n| n.start_byte())],
            has_comma: comma.is_some(),
            trailing: &source[comma_end..inline_end],
        });
        boundary = inline_end;
    }
    // Once every element is removed, canonicalize a whitespace-only interior
    // to Nickel's `[]` style. Footer comments still belong to the array.
    if new.is_empty() && source[boundary..close].trim().is_empty() {
        return Some(format!("{}{}", &source[..open], &source[close..]));
    }
    // Identical duplicates whose multiplicity changes have no unique survivor
    // to own their comments. Refuse the entire array instead of guessing.
    for value in old {
        let before = old.iter().filter(|v| values_equal(v, value)).count();
        let after = new.iter().filter(|v| values_equal(v, value)).count();
        if before > 1 && after > 0 && before != after {
            return None;
        }
    }
    let mapping = correspondence(old, new);
    // For pure modifications, preserve every delimiter/trivia byte, including
    // optional commas, parentheses and unusual indentation.
    if mapping.len() == old.len() && mapping.iter().enumerate().all(|(i, m)| *m == Some(i)) {
        let mut result = source.to_owned();
        for (i, elem) in elements.iter().enumerate().rev() {
            let text = rewrite_literal(&source[elem.range.clone()], &old[i], &new[i], indent + 1)?;
            result.replace_range(elem.range.clone(), &text);
        }
        return Some(result);
    }
    let multiline = source[open..close].contains('\n');
    let element_indent = elements
        .first()
        .map(|e| {
            let prefix = &source[..e.range.start];
            prefix
                .rsplit('\n')
                .next()
                .unwrap_or("")
                .chars()
                .take_while(|c| *c == ' ' || *c == '\t')
                .collect::<String>()
        })
        .unwrap_or_else(|| "  ".repeat(indent + 1));
    let separator = if multiline {
        format!(
            "{}{element_indent}",
            if source.contains("\r\n") {
                "\r\n"
            } else {
                "\n"
            }
        )
    } else {
        " ".to_owned()
    };
    let inline_prefix = elements
        .first()
        .map_or(&source[open..close], |elem| elem.leading);
    let inline_separator = elements.get(1).map_or(" ", |elem| elem.leading);
    let inline_leading = |position: usize| {
        if position == 0 {
            inline_prefix
        } else {
            elements
                .get(position)
                .map_or(inline_separator, |elem| elem.leading)
        }
    };
    let inline_before_comma = |position: usize| {
        elements
            .get(position)
            .filter(|elem| elem.has_comma)
            .or_else(|| elements.iter().find(|elem| elem.has_comma))
            .map_or("", |elem| elem.before_comma)
    };
    let compact = elements
        .first()
        .is_none_or(|e| !source[e.range.clone()].contains('\n'));
    let mut result = source[..open].to_owned();
    for (j, (value, matched)) in new.iter().zip(mapping).enumerate() {
        if let Some(i) = matched {
            let elem = &elements[i];
            let leading = if !multiline {
                // One-line padding/separators belong to positions, unlike
                // comment-bearing trivia in multiline arrays.
                inline_leading(j)
            } else if j > 0 && elem.leading.is_empty() {
                &separator
            } else {
                elem.leading
            };
            result.push_str(leading);
            result.push_str(&rewrite_literal(
                &source[elem.range.clone()],
                &old[i],
                value,
                indent + 1,
            )?);
            if multiline {
                result.push_str(elem.before_comma);
            }
            if j + 1 < new.len() || trailing_comma {
                if !multiline {
                    result.push_str(inline_before_comma(j));
                }
                result.push(',');
            }
            result.push_str(elem.trailing);
        } else {
            if !multiline {
                // Empty arrays retain their interior padding on both sides
                // of newly inserted content rather than just one side.
                result.push_str(inline_leading(j));
            } else {
                result.push_str(&separator);
            }
            result.push_str(&if compact {
                inline_literal(value)
            } else {
                json_to_nickel(value, indent + 1)
            });
            if j + 1 < new.len() || trailing_comma {
                if !multiline {
                    result.push_str(inline_before_comma(j));
                }
                result.push(',');
            }
        }
    }
    result.push_str(&source[boundary..]);
    Some(result)
}

fn inline_literal(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(inline_literal)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(fields) => format!(
            "{{ {} }}",
            fields
                .iter()
                .map(|(key, value)| format!(
                    "{} = {}",
                    super::ast_utils::format_nickel_key(key),
                    inline_literal(value)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => json_to_nickel(value, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rewrite(source: &str, target: Value) -> String {
        replacement(source, None, &target, 0).expect("safe literal rewrite")
    }

    fn value(source: &str) -> Value {
        let alloc = AstAlloc::new();
        let mut files = Files::empty();
        let id = files.add("test.ncl", source);
        let ast = grammar::TermParser::new()
            .parse_strict(&alloc, id, Lexer::new(source))
            .unwrap();
        literal_value(&ast).expect("literal result")
    }

    #[test]
    fn modify_preserves_every_other_byte() {
        let source = "[\n  # Font\n  [\"font_size\", \"16.0\"],\n\n  # Shortcuts\n  [\"map\", (\"old\")], # inline\n]";
        let result = rewrite(source, json!([["font_size", "16.0"], ["map", "new"]]));
        assert_eq!(result, source.replace("old", "new"));
    }

    #[test]
    fn insert_delete_and_reorder_keep_owned_comments() {
        let source = "[\n  # Alpha\n  [\"alpha\", \"one\"], # A\n\n  # Map\n  [\"map\", \"old\"], # M\n  # Removed\n  [\"gone\", \"x\"],\n  # footer\n]";
        let target = json!([["map", "new"], ["inserted", "x"], ["alpha", "one"]]);
        let result = rewrite(source, target.clone());
        assert_eq!(value(&result), target);
        assert!(
            result.contains("# Alpha\n  [\"alpha\", \"one\"], # A"),
            "{result}"
        );
        assert!(
            result.contains("# Map\n  [\"map\", \"new\"], # M"),
            "{result}"
        );
        assert!(!result.contains("# Removed"));
        assert!(result.ends_with("\n  # footer\n]"));
        assert!(result.find("# Map") < result.find("# Alpha"));
    }

    #[test]
    fn duplicate_rows_match_stable_occurrences() {
        let source = "[\n # first\n [\"map\", \"same\"],\n # second\n [\"map\", \"same\"],\n # third\n [\"map\", \"other\"],\n]";
        assert!(
            replacement(
                source,
                None,
                &json!([["map", "same"], ["map", "changed"], ["map", "other"]]),
                0
            )
            .is_none()
        );
        let moved = rewrite(
            source,
            json!([["map", "other"], ["map", "same"], ["map", "same"]]),
        );
        assert!(moved.find("# third") < moved.find("# first"));
        assert!(moved.find("# first") < moved.find("# second"));
        assert_eq!(
            value(&moved),
            json!([["map", "other"], ["map", "same"], ["map", "same"]])
        );
    }

    #[test]
    fn structural_edits_cover_empty_and_delimiters() {
        for source in [
            "[]",
            "[ ]",
            "[1]",
            "[1,]",
            "[1, 2]",
            "[\n  1,\n  2,\n]",
            "[\n # footer\n]",
        ] {
            for target in [json!([]), json!([2]), json!([3, 1, 2, 4]), json!([2, 1])] {
                let result = rewrite(source, target.clone());
                assert_eq!(value(&result), target, "source {source} -> {result}");
            }
        }
    }

    #[test]
    fn records_in_arrays_keep_nested_comments() {
        let source = "[\n  {\n    # keep\n    a = [1, 2],\n    # deleted\n    b = true,\n  },\n]";
        let target = json!([{"a": [1, 3], "c": "new"}]);
        let result = rewrite(source, target.clone());
        assert_eq!(value(&result), target);
        assert!(result.contains("# keep\n    a = [1, 3]"), "{result}");
        assert!(!result.contains("# deleted"));
    }

    #[test]
    fn comments_before_commas_survive_reorders() {
        let source = "[\n  1 # before comma\n  ,\n  2,\n]";
        let result = rewrite(source, json!([2, 1]));
        assert!(result.contains("1 # before comma\n  ,"), "{result}");
        assert_eq!(value(&result), json!([2, 1]));
    }

    #[test]
    fn signed_number_edits_replace_the_sign_with_the_value() {
        for (source, target, expected) in [
            ("[-1, 2]", json!([3, 2]), "[3, 2]"),
            ("[-1, 2]", json!([-3, 2]), "[-3, 2]"),
            ("[1, 2]", json!([-3, 2]), "[-3, 2]"),
            ("[-1.5, 2]", json!([3.5, 2]), "[3.5, 2]"),
            ("[(-1), 2]", json!([3, 2]), "[(3), 2]"),
            ("[1, -2]", json!([1, 0]), "[1, 0]"),
        ] {
            let result = rewrite(source, target.clone());
            assert_eq!(result, expected);
            assert!(values_equal(&value(&result), &target));
        }
        for source in ["[0 - 1, 2]", "[-(1 + 2), 2]"] {
            assert!(replacement(source, None, &json!([3, 2]), 0).is_none());
        }
    }

    #[test]
    fn whole_floats_match_integers_without_rounding_large_values() {
        let target = json!([1.0, 3]);
        let result = replacement("[1.0, 2]", Some(&json!([1, 2])), &target, 0).unwrap();
        assert_eq!(result, "[1.0, 3]");
        assert!(values_equal(&value(&result), &target));
        assert_eq!(rewrite("[1, 2]", json!([2.0, 1.0])), "[2, 1]");
        assert!(values_equal(
            &json!({"nested": [[-1.0, 1.5, 0.0]]}),
            &json!({"nested": [[-1, 1.5, 0]]})
        ));
        assert!(!values_equal(
            &json!([9007199254740993_u64]),
            &json!([9007199254740992.0])
        ));
        assert!(!values_equal(
            &json!(u64::MAX),
            &json!(18446744073709551616.0)
        ));
        assert!(!values_equal(&json!(1), &json!(1.0000000000000002)));
        assert!(
            replacement(
                "[9007199254740993]",
                Some(&json!([9007199254740992.0])),
                &json!([3]),
                0
            )
            .is_none()
        );
    }

    #[test]
    fn one_line_array_padding_stays_at_the_boundaries() {
        assert_eq!(rewrite("[1, 2]", json!([2, 1])), "[2, 1]");
        assert_eq!(rewrite("[ 1, 2 ]", json!([2, 1])), "[ 2, 1 ]");
        assert_eq!(rewrite("[ 1,2 ]", json!([2, 1])), "[ 2,1 ]");
        assert_eq!(rewrite("[1,2]", json!([3, 1, 2])), "[3,1,2]");
        assert_eq!(rewrite("[1 ,2]", json!([2, 1])), "[2 ,1]");
        assert_eq!(rewrite("[1 ,2]", json!([3, 1, 2])), "[3 ,1 ,2]");
        assert_eq!(rewrite("[1 ,2 ,]", json!([2, 1])), "[2 ,1 ,]");
        assert_eq!(rewrite("[1, 2]", json!([3, 1, 2])), "[3, 1, 2]");
        assert_eq!(rewrite("[ ]", json!([2])), "[ 2 ]");
        assert_eq!(rewrite("[]", json!([2])), "[2]");
        assert_eq!(rewrite("[ 1]", json!([])), "[]");
        assert_eq!(rewrite("[1 ]", json!([])), "[]");
        assert_eq!(rewrite("[ 1 ]", json!([])), "[]");
        assert_eq!(rewrite("[ 1,]", json!([])), "[]");
    }

    #[test]
    fn empty_array_matches_nickel_format_and_retains_footer_comments() {
        for source in ["[ 1 ]", "[\t1,\t]", "[\n  # removed element\n  1,\n]"] {
            let result = rewrite(source, json!([]));
            assert_eq!(result, "[]");
            assert_eq!(super::super::format_source(&result).unwrap().trim(), result);
        }
        let source = "[\n  1,\n  # footer\n]";
        assert_eq!(rewrite(source, json!([])), "[\n  # footer\n]");
        assert_eq!(rewrite("([ 1 ])", json!([])), "([])");
    }

    #[test]
    fn mixed_layout_reorder_cannot_swallow_an_element_in_a_comment() {
        let source = "[\n  1, # c\n  2, 3\n]";
        assert!(replacement(source, None, &json!([1, 3, 2]), 0).is_none());
    }

    #[test]
    fn computed_children_are_never_erased() {
        for source in [
            "[x, 1]",
            "[1 + 2]",
            "[\"%{x}\"]",
            "[{ a | default = 1 }]",
            "[{ a = 1, a = 1 }]",
            "[{ a.b = 1 }]",
            "[(if true then 1 else 2)]",
            "[fun x => x]",
        ] {
            assert!(
                replacement(source, None, &json!([4]), 0).is_none(),
                "{source}"
            );
        }
        assert!(replacement("[1]", Some(&json!([2])), &json!([3]), 0).is_none());
    }
}
