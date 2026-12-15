use std::{collections::BTreeMap, ops::Range};

use anyhow::{Context, Result, bail, ensure};
use bstr::ByteSlice;
use gix_config::parse::{EventRef, Events};
use serde_json::{Map, Value};

use super::FormatRenderer;
use crate::nickel::key_path::KeyPath;

pub(crate) struct GitConfig;

type Key = (String, String);
type Values = Vec<Option<String>>;
type Config = BTreeMap<Key, Values>;

struct Occurrence {
    name: Range<usize>,
    suffix: Range<usize>,
    value_start: usize,
    value: Option<String>,
}

#[derive(Clone, Copy)]
struct InsertionAnchor {
    end: usize,
    key_start: Option<usize>,
}

struct Document {
    entries: BTreeMap<Key, Vec<Occurrence>>,
    section_ends: BTreeMap<String, InsertionAnchor>,
    /// Start of the first include directive meant to override settings: any
    /// `includeIf`, or an `include` after a settings section. A plain
    /// `include` before any settings holds defaults the settings override.
    overriding_include: Option<usize>,
}

impl FormatRenderer for GitConfig {
    fn parse(&self, content: &str) -> Result<Value> {
        Ok(Document::parse(content)?.value())
    }

    fn render(&self, value: &Value) -> Result<String> {
        let desired = config(value)?;
        render_config(&desired)
    }
}

// Render with the same spelling rules as in-place edits, so generated files
// and appended sections look like lines Blend inserts into existing sections.
//
// Git applies settings in file order and reads an included file at the
// directive's position, so later values win. Nickel records carry no order;
// put include directives after the settings they are meant to override.
fn render_config(desired: &Config) -> Result<String> {
    let mut rendered = String::new();
    let mut current = None;
    let (includes, settings): (Vec<_>, Vec<_>) = desired
        .iter()
        .partition(|((section, _), _)| is_include(section));
    for ((section, key), values) in settings.into_iter().chain(includes) {
        if current != Some(section) {
            let (name, subsection) = split_section(section);
            rendered.push('[');
            rendered.push_str(name);
            if let Some(sub) = subsection {
                rendered.push_str(" \"");
                rendered.push_str(&sub.replace('\\', "\\\\").replace('"', "\\\""));
                rendered.push('"');
            }
            rendered.push_str("]\n");
            current = Some(section);
        }
        for value in values {
            rendered.push_str(&format!("\t{key}{}\n", suffix(value.as_deref())));
        }
    }
    ensure!(
        Document::parse(&rendered)?.config() == *desired,
        "Git config value did not round-trip"
    );
    Ok(rendered)
}

fn is_include(section: &str) -> bool {
    matches!(split_section(section).0, "include" | "includeif")
}

fn split_section(section: &str) -> (&str, Option<&str>) {
    section
        .split_once('.')
        .map_or((section, None), |(name, sub)| (name, Some(sub)))
}

pub(crate) fn validate_path(path: &KeyPath) -> Result<()> {
    match path.segments() {
        [] => Ok(()),
        [section] => validate_section(section),
        [section, key] => {
            validate_section(section)?;
            validate_key(section, key)
        }
        _ => bail!("invalid Git config key path {path}"),
    }
}

fn validate_section(section: &str) -> Result<()> {
    let (name, subsection) = split_section(section);
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Git section name {name:?} must use lowercase ASCII letters, digits or hyphens"
    );
    ensure!(
        subsection.is_none_or(|sub| !sub.contains(['\0', '\n', '\r'])),
        "invalid Git subsection in {section:?}"
    );
    Ok(())
}

fn validate_key(section: &str, key: &str) -> Result<()> {
    ensure!(
        key.starts_with(|c: char| c.is_ascii_lowercase())
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Git key {section}.{key} must start with a lowercase ASCII letter and contain only lowercase ASCII letters, digits or hyphens"
    );
    Ok(())
}

fn config(value: &Value) -> Result<Config> {
    let mut config = Config::new();
    for (section, record) in value.as_object().context("git_config requires a record")? {
        validate_section(section)?;
        for (key, value) in record
            .as_object()
            .with_context(|| format!("Git section {section:?} requires a record"))?
        {
            validate_key(section, key)?;
            let items = value
                .as_array()
                .map_or_else(|| std::slice::from_ref(value), Vec::as_slice);
            ensure!(
                !items.is_empty(),
                "use 'Absent to remove Git key {section}.{key}"
            );
            let values = items
                .iter()
                .map(|item| match item {
                    Value::Null => Ok(None),
                    Value::String(s) if !s.contains('\0') => Ok(Some(s.clone())),
                    _ => bail!("Git key {section}.{key} requires strings or null (a bare key)"),
                })
                .collect::<Result<_>>()?;
            config.insert((section.to_owned(), key.to_owned()), values);
        }
    }
    Ok(config)
}

// The parser decodes quoted subsection names. Find the end of the original
// header so edits preserve its exact spelling, including optional escapes.
fn header_end(input: &str, start: usize) -> Result<usize> {
    let mut quoted = false;
    let mut escaped = false;
    for (i, b) in input.as_bytes().iter().copied().enumerate().skip(start + 1) {
        if escaped {
            escaped = false;
        } else if quoted && b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            quoted = !quoted;
        } else if !quoted && b == b']' {
            return Ok(i + 1);
        }
    }
    bail!("could not locate Git section header")
}

impl Document {
    fn parse(input: &str) -> Result<Self> {
        let events = Events::from_str(input).map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut doc = Self {
            entries: BTreeMap::new(),
            section_ends: BTreeMap::new(),
            overriding_include: None,
        };
        let mut seen_settings = false;
        let mut offset = if input.starts_with('\u{feff}') { 3 } else { 0 };
        let mut section = None;
        let mut name = None;
        let mut separator = None;
        let mut continued = Vec::new();
        let mut continuation_start = None;
        let mut bytes = Vec::new();
        for event in events.iter() {
            let start = offset;
            if let EventRef::SectionHeader {
                name,
                separator,
                subsection_name,
            } = event
            {
                ensure!(
                    input.as_bytes().get(offset) == Some(&b'['),
                    "could not locate Git section header"
                );
                offset = header_end(input, offset)?;
                let mut id = name.to_str()?.to_ascii_lowercase();
                if let Some(sub) = subsection_name {
                    id.push('.');
                    let sub = sub.to_str()?;
                    if separator.is_some_and(|sep| sep == b".") {
                        id.push_str(&sub.to_ascii_lowercase());
                    } else {
                        id.push_str(sub);
                    }
                }
                doc.section_ends.insert(
                    id.clone(),
                    InsertionAnchor {
                        end: offset,
                        key_start: None,
                    },
                );
                match split_section(&id).0 {
                    "includeif" => {
                        doc.overriding_include.get_or_insert(start);
                    }
                    "include" if seen_settings => {
                        doc.overriding_include.get_or_insert(start);
                    }
                    "include" => {}
                    _ => seen_settings = true,
                }
                section = Some(id);
                continue;
            }
            bytes.clear();
            event.write_to(&mut bytes)?;
            offset += bytes.len();
            ensure!(
                input.as_bytes().get(start..offset) == Some(bytes.as_slice()),
                "Git parser event does not match the original file at byte {start}"
            );
            match event {
                EventRef::SectionValueName(_) => name = Some(start..offset),
                EventRef::KeyValueSeparator => separator = Some(start),
                EventRef::ValueNotDone(value) => {
                    continuation_start.get_or_insert(start);
                    continued.extend_from_slice(value);
                }
                EventRef::Value(value) | EventRef::ValueDone(value) => {
                    let Some(name) = name.take() else { continue };
                    let section = section.as_ref().context("Git key outside a section")?;
                    let key = input[name.clone()].to_ascii_lowercase();
                    let value = separator
                        .take()
                        .map(|_| {
                            continued.extend_from_slice(value);
                            let value = gix_config::value::normalize(continued.as_bstr());
                            Ok::<_, anyhow::Error>(value.to_str()?.to_owned())
                        })
                        .transpose()?;
                    continued.clear();
                    let suffix = name.end..if value.is_some() { offset } else { name.end };
                    let anchor = InsertionAnchor {
                        end: suffix.end,
                        key_start: Some(name.start),
                    };
                    doc.entries
                        .entry((section.clone(), key))
                        .or_default()
                        .push(Occurrence {
                            name,
                            suffix,
                            value_start: continuation_start.take().unwrap_or(start),
                            value,
                        });
                    doc.section_ends.insert(section.clone(), anchor);
                }
                _ => {}
            }
        }
        ensure!(
            offset == input.len(),
            "Git parser did not consume the entire file"
        );
        Ok(doc)
    }

    fn config(&self) -> Config {
        self.entries
            .iter()
            .map(|(key, values)| {
                (
                    key.clone(),
                    values.iter().map(|item| item.value.clone()).collect(),
                )
            })
            .collect()
    }

    fn value(&self) -> Value {
        let mut sections = BTreeMap::<String, Map<String, Value>>::new();
        for ((section, key), occurrences) in &self.entries {
            let value = |item: &Occurrence| item.value.clone().map_or(Value::Null, Value::String);
            let value = match occurrences.as_slice() {
                [item] => value(item),
                items => Value::Array(items.iter().map(value).collect()),
            };
            sections
                .entry(section.clone())
                .or_default()
                .insert(key.clone(), value);
        }
        Value::Object(
            sections
                .into_iter()
                .map(|(name, keys)| (name, Value::Object(keys)))
                .collect(),
        )
    }
}

/// Carry through Git keys omitted from a sparse declaration. A resolution
/// decision at a missing path still needs to reach the normal sync flow.
pub(crate) fn preserve_omitted(
    source: &mut Value,
    target: &Value,
    path: &KeyPath,
    explicit: &impl Fn(&KeyPath) -> bool,
) {
    if explicit(path) {
        return;
    }
    if let (Some(source), Some(target)) = (source.as_object_mut(), target.as_object()) {
        for (key, value) in target {
            let child = path.child(key.clone());
            if let Some(current) = source.get_mut(key) {
                preserve_omitted(current, value, &child, explicit);
            } else if value.is_object() {
                let mut record = Value::Object(Map::new());
                preserve_omitted(&mut record, value, &child, explicit);
                if record.as_object().is_some_and(|r| !r.is_empty()) {
                    source.insert(key.clone(), record);
                }
            } else if !explicit(&child) {
                source.insert(key.clone(), value.clone());
            }
        }
    }
}

// Git reads an unquoted value up to a comment character and trims its ends.
// Quote only values that would otherwise read differently.
fn needs_quotes(value: &str) -> bool {
    value.is_empty()
        || value.starts_with([' ', '\t'])
        || value.ends_with([' ', '\t'])
        || value.contains(['#', ';', '"', '\\', '\n', '\r', '\t', '\u{8}'])
}

fn encoded(value: &str) -> String {
    if !needs_quotes(value) {
        return value.to_owned();
    }
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

fn suffix(value: Option<&str>) -> String {
    value.map_or_else(String::new, |value| format!(" = {}", encoded(value)))
}

fn is_blank(text: &str) -> bool {
    text.bytes().all(|b| b == b' ' || b == b'\t')
}

fn line_start(input: &str, pos: usize) -> usize {
    input[..pos].rfind('\n').map_or(0, |i| i + 1)
}

/// The end of the line's content (before `\r\n` or `\n`) and the start of the
/// next line.
fn line_end(input: &str, pos: usize) -> (usize, usize) {
    match input[pos..].find('\n') {
        Some(i) => {
            let newline = pos + i;
            let content = if newline > pos && input.as_bytes()[newline - 1] == b'\r' {
                newline - 1
            } else {
                newline
            };
            (content, newline + 1)
        }
        None => (input.len(), input.len()),
    }
}

/// Indentation of the entry line containing `pos`; `None` for a header line.
fn entry_indent(input: &str, pos: usize) -> Option<&str> {
    let start = line_start(input, pos);
    let line = &input[start..];
    let width = line.len() - line.trim_start_matches([' ', '\t']).len();
    (!line[width..].starts_with('[')).then(|| &input[start..start + width])
}

/// The start of the header's line, moved above comment lines directly before it
/// so a comment describing an include stays attached to it.
fn before_leading_comments(input: &str, header: usize) -> usize {
    let mut position = line_start(input, header);
    while position > 0 {
        let previous = line_start(input, position - 1);
        let line = input[previous..position].trim_start_matches([' ', '\t']);
        if !line.starts_with(['#', ';']) {
            break;
        }
        position = previous;
    }
    position
}

/// Edit only selected assignments in the original document. Pair values by
/// occurrence, keeping their positions even when includes separate them.
pub(crate) fn update(input: &str, rendered: &str) -> Result<String> {
    let old = Document::parse(input)?;
    let desired = Document::parse(rendered)?.config();
    if old.config() == desired {
        return Ok(input.to_owned());
    }
    let mut edits = Vec::new();
    let mut inserts = BTreeMap::<usize, String>::new();
    let mut new_sections = Config::new();
    let mut removed_last_line = false;
    let newline = if input.contains("\r\n") { "\r\n" } else { "\n" };
    for (key, occurrences) in &old.entries {
        let values = desired.get(key).map(Vec::as_slice).unwrap_or_default();
        for (index, item) in occurrences.iter().enumerate() {
            let start = line_start(input, item.name.start);
            let indent = &input[start..item.name.start];
            let (content_end, end) = line_end(input, item.suffix.end);
            match values.get(index) {
                Some(Some(value)) if item.value.as_ref().is_some_and(|old| old != value) => {
                    edits.push((item.value_start..item.suffix.end, encoded(value)));
                }
                // A bare key cannot be followed by a comment on its line.
                // Keep the comment on its own line above the key.
                Some(None) if item.value.is_some() => {
                    let comment = input[item.suffix.end..content_end].trim_matches([' ', '\t']);
                    if comment.is_empty() {
                        edits.push((item.suffix.start..content_end, String::new()));
                    } else {
                        let name = &input[item.name.clone()];
                        let replacement = if is_blank(indent) {
                            format!("{indent}{comment}{newline}{indent}{name}")
                        } else {
                            // The key shares a line with a section header.
                            let header = indent.trim_end_matches([' ', '\t']);
                            format!("{header}{newline}\t{comment}{newline}\t{name}")
                        };
                        edits.push((start..content_end, replacement));
                    }
                }
                Some(value) if value != &item.value => {
                    edits.push((item.suffix.clone(), suffix(value.as_deref())));
                }
                Some(_) => {}
                // Remove the whole line, including its trailing comment. A key
                // sharing its line with a section header leaves the header.
                None if is_blank(indent) => {
                    removed_last_line |= end == input.len();
                    edits.push((start..end, String::new()));
                }
                None => {
                    let before = input[..item.name.start].trim_end_matches([' ', '\t']).len();
                    edits.push((before..content_end, String::new()));
                }
            }
        }
    }
    for ((section, key), values) in &desired {
        let occurrences = old.entries.get(&(section.clone(), key.clone()));
        let existing = occurrences.map_or(0, Vec::len);
        if existing >= values.len() {
            continue;
        }
        let anchor = occurrences
            .and_then(|items| items.last())
            .map(|item| InsertionAnchor {
                end: item.suffix.end,
                key_start: Some(item.name.start),
            })
            .or_else(|| old.section_ends.get(section).copied());
        let Some(anchor) = anchor else {
            new_sections.insert((section.clone(), key.clone()), values.clone());
            continue;
        };
        let indent = anchor
            .key_start
            .and_then(|start| entry_indent(input, start))
            .unwrap_or("\t");
        let position = line_end(input, anchor.end).1;
        let insert = inserts.entry(position).or_default();
        for value in &values[existing..] {
            insert.push_str(&format!(
                "{indent}{key}{}{newline}",
                suffix(value.as_deref())
            ));
        }
    }
    // New settings go before the first overriding include directive, so the
    // included files still override them. New include directives go at the
    // end.
    let (includes, settings): (Config, Config) = new_sections
        .into_iter()
        .partition(|((section, _), _)| is_include(section));
    if !settings.is_empty() {
        let position = old
            .overriding_include
            .map_or(input.len(), |header| before_leading_comments(input, header));
        inserts
            .entry(position)
            .or_default()
            .push_str(&render_config(&settings)?.replace('\n', newline));
    }
    if !includes.is_empty() {
        inserts
            .entry(input.len())
            .or_default()
            .push_str(&render_config(&includes)?.replace('\n', newline));
    }
    for (position, mut insert) in inserts {
        let after_removed_tail = position == input.len() && removed_last_line;
        if position > 0 && input.as_bytes()[position - 1] != b'\n' && !after_removed_tail {
            insert.insert_str(0, newline);
        }
        edits.push((position..position, insert));
    }
    edits.sort_by_key(|(range, _)| (range.start, range.end));
    let mut output = input.to_owned();
    for (range, replacement) in edits.into_iter().rev() {
        output.replace_range(range, &replacement);
    }
    let edited = Document::parse(&output)
        .context("Blend produced an invalid Git config edit; this is a Blend bug")?;
    ensure!(
        edited.config() == desired,
        "Blend's Git config edit did not produce the requested values; this is a Blend bug"
    );
    Ok(output)
}

pub(crate) fn merge_selected<'a>(
    source: &Value,
    mut target: Value,
    selections: impl Iterator<Item = &'a KeyPath>,
) -> Value {
    let sections = target.as_object_mut().expect("Git config is a record");
    for path in selections {
        let [section, key] = path.segments() else {
            continue;
        };
        if let Some(value) = source.get(section).and_then(|record| record.get(key)) {
            sections
                .entry(section.clone())
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .expect("Git section is a record")
                .insert(key.clone(), value.clone());
        } else if let Some(record) = sections.get_mut(section).and_then(Value::as_object_mut) {
            record.remove(key);
        }
    }
    target
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_escaped_commands_and_preserves_original_subsection_spelling() {
        let original = concat!(
            "[filter \"To\\ol\"]\n",
            "  clean=sed -e 's/^proxy=/\\\\x23proxy=/' # retain\n",
            "  required\n",
            "[core.Legacy]\n",
            "  empty =\n",
            "[core \"Legacy\"]\n",
            "  text = true",
        );
        let values = GitConfig.parse(original).unwrap();
        assert_eq!(
            values,
            json!({
                "filter.Tool": {
                    "clean": r"sed -e 's/^proxy=/\x23proxy=/'",
                    "required": null,
                },
                "core.legacy": { "empty": "" },
                "core.Legacy": { "text": "true" },
            })
        );
        assert_eq!(
            update(original, &GitConfig.render(&values).unwrap()).unwrap(),
            original
        );
        let mut updated = values;
        updated["filter.Tool"]["clean"] = json!("sed -e 's/^proxy=/#proxy=/'");
        assert_eq!(
            update(original, &GitConfig.render(&updated).unwrap()).unwrap(),
            original.replace(
                r"sed -e 's/^proxy=/\\x23proxy=/'",
                "\"sed -e 's/^proxy=/#proxy=/'\""
            )
        );
    }

    #[test]
    fn literal_carriage_returns_round_trip_in_quoted_values() {
        let original = "[core]\n  editor = old\n";
        let desired = json!({ "core": { "editor": "first\rsecond" } });
        let rendered = GitConfig.render(&desired).unwrap();
        let updated = update(original, &rendered).unwrap();
        assert_eq!(GitConfig.parse(&updated).unwrap(), desired);
    }

    #[test]
    fn updating_continued_values_leaves_other_assignments_in_place() {
        let original = "[core]\n  editor = hel\\\nix # note\n  untouched = yes";
        let mut values = GitConfig.parse(original).unwrap();
        assert_eq!(values["core"]["editor"], "helix");
        values["core"]["editor"] = json!("nvim");
        assert_eq!(
            update(original, &GitConfig.render(&values).unwrap()).unwrap(),
            "[core]\n  editor = nvim # note\n  untouched = yes"
        );
    }

    fn edit(original: &str, desired: Value) -> String {
        update(original, &GitConfig.render(&desired).unwrap()).unwrap()
    }

    #[test]
    fn bare_key_moves_a_trailing_comment_to_its_own_line() {
        let original = "[core]\n  bare = yes # c\n  other = 1\n";
        assert_eq!(
            edit(original, json!({ "core": { "bare": null, "other": "1" } })),
            "[core]\n  # c\n  bare\n  other = 1\n"
        );
        let inline = "[core] bare = yes # c\n";
        assert_eq!(
            edit(inline, json!({ "core": { "bare": null } })),
            "[core]\n\t# c\n\tbare\n"
        );
        let plain = "[core]\n\tbare = yes  \n";
        assert_eq!(
            edit(plain, json!({ "core": { "bare": null } })),
            "[core]\n\tbare\n"
        );
    }

    #[test]
    fn deleting_a_key_removes_its_whole_line() {
        let original = "[core]\n\teditor = vim # mine\n\tpager = less\n\tkeep = 1\n";
        assert_eq!(
            edit(original, json!({ "core": { "keep": "1" } })),
            "[core]\n\tkeep = 1\n"
        );
        let unterminated = "[core]\r\n\tpager = less\r\n\teditor = vim";
        assert_eq!(
            edit(
                unterminated,
                json!({ "core": { "pager": "less", "added": "x" } })
            ),
            "[core]\r\n\tpager = less\r\n\tadded = x\r\n"
        );
        let inline = "[core] editor = vim # c\n[user]\n\tname = x\n";
        assert_eq!(
            edit(inline, json!({ "user": { "name": "x" } })),
            "[core]\n[user]\n\tname = x\n"
        );
    }

    #[test]
    fn inserted_entries_follow_neighbor_indentation_and_quote_only_when_needed() {
        let original = "[core]\n    pager = less\n[user]\n";
        assert_eq!(
            edit(
                original,
                json!({
                    "core": { "pager": "less", "editor": "nvim", "comment": "a # b" },
                    "user": { "name": " padded " },
                })
            ),
            "[core]\n    pager = less\n    comment = \"a # b\"\n    editor = nvim\n[user]\n\tname = \" padded \"\n"
        );
    }

    #[test]
    fn insertion_uses_the_start_of_a_continued_entry_for_indentation() {
        let original = concat!("[core]\n", "    pager = one\\\n", "two\n");
        assert_eq!(
            edit(
                original,
                json!({ "core": { "pager": ["onetwo", "less"], "editor": "nvim" } })
            ),
            format!("{original}    editor = nvim\n    pager = less\n")
        );
    }

    #[test]
    fn generated_files_use_the_edit_spelling() {
        let desired = json!({
            "credential.https://example.com": { "helper": ["", "store"] },
            "url.a\"b\\c": { "insteadof": "x" },
            "core": { "bare": null },
        });
        let rendered = GitConfig.render(&desired).unwrap();
        assert_eq!(
            rendered,
            concat!(
                "[core]\n\tbare\n",
                "[credential \"https://example.com\"]\n\thelper = \"\"\n\thelper = store\n",
                "[url \"a\\\"b\\\\c\"]\n\tinsteadof = x\n",
            )
        );
        assert_eq!(GitConfig.parse(&rendered).unwrap(), desired);
    }

    /// Check edits with Git itself, when it is installed. Blend never needs
    /// Git at runtime.
    #[test]
    fn git_reads_edited_documents_as_requested() {
        use std::process::Command;
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let cases = [
            (
                "# shared\n[core]\n\teditor = vim # mine\n\tbare = yes # c\n[include]\n\tpath = a.inc\n[remote \"o\"]\n\tfetch = a\n",
                json!({
                    "core": { "bare": null, "autocrlf": "false" },
                    "include": { "path": "a.inc" },
                    "remote.o": { "fetch": ["a", "b"] },
                    "special": {
                        "hash": "#notcomment", "semi": ";x", "ws": " lead trail ",
                        "bs": "C:\\path", "nl": "l1\nl2", "tab": "a\tb", "q": "say \"hi\"",
                        "empty": "", "utf8": "\u{90ed}",
                    },
                    "url.a\"b\\c": { "insteadof": "x" },
                    "url.https://Example.com/": { "insteadof": ["gh:", "github:"] },
                }),
            ),
            (
                "[CORE]\r\n  Multi = first\r\n[core.Legacy]\r\n  x = 1\r\n[core]\r\n  multi = second\r\n  multi = third",
                json!({ "core": { "multi": ["1", null] }, "core.legacy": { "x": "2", "y": "" } }),
            ),
        ];
        let dir = tempfile::TempDir::new().unwrap();
        for (original, desired) in cases {
            let edited = edit(original, desired.clone());
            let path = dir.path().join("config");
            std::fs::write(&path, &edited).unwrap();
            let output = Command::new("git")
                .args(["config", "--no-includes", "--list", "-z", "-f"])
                .arg(&path)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{edited}");
            let mut seen = Config::new();
            for item in output.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
                let item = std::str::from_utf8(item).unwrap();
                let (name, value) = item
                    .split_once('\n')
                    .map_or((item, None), |(n, v)| (n, Some(v.to_owned())));
                let (section, key) = name.rsplit_once('.').unwrap();
                let (section, key) = (section.to_owned(), key.to_owned());
                seen.entry((section, key)).or_default().push(value);
            }
            assert_eq!(seen, config(&desired).unwrap(), "{edited}");
        }
    }

    #[test]
    fn generated_files_put_include_directives_after_settings() {
        let desired = json!({
            "include": { "path": "base.inc" },
            "includeif.gitdir:~/work/": { "path": "work.inc" },
            "user": { "name": "Personal" },
            "alias": { "st": "status" },
        });
        assert_eq!(
            GitConfig.render(&desired).unwrap(),
            concat!(
                "[alias]\n\tst = status\n",
                "[user]\n\tname = Personal\n",
                "[include]\n\tpath = base.inc\n",
                "[includeif \"gitdir:~/work/\"]\n\tpath = work.inc\n",
            )
        );
    }

    #[test]
    fn new_sections_stay_before_trailing_include_directives() {
        let trailing = "[core]\n\tpager = less\n# work identity\n[includeIf \"gitdir:~/work/\"]\n\tpath = work.inc\n";
        let mut desired = GitConfig.parse(trailing).unwrap();
        desired["user"] = json!({ "name": "Personal" });
        desired["include"] = json!({ "path": "extra.inc" });
        assert_eq!(
            edit(trailing, desired),
            concat!(
                "[core]\n\tpager = less\n",
                "[user]\n\tname = Personal\n",
                "# work identity\n[includeIf \"gitdir:~/work/\"]\n\tpath = work.inc\n",
                "[include]\n\tpath = extra.inc\n",
            )
        );

        // An include between settings sections still overrides new settings.
        let middle = "[user]\n\temail = me\n[includeIf \"gitdir:~/work/\"]\n\tpath = work.inc\n[core]\n\tpager = less\n";
        let mut desired = GitConfig.parse(middle).unwrap();
        desired["alias"] = json!({ "st": "status" });
        assert_eq!(
            edit(middle, desired),
            middle.replace("[includeIf", "[alias]\n\tst = status\n[includeIf")
        );

        // A conditional include overrides settings even at the top.
        let conditional =
            "[includeIf \"gitdir:~/work/\"]\n\tpath = work.inc\n[core]\n\tpager = less\n";
        let mut desired = GitConfig.parse(conditional).unwrap();
        desired["user"] = json!({ "name": "Personal" });
        assert_eq!(
            edit(conditional, desired),
            format!("[user]\n\tname = Personal\n{conditional}")
        );

        // Settings after a leading plain include are meant to override it.
        let leading = "[include]\n\tpath = defaults.inc\n[core]\n\tpager = less\n";
        let mut desired = GitConfig.parse(leading).unwrap();
        desired["user"] = json!({ "name": "Personal" });
        assert_eq!(
            edit(leading, desired),
            format!("{leading}[user]\n\tname = Personal\n")
        );
    }

    /// The work identity from a trailing `includeIf` must still win after
    /// Blend creates the file or adds a `[user]` section to it.
    #[test]
    fn git_applies_included_identity_after_blend_writes() {
        use std::process::Command;
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("work/repo");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(
            Command::new("git")
                .arg("init")
                .arg("-q")
                .arg(&repo)
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(root.join("work.inc"), "[user]\n\tname = Work\n").unwrap();
        let include = format!("includeif.gitdir:{}/work/", root.display());
        let desired =
            json!({ "user": { "name": "Personal" }, include.clone(): { "path": "work.inc" } });
        let existing = format!(
            "[core]\n\tpager = less\n[includeIf \"gitdir:{}/work/\"]\n\tpath = work.inc\n",
            root.display()
        );
        for written in [GitConfig.render(&desired).unwrap(), {
            let mut desired = GitConfig.parse(&existing).unwrap();
            desired["user"] = json!({ "name": "Personal" });
            edit(&existing, desired)
        }] {
            let config = root.join("config");
            std::fs::write(&config, &written).unwrap();
            let name = |dir: &std::path::Path| {
                let output = Command::new("git")
                    .args(["config", "--includes", "--file"])
                    .arg(&config)
                    .args(["--get", "user.name"])
                    .current_dir(dir)
                    .output()
                    .unwrap();
                String::from_utf8(output.stdout).unwrap().trim().to_owned()
            };
            assert_eq!(name(&repo), "Work", "{written}");
            assert_eq!(name(&root), "Personal", "{written}");
        }
    }
}
