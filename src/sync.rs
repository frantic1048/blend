use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context as AnyhowContext, Result};
use console::style;

use crate::context::Context;
use crate::diff::{DiffResult, KeyChange, KeyChangeType};
use crate::formats::get_renderer;
use crate::nickel;
use crate::nickel::key_path::KeyPath;
use crate::output::log;

/// Action to take for a file during bidirectional sync
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SyncAction {
    /// Apply the source version to the deployed target.
    ApplySourceToTarget,
    /// Apply the deployed target version back to the source.
    ApplyTargetToSource,
    /// Skip this file (leave both unchanged)
    Skip,
    /// Quit the sync process entirely
    Quit,
}

/// Resolution strategy for sync conflicts
#[derive(Debug, Clone, Copy)]
pub enum SyncMode {
    /// Prompt the user interactively for each conflict
    Interactive,
    /// Apply all source values to targets without prompting.
    ApplySourceToTargetAll,
    /// Apply all target values back to sources without prompting.
    ApplyTargetToSourceAll,
}

/// Per-key action for interactive from_config sync
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyAction {
    /// Use the source value for this key.
    UseSource,
    /// Use the target value for this key.
    UseTarget,
    /// Skip this key (leave unchanged)
    Skip,
    /// Use source values for all remaining keys in this file entry.
    AllSource,
    /// Use target values for all remaining keys in this file entry.
    AllTarget,
    /// Quit the sync process entirely
    Quit,
}

/// Per-key resolution choice for merging source and target JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyResolution {
    Source,
    Target,
}

/// Trait for interactive prompts, enabling testability
pub trait Prompter {
    /// Ask the user what to do with a conflicting file.
    /// `can_pull` is false when Target -> Source cannot be applied automatically.
    fn ask_sync_action(
        &self,
        order_name: &str,
        name: &str,
        target: &Path,
        diff: &DiffResult,
        can_pull: bool,
        annotation: Option<FileAnnotation>,
    ) -> SyncAction;

    /// Ask the user what to do with a single key change within a from_config entry.
    fn ask_key_action(
        &self,
        order_name: &str,
        name: &str,
        change: &KeyChange,
        annotation: Option<KeyAnnotation>,
    ) -> KeyAction;
}

/// Production prompter that reads from stdin
pub struct TerminalPrompter;

/// Read without blocking signal cleanup while an interactive prompt is idle.
#[cfg(unix)]
fn read_prompt_line() -> Option<String> {
    let mut bytes = Vec::new();
    let mut stdin = libc::pollfd {
        fd: libc::STDIN_FILENO,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        if crate::interrupt::interrupted() {
            return None;
        }
        // A short timeout also handles a signal delivered just before poll.
        let ready = unsafe { libc::poll(&mut stdin, 1, 100) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if ready == 0 {
            continue;
        }
        let mut byte = 0u8;
        let count = unsafe { libc::read(libc::STDIN_FILENO, (&mut byte as *mut u8).cast(), 1) };
        if count < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if crate::interrupt::interrupted() {
            return None;
        }
        if count == 0 {
            return if bytes.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&bytes).into_owned())
            };
        }
        if byte == b'\n' {
            return Some(String::from_utf8_lossy(&bytes).into_owned());
        }
        bytes.push(byte);
    }
}

#[cfg(not(unix))]
fn read_prompt_line() -> Option<String> {
    let mut input = String::new();
    match io::stdin().read_line(&mut input) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(input),
    }
}

impl Prompter for TerminalPrompter {
    fn ask_sync_action(
        &self,
        _order_name: &str,
        _name: &str,
        _target: &Path,
        _diff: &DiffResult,
        can_pull: bool,
        annotation: Option<FileAnnotation>,
    ) -> SyncAction {
        if let Some(a) = annotation {
            println!(
                "  {} since last sync: {}",
                style("[snapshot]").dim(),
                a.message()
            );
        }

        let prompt = if can_pull {
            format!(
                "  {} ",
                style("[s]ource -> target  [t]arget -> source  s[k]ip  [q]uit:").bold()
            )
        } else {
            format!("  {} ", style("[s]ource -> target  s[k]ip  [q]uit:").bold())
        };

        print!("{}", prompt);
        io::stdout().flush().unwrap();

        let Some(input) = read_prompt_line() else {
            return SyncAction::Quit;
        };

        match input.trim().to_lowercase().as_str() {
            "s" | "source" => SyncAction::ApplySourceToTarget,
            "t" | "target" if can_pull => SyncAction::ApplyTargetToSource,
            "t" | "target" if !can_pull => {
                log::warn(
                    "Cannot apply target to source for this entry (from_config contains logic)",
                );
                log::info("Update order.ncl manually using the diff shown above");
                SyncAction::Skip
            }
            "k" | "skip" | "" => SyncAction::Skip,
            "q" | "quit" => SyncAction::Quit,
            _ => {
                log::warn("Invalid choice, skipping");
                SyncAction::Skip
            }
        }
    }

    fn ask_key_action(
        &self,
        _order_name: &str,
        _name: &str,
        change: &KeyChange,
        annotation: Option<KeyAnnotation>,
    ) -> KeyAction {
        // Display the change. Multi-line side diffs are indented line by line.
        for line in change.display.lines() {
            println!("    {}", line);
        }

        if let Some(a) = annotation {
            println!(
                "    {} {}: {}",
                style("[snapshot]").dim(),
                change.path,
                a.message()
            );
        }

        let prompt = format!(
            "    {} ",
            style("[s]ource  [t]arget  s[k]ip  [a]ll-source  a[l]l-target  [q]uit:").bold()
        );

        print!("{}", prompt);
        io::stdout().flush().unwrap();

        let Some(input) = read_prompt_line() else {
            return KeyAction::Quit;
        };

        match input.trim().to_lowercase().as_str() {
            "s" | "source" => KeyAction::UseSource,
            "t" | "target" => KeyAction::UseTarget,
            "k" | "skip" | "" => KeyAction::Skip,
            "a" | "all-source" => KeyAction::AllSource,
            "l" | "all-target" => KeyAction::AllTarget,
            "q" | "quit" => KeyAction::Quit,
            _ => {
                log::warn("Invalid choice, skipping");
                KeyAction::Skip
            }
        }
    }
}

/// Pull only destinations in the inventory bound during ownership validation.
pub fn pull_build_result(result: &crate::compose::BuildResult, dry_run: bool) -> Result<()> {
    let source = result
        .source_path
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("No source path for plaintext entry"))?;
    if let Some(crate::compose::SourceManifest::Tree(files)) = &result.validated_source {
        if dry_run {
            log::info("[dry-run] Would pull validated directory manifest");
            return Ok(());
        }
        for file in files {
            let mut parent = result.target.clone();
            if crate::fs_node::node_kind(&parent)? != Some(crate::fs_node::NodeKind::Directory) {
                anyhow::bail!("Target changed type while pulling directory");
            }
            if let Some(relative) = file.rel_path.parent() {
                for component in relative.components() {
                    parent.push(component);
                    if crate::fs_node::node_kind(&parent)?
                        != Some(crate::fs_node::NodeKind::Directory)
                    {
                        anyhow::bail!("Target parent changed type while pulling directory");
                    }
                }
            }
            let target = result.target.join(&file.rel_path);
            if crate::fs_node::node_kind(&target)?.is_none() {
                continue;
            }
            pull_regular_target(&target, &file.source)?;
        }
        return Ok(());
    }
    if matches!(
        result.validated_source,
        Some(crate::compose::SourceManifest::File)
    ) {
        if dry_run {
            log::info("[dry-run] Would pull validated file");
            return Ok(());
        }
        return pull_regular_target(&result.target, source);
    }
    anyhow::bail!("Cannot pull a Source that has no validated destination inventory")
}

fn pull_regular_target(target: &Path, source: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut input = options.open(target)?;
    let metadata = input.metadata()?;
    if !metadata.is_file() {
        anyhow::bail!("Target changed type while pulling file");
    }
    let parent = source
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    // Stage beside Source so a failed copy leaves its previous contents intact.
    // The opened Target descriptor supplies both bytes and permissions, without
    // following a replacement symlink or truncating a Source symlink's referent.
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    std::io::copy(&mut input, staged.as_file_mut())?;
    staged.as_file().set_permissions(metadata.permissions())?;
    staged.as_file().sync_all()?;
    staged
        .persist(source)
        .with_context(|| format!("Failed to replace Source {}", source.display()))?;
    Ok(())
}

/// Pull a from_config entry by surgically rewriting the .ncl file.
///
/// Uses context-aware shadow walk to find rewritable leaf values, including
/// values inside conditional branches (match/if-then-else).
/// When a StructureMap can be built, also supports inserting new fields and
/// deleting removed fields.
///
/// Returns Ok(true) if the rewrite succeeded, Ok(false) if it couldn't
/// be done, Err on failure.
/// Result of a Target -> Source pull: which key paths were actually written
/// back into the .ncl source, and which could not be applied.
///
/// Callers must treat an empty `applied` list as "nothing pulled" — the .ncl
/// file was NOT modified in that case and no Target -> Source sync happened.
#[derive(Debug, Default)]
pub struct PullReport {
    /// Key paths whose Target values were written back into the .ncl source.
    pub applied: Vec<KeyPath>,
    /// Key paths that were requested/needed but could not be rewritten.
    pub unapplied: Vec<KeyPath>,
}

impl PullReport {
    pub fn any_applied(&self) -> bool {
        !self.applied.is_empty()
    }
}

/// True when one path is the other (or an ancestor/descendant of it),
/// compared segment-wise.
fn paths_related(a: &KeyPath, b: &KeyPath) -> bool {
    let (a, b) = (a.segments(), b.segments());
    a.starts_with(b) || b.starts_with(a)
}

pub fn pull_from_config(
    ctx: &Context,
    order_name: &str,
    file_entry_index: usize,
    target: &Path,
    format: nickel::Format,
    dry_run: bool,
) -> Result<PullReport> {
    let order_dir = ctx.orders_dir.join(order_name);
    let ncl_path = order_dir.join("order.ncl");

    let source = std::fs::read_to_string(&ncl_path)
        .with_context(|| format!("Failed to read {}", ncl_path.display()))?;

    // Shadow walk: locate rewritable leaf spans using runtime metadata
    let rewrite_result =
        nickel::ast_utils::locate_from_config(&source, file_entry_index, &ctx.metadata)?;

    let leaf_spans = rewrite_result.rewritable_spans();
    if leaf_spans.is_empty() {
        return Ok(PullReport::default());
    }

    // Parse the deployed file
    let deployed_content = std::fs::read_to_string(target)
        .with_context(|| format!("Failed to read {}", target.display()))?;
    let renderer = get_renderer(format);
    let deployed_json = renderer
        .parse(&deployed_content)
        .with_context(|| format!("Failed to parse deployed file {}", target.display()))?;

    // Get current evaluated JSON for comparison
    let evaluator = nickel::NickelEvaluator::new(&ctx.metadata);
    let resolution = evaluator.resolve_config(&ncl_path, file_entry_index, Some(&deployed_json))?;
    let current_json = resolution
        .source
        .as_ref()
        .context("resolver did not produce a concrete resource")?;

    // Detect indentation level from the first span
    let base_indent = if let Some(first) = leaf_spans.first() {
        nickel::ast_utils::detect_indent_level(&source, first.value_start)
    } else {
        0
    };

    // Try structure-aware rewrite (supports insert/delete), fall back to
    // modify-only if StructureMap cannot be built
    let outcome = match nickel::structure_map::build_structure_map(&source, file_entry_index) {
        Ok(structure) => {
            let edits = build_field_edits_from_diff(current_json, &deployed_json);
            if edits
                .iter()
                .all(|e| matches!(e, nickel::ast_utils::FieldEdit::Modify { .. }))
            {
                // Only modifications -- use the simpler path
                nickel::ast_utils::surgical_rewrite(
                    &source,
                    leaf_spans,
                    current_json,
                    &deployed_json,
                    base_indent,
                )?
            } else {
                nickel::ast_utils::surgical_rewrite_with_structure(
                    &source,
                    &structure,
                    leaf_spans,
                    &edits,
                    base_indent,
                    Some(current_json),
                )?
            }
        }
        Err(_) => {
            // StructureMap build failed -- fall back to modify-only
            nickel::ast_utils::surgical_rewrite(
                &source,
                leaf_spans,
                current_json,
                &deployed_json,
                base_indent,
            )?
        }
    };

    for path in &outcome.unapplied {
        log::warn(&format!(
            "Cannot apply Target -> Source for {} (no rewritable location in {}); {}",
            path,
            ncl_path.display(),
            crate::commands::helpers::order_edit_hint(ctx, order_name)
        ));
    }

    // Log non-rewritable fields for user awareness
    for field in rewrite_result.non_rewritable_fields() {
        log::warn(&format!(
            "Cannot apply Target -> Source for {}: {}; {}",
            field.name,
            field.reason,
            crate::commands::helpers::order_edit_hint(ctx, order_name)
        ));
    }

    if !outcome.changed() {
        // Nothing was actually rewritten — do not write, do not claim success.
        return Ok(PullReport {
            applied: vec![],
            unapplied: outcome.unapplied,
        });
    }

    if dry_run {
        log::info(&format!(
            "[dry-run] Would update from_config in {}",
            ncl_path.display()
        ));
        for span in leaf_spans
            .iter()
            .filter(|span| outcome.applied.contains(&span.path))
        {
            if !span.branch_context.is_empty() {
                log::info(&format!(
                    "  {} scoped under: {}",
                    span.name,
                    span.branch_context.join(" → ")
                ));
            }
        }
    } else {
        crate::compose::replace_order_source(&ncl_path, &source, &outcome.new_source)
            .with_context(|| format!("Failed to write {}", ncl_path.display()))?;
    }

    Ok(PullReport {
        applied: outcome.applied,
        unapplied: outcome.unapplied,
    })
}

/// Build FieldEdit list by diffing current (repo) JSON against deployed JSON.
///
/// - Keys in deployed but not current -> Insert
/// - Keys in current but not deployed -> Delete
/// - Keys in both with different values -> Modify
fn build_field_edits_from_diff(
    current: &serde_json::Value,
    deployed: &serde_json::Value,
) -> Vec<nickel::ast_utils::FieldEdit> {
    let mut edits = Vec::new();
    collect_field_edits(current, deployed, &KeyPath::root(), &mut edits);
    edits
}

/// Recursively collect field edits between two JSON values.
///
/// Descends real JSON objects, so every `KeyPath` segment is one literal key
/// (keys containing dots/brackets stay intact).
fn collect_field_edits(
    current: &serde_json::Value,
    deployed: &serde_json::Value,
    path: &KeyPath,
    edits: &mut Vec<nickel::ast_utils::FieldEdit>,
) {
    match (current, deployed) {
        (serde_json::Value::Object(cur_obj), serde_json::Value::Object(dep_obj)) => {
            // Keys modified or deleted
            for (key, cur_val) in cur_obj {
                let key_path = path.child(key.clone());

                if let Some(dep_val) = dep_obj.get(key) {
                    if cur_val != dep_val {
                        // Both objects: recurse; otherwise treat as leaf modification
                        if cur_val.is_object() && dep_val.is_object() {
                            collect_field_edits(cur_val, dep_val, &key_path, edits);
                        } else {
                            edits.push(nickel::ast_utils::FieldEdit::Modify {
                                path: key_path,
                                new_value: dep_val.clone(),
                            });
                        }
                    }
                } else {
                    // Key in current but not deployed -> Delete
                    edits.push(nickel::ast_utils::FieldEdit::Delete { path: key_path });
                }
            }
            // Keys added (in deployed but not current)
            for (key, dep_val) in dep_obj {
                if !cur_obj.contains_key(key) {
                    edits.push(nickel::ast_utils::FieldEdit::Insert {
                        path: path.child(key.clone()),
                        value: dep_val.clone(),
                    });
                }
            }
        }
        _ => {
            // Leaf values that differ
            if current != deployed && !path.is_root() {
                edits.push(nickel::ast_utils::FieldEdit::Modify {
                    path: path.clone(),
                    new_value: deployed.clone(),
                });
            }
        }
    }
}

/// Build a merged JSON value by starting from the target JSON and applying
/// per-key decisions. Keys resolved to `Source` take the generated/source value;
/// keys resolved to `Target` keep the deployed target value.
///
/// `decisions` maps structured key paths to the side that should win.
pub fn build_merged_json(
    source_json: &serde_json::Value,
    target_json: &serde_json::Value,
    decisions: &std::collections::HashMap<KeyPath, KeyResolution>,
) -> serde_json::Value {
    merge_values(source_json, target_json, decisions, &KeyPath::root())
}

/// Recursively merge two JSON values according to per-key decisions.
fn merge_values(
    source: &serde_json::Value,
    target: &serde_json::Value,
    decisions: &std::collections::HashMap<KeyPath, KeyResolution>,
    path: &KeyPath,
) -> serde_json::Value {
    if let Some(&resolution) = decisions.get(path) {
        return match resolution {
            KeyResolution::Source => source.clone(),
            KeyResolution::Target => target.clone(),
        };
    }

    match (source, target) {
        (serde_json::Value::Object(source_obj), serde_json::Value::Object(target_obj)) => {
            let mut merged = serde_json::Map::new();

            // Start with all target keys.
            for (key, target_val) in target_obj {
                let key_path = path.child(key.clone());

                if let Some(&resolution) = decisions.get(&key_path) {
                    match resolution {
                        KeyResolution::Source => {
                            // Source wins: use source value if it exists, otherwise omit.
                            if let Some(source_val) = source_obj.get(key) {
                                merged.insert(key.clone(), source_val.clone());
                            }
                        }
                        KeyResolution::Target => {
                            merged.insert(key.clone(), target_val.clone());
                        }
                    }
                } else if let Some(source_val) = source_obj.get(key) {
                    // No decision at this exact path -- recurse into sub-objects
                    merged.insert(
                        key.clone(),
                        merge_values(source_val, target_val, decisions, &key_path),
                    );
                } else {
                    // Key only in target, no decision -> keep target.
                    merged.insert(key.clone(), target_val.clone());
                }
            }

            // Keys only in source (Added changes)
            for (key, source_val) in source_obj {
                if target_obj.contains_key(key) {
                    continue; // Already handled above
                }
                let key_path = path.child(key.clone());

                if let Some(&resolution) = decisions.get(&key_path) {
                    if resolution == KeyResolution::Source {
                        merged.insert(key.clone(), source_val.clone());
                    }
                    // Target for an Added key means "don't add it" -> skip.
                } else {
                    // No decision for source-only key -> keep source value.
                    merged.insert(key.clone(), source_val.clone());
                }
            }

            serde_json::Value::Object(merged)
        }
        _ => {
            // For non-object values at this path, check the decision
            if let Some(&resolution) = decisions.get(path) {
                match resolution {
                    KeyResolution::Source => source.clone(),
                    KeyResolution::Target => target.clone(),
                }
            } else {
                // No decision -- default to target (conservative)
                target.clone()
            }
        }
    }
}

/// Pull specific keys from deployed config back into the .ncl file.
///
/// `pulled_keys` is the set of structured key paths where Target should be
/// applied back to Source in the .ncl rewrite.
/// `key_changes` optionally provides change type info per key to enable
/// structure-aware insertion and deletion.
pub fn pull_from_config_keys(
    ctx: &Context,
    order_name: &str,
    file_entry_index: usize,
    target: &Path,
    format: nickel::Format,
    pulled_keys: &[KeyPath],
    dry_run: bool,
) -> Result<PullReport> {
    pull_from_config_keys_with_changes(
        ctx,
        order_name,
        file_entry_index,
        target,
        format,
        pulled_keys,
        &[], // no change type info -- infer from diff
        dry_run,
    )
}

/// Pull specific keys with optional KeyChange metadata for insert/delete support.
#[allow(clippy::too_many_arguments)]
pub fn pull_from_config_keys_with_changes(
    ctx: &Context,
    order_name: &str,
    file_entry_index: usize,
    target: &Path,
    format: nickel::Format,
    pulled_keys: &[KeyPath],
    key_changes: &[KeyChange],
    dry_run: bool,
) -> Result<PullReport> {
    if pulled_keys.is_empty() {
        return Ok(PullReport::default()); // nothing to pull
    }

    let order_dir = ctx.orders_dir.join(order_name);
    let ncl_path = order_dir.join("order.ncl");

    let source = std::fs::read_to_string(&ncl_path)
        .with_context(|| format!("Failed to read {}", ncl_path.display()))?;

    let rewrite_result =
        nickel::ast_utils::locate_from_config(&source, file_entry_index, &ctx.metadata)?;

    let leaf_spans = rewrite_result.rewritable_spans();

    // Parse the deployed file
    let deployed_content = std::fs::read_to_string(target)
        .with_context(|| format!("Failed to read {}", target.display()))?;
    let renderer = get_renderer(format);
    let deployed_json = renderer
        .parse(&deployed_content)
        .with_context(|| format!("Failed to parse deployed file {}", target.display()))?;

    // Get current evaluated JSON
    let evaluator = nickel::NickelEvaluator::new(&ctx.metadata);
    let resolution = evaluator.resolve_config(&ncl_path, file_entry_index, Some(&deployed_json))?;
    let current_json = resolution
        .source
        .as_ref()
        .context("resolver did not produce a concrete resource")?;

    let base_indent = if let Some(first) = leaf_spans.first() {
        nickel::ast_utils::detect_indent_level(&source, first.value_start)
    } else {
        0
    };

    // Build a change type lookup from key_changes if provided
    let change_type_map: std::collections::HashMap<&KeyPath, &KeyChangeType> = key_changes
        .iter()
        .map(|kc| (&kc.path, &kc.change_type))
        .collect();

    // Check if any pulled keys are insertions or deletions
    let has_structural_changes = pulled_keys.iter().any(|k| {
        if let Some(ct) = change_type_map.get(k) {
            matches!(ct, KeyChangeType::Added | KeyChangeType::Removed)
        } else {
            let in_cur = nickel::ast_utils::json_get_segments(current_json, k.segments()).is_some();
            let in_dep =
                nickel::ast_utils::json_get_segments(&deployed_json, k.segments()).is_some();
            (in_dep && !in_cur) || (in_cur && !in_dep)
        }
    });

    // Try structure-aware rewrite if we have structural changes
    let outcome = if has_structural_changes {
        match nickel::structure_map::build_structure_map(&source, file_entry_index) {
            Ok(structure) => {
                let edits = build_field_edits_for_keys(
                    current_json,
                    &deployed_json,
                    pulled_keys,
                    &change_type_map,
                );
                nickel::ast_utils::surgical_rewrite_with_structure(
                    &source,
                    &structure,
                    leaf_spans,
                    &edits,
                    base_indent,
                    Some(current_json),
                )?
            }
            Err(_) => {
                // Fall back: only handle modifications
                if leaf_spans.is_empty() {
                    return Ok(PullReport {
                        applied: vec![],
                        unapplied: pulled_keys.to_vec(),
                    });
                }
                let selective_deployed =
                    build_selective_deployed(current_json, &deployed_json, pulled_keys);
                nickel::ast_utils::surgical_rewrite(
                    &source,
                    leaf_spans,
                    current_json,
                    &selective_deployed,
                    base_indent,
                )?
            }
        }
    } else {
        if leaf_spans.is_empty() {
            return Ok(PullReport {
                applied: vec![],
                unapplied: pulled_keys.to_vec(),
            });
        }
        // Only modifications -- use existing path
        let selective_deployed =
            build_selective_deployed(current_json, &deployed_json, pulled_keys);
        nickel::ast_utils::surgical_rewrite(
            &source,
            leaf_spans,
            current_json,
            &selective_deployed,
            base_indent,
        )?
    };

    // Classify each pulled key against the rewrite outcome. A pulled key is
    // applied when the rewrite touched it (or a leaf under/above it);
    // everything else is unapplied and must NOT be reported as resolved.
    let mut report = PullReport::default();
    for key in pulled_keys {
        if outcome.applied.iter().any(|p| paths_related(p, key)) {
            report.applied.push(key.clone());
        } else {
            report.unapplied.push(key.clone());
        }
    }

    if outcome.changed() {
        if dry_run {
            log::info(&format!(
                "[dry-run] Would update {} keys in {}",
                report.applied.len(),
                ncl_path.display()
            ));
        } else {
            crate::compose::replace_order_source(&ncl_path, &source, &outcome.new_source)
                .with_context(|| format!("Failed to write {}", ncl_path.display()))?;
        }
    }

    for field in rewrite_result.non_rewritable_fields() {
        if report
            .unapplied
            .iter()
            .any(|k| paths_related(k, &field.path))
        {
            log::warn(&format!(
                "Cannot apply Target -> Source for {}: {}; {}",
                field.name,
                field.reason,
                crate::commands::helpers::order_edit_hint(ctx, order_name)
            ));
        }
    }

    Ok(report)
}

/// Build FieldEdit list for specific pulled keys, using change type info.
///
/// Keys are structured segment paths, so nested keys — including keys that
/// contain literal dots or brackets — resolve unambiguously.
fn build_field_edits_for_keys(
    current: &serde_json::Value,
    deployed: &serde_json::Value,
    pulled_keys: &[KeyPath],
    change_types: &std::collections::HashMap<&KeyPath, &KeyChangeType>,
) -> Vec<nickel::ast_utils::FieldEdit> {
    pulled_keys
        .iter()
        .filter_map(|key| {
            let key_path = key.clone();

            let change_type = if let Some(ct) = change_types.get(key) {
                (*ct).clone()
            } else {
                let in_cur =
                    nickel::ast_utils::json_get_segments(current, key_path.segments()).is_some();
                let in_dep =
                    nickel::ast_utils::json_get_segments(deployed, key_path.segments()).is_some();
                if in_cur && in_dep {
                    KeyChangeType::Modified
                } else if in_dep && !in_cur {
                    KeyChangeType::Removed
                } else if in_cur && !in_dep {
                    KeyChangeType::Added
                } else {
                    return None;
                }
            };

            match change_type {
                KeyChangeType::Modified => {
                    let dep_val =
                        nickel::ast_utils::json_get_segments(deployed, key_path.segments())?;
                    Some(nickel::ast_utils::FieldEdit::Modify {
                        path: key_path,
                        new_value: dep_val.clone(),
                    })
                }
                KeyChangeType::Removed => {
                    let dep_val =
                        nickel::ast_utils::json_get_segments(deployed, key_path.segments())?;
                    Some(nickel::ast_utils::FieldEdit::Insert {
                        path: key_path,
                        value: dep_val.clone(),
                    })
                }
                KeyChangeType::Added => {
                    Some(nickel::ast_utils::FieldEdit::Delete { path: key_path })
                }
            }
        })
        .collect()
}

/// Build a JSON value where only selected keys take Target values;
/// all other keys keep their current Source values.
///
/// Selected keys are structured segment paths; the overlay walks both objects
/// in lockstep and replaces the subtree at any path that matches.
fn build_selective_deployed(
    current: &serde_json::Value,
    deployed: &serde_json::Value,
    pulled_keys: &[KeyPath],
) -> serde_json::Value {
    selective_overlay(current, deployed, pulled_keys, &KeyPath::root())
}

fn selective_overlay(
    current: &serde_json::Value,
    deployed: &serde_json::Value,
    pulled_keys: &[KeyPath],
    path: &KeyPath,
) -> serde_json::Value {
    if !path.is_root() && pulled_keys.contains(path) {
        return deployed.clone();
    }

    match (current, deployed) {
        (serde_json::Value::Object(cur_obj), serde_json::Value::Object(dep_obj)) => {
            let mut result = serde_json::Map::new();
            for (key, cur_val) in cur_obj {
                let key_path = path.child(key.clone());
                if let Some(dep_val) = dep_obj.get(key) {
                    result.insert(
                        key.clone(),
                        selective_overlay(cur_val, dep_val, pulled_keys, &key_path),
                    );
                } else {
                    // Key only in current; keep it (deletions are handled by
                    // FieldEdit::Delete in the structural path).
                    result.insert(key.clone(), cur_val.clone());
                }
            }
            // Keys only in deployed are picked up only if explicitly pulled
            // at this exact path or under it.
            for (key, dep_val) in dep_obj {
                if cur_obj.contains_key(key) {
                    continue;
                }
                let key_path = path.child(key.clone());
                if pulled_keys
                    .iter()
                    .any(|k| k.segments().starts_with(key_path.segments()))
                {
                    result.insert(key.clone(), dep_val.clone());
                }
            }
            serde_json::Value::Object(result)
        }
        _ => {
            if !pulled_keys.is_empty() && path.is_root() {
                deployed.clone()
            } else {
                current.clone()
            }
        }
    }
}

/// Display a sync conflict diff for a file
pub fn display_conflict(
    order_name: &str,
    name: &str,
    target: &Path,
    diff: &DiffResult,
    home_dir: &Path,
) {
    let target_display = shorten_path(target, home_dir);
    println!(
        "\n  {}:{} ({})",
        style(order_name).cyan(),
        name,
        target_display
    );
    for line in diff.output.lines() {
        println!("    {}", line);
    }
}

/// Shorten a path by replacing the home directory with ~
pub fn shorten_path(path: &Path, home_dir: &Path) -> String {
    let s = path.to_string_lossy();
    let home = home_dir.to_string_lossy();
    if s.starts_with(home.as_ref()) {
        format!("~{}", &s[home.len()..])
    } else {
        s.into_owned()
    }
}

/// Annotation describing which side moved relative to the snapshot, for the
/// whole-file flow. `None` (returned by `compute_file_annotation`) means no
/// snapshot was available, so no annotation is emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileAnnotation {
    /// snapshot == target, snapshot != source -> suggest Source -> Target.
    SourceChanged,
    /// snapshot == source, snapshot != target -> suggest Target -> Source.
    DeployedChanged,
    /// All three differ → real conflict.
    BothChanged,
    /// Target file no longer exists on disk; snapshot still does.
    DeployedDeleted,
}

/// Compute the file-level annotation given the snapshot, rendered, and
/// deployed bytes. Returns `None` when the snapshot is missing — callers
/// then fall back to today's unannotated prompt.
pub fn compute_file_annotation(
    snapshot: Option<&[u8]>,
    rendered: &[u8],
    deployed: &[u8],
) -> Option<FileAnnotation> {
    let snap = snapshot?;
    let snap_eq_deployed = snap == deployed;
    let snap_eq_rendered = snap == rendered;
    Some(match (snap_eq_rendered, snap_eq_deployed) {
        (false, true) => FileAnnotation::SourceChanged,
        (true, false) => FileAnnotation::DeployedChanged,
        (false, false) => FileAnnotation::BothChanged,
        // (true, true) cannot happen: rendered == deployed means there's no
        // diff to prompt about, so this code path is not reached. Treat as
        // no annotation to be safe.
        (true, true) => return None,
    })
}

/// Compute the annotation for the case where the deployed target is gone
/// from disk but a snapshot still exists.
pub fn file_annotation_for_deleted_target(snapshot: Option<&[u8]>) -> Option<FileAnnotation> {
    snapshot.map(|_| FileAnnotation::DeployedDeleted)
}

impl FileAnnotation {
    /// Human-readable annotation line shown above the prompt.
    pub fn message(self) -> &'static str {
        match self {
            FileAnnotation::SourceChanged => "Source changed (suggests Source -> Target)",
            FileAnnotation::DeployedChanged => "Target changed (suggests Target -> Source)",
            FileAnnotation::BothChanged => "both Source and Target changed since Base",
            FileAnnotation::DeployedDeleted => "Target file was deleted",
        }
    }
}

/// Annotation describing which side moved at the level of a single key, for
/// the per-key from_config flow.
//
// `enum_variant_names` lints the shared `Changed` suffix, but the suffix
// keeps the variant names symmetric with `FileAnnotation` and parallel with
// the prompt-facing message wording. Suppressing here is intentional.
#[allow(clippy::enum_variant_names)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAnnotation {
    SourceChanged,
    DeployedChanged,
    BothChanged,
}

/// Compute the per-key annotation. Returns `None` when the snapshot is
/// missing entirely OR the snapshot has no value at the given key path.
pub fn compute_key_annotation(
    snapshot: Option<&serde_json::Value>,
    rendered: &serde_json::Value,
    deployed: &serde_json::Value,
    path: &KeyPath,
) -> Option<KeyAnnotation> {
    let snap = snapshot?;
    let snap_val = nickel::ast_utils::json_get_segments(snap, path.segments())?;
    let rendered_val = nickel::ast_utils::json_get_segments(rendered, path.segments());
    let deployed_val = nickel::ast_utils::json_get_segments(deployed, path.segments());
    let snap_eq_rendered = rendered_val.map(|v| v == snap_val).unwrap_or(false);
    let snap_eq_deployed = deployed_val.map(|v| v == snap_val).unwrap_or(false);
    Some(match (snap_eq_rendered, snap_eq_deployed) {
        (false, true) => KeyAnnotation::SourceChanged,
        (true, false) => KeyAnnotation::DeployedChanged,
        (false, false) => KeyAnnotation::BothChanged,
        (true, true) => return None,
    })
}

impl KeyAnnotation {
    pub fn message(self) -> &'static str {
        match self {
            KeyAnnotation::SourceChanged => "Source changed (suggests Source)",
            KeyAnnotation::DeployedChanged => "Target changed (suggests Target)",
            KeyAnnotation::BothChanged => "both Source and Target changed since Base",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use tempfile::TempDir;

    /// Test shorthand: build a KeyPath by splitting on '.' (only for keys
    /// without literal-dot segments; use `KeyPath::new` otherwise).
    fn kp(dotted: &str) -> KeyPath {
        KeyPath::new(dotted.split('.').map(str::to_string).collect())
    }

    #[test]
    fn test_shorten_path() {
        let home = PathBuf::from("/Users/test");
        assert_eq!(
            shorten_path(&PathBuf::from("/Users/test/.config/foo"), &home),
            "~/.config/foo"
        );
        assert_eq!(shorten_path(&PathBuf::from("/etc/foo"), &home), "/etc/foo");
    }

    #[test]
    fn pull_regular_target_replaces_source_atomically() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target");
        let source = temp.path().join("source");
        let previous = temp.path().join("previous-inode");
        std::fs::write(&target, "new contents").unwrap();
        std::fs::write(&source, "previous contents").unwrap();
        std::fs::hard_link(&source, &previous).unwrap();

        pull_regular_target(&target, &source).unwrap();

        assert_eq!(std::fs::read_to_string(&source).unwrap(), "new contents");
        assert_eq!(
            std::fs::read_to_string(previous).unwrap(),
            "previous contents"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pull_regular_target_preserves_target_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target");
        let source = temp.path().join("new/source");
        std::fs::write(&target, "executable").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o751)).unwrap();

        pull_regular_target(&target, &source).unwrap();

        assert_eq!(
            std::fs::metadata(&source).unwrap().permissions().mode() & 0o777,
            0o751
        );
    }

    #[cfg(unix)]
    #[test]
    fn pull_regular_target_refuses_target_symlinks() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target");
        let source = temp.path().join("source");
        let referent = temp.path().join("referent");
        std::fs::write(&referent, "referent").unwrap();
        std::fs::write(&source, "previous contents").unwrap();
        symlink(&referent, &target).unwrap();

        assert!(pull_regular_target(&target, &source).is_err());
        assert_eq!(
            std::fs::read_to_string(&source).unwrap(),
            "previous contents"
        );
    }

    #[cfg(unix)]
    #[test]
    fn pull_regular_target_does_not_overwrite_source_symlink_referent() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("target");
        let source = temp.path().join("source");
        let referent = temp.path().join("referent");
        std::fs::write(&target, "new contents").unwrap();
        std::fs::write(&referent, "unrelated").unwrap();
        symlink(&referent, &source).unwrap();

        pull_regular_target(&target, &source).unwrap();

        assert_eq!(std::fs::read_to_string(&source).unwrap(), "new contents");
        assert_eq!(std::fs::read_to_string(&referent).unwrap(), "unrelated");
        assert!(!std::fs::symlink_metadata(&source).unwrap().is_symlink());
    }

    #[test]
    fn test_build_selective_deployed_nested_key() {
        use serde_json::json;
        // semantic_diff_keys produces dotted paths like "window.opacity".
        // build_selective_deployed must resolve them through nested JSON.
        let current = json!({
            "window": {"opacity": 0.7, "decorations": "Buttonless"},
            "font": {"size": 12},
        });
        let deployed = json!({
            "window": {"opacity": 0.8, "decorations": "Buttonless"},
            "font": {"size": 12},
        });
        let pulled_keys = vec![kp("window.opacity")];
        let result = build_selective_deployed(&current, &deployed, &pulled_keys);
        assert_eq!(
            result,
            json!({
                "window": {"opacity": 0.8, "decorations": "Buttonless"},
                "font": {"size": 12},
            }),
            "Only window.opacity should adopt the Target value; got:\n{:#?}",
            result
        );
    }

    #[test]
    fn test_build_selective_deployed_literal_dot_bracket_segments() {
        use serde_json::json;
        // Regression for the vscode sync-back bug: every segment of the
        // pulled key is a literal key containing dots/brackets. Segment-wise
        // matching must reach the nested value; dotted-string matching never
        // could.
        let current = json!({
            "[javascript]": {
                "editor.codeActionsOnSave": { "source.fixAll.eslint": "explicit" }
            },
            "editor": { "fontSize": 13 },
        });
        let deployed = json!({
            "[javascript]": {
                "editor.codeActionsOnSave": { "source.fixAll.eslint": "always" }
            },
            "editor": { "fontSize": 14 },
        });
        let pulled = vec![KeyPath::new(vec![
            "[javascript]".into(),
            "editor.codeActionsOnSave".into(),
            "source.fixAll.eslint".into(),
        ])];
        let result = build_selective_deployed(&current, &deployed, &pulled);
        assert_eq!(
            result["[javascript]"]["editor.codeActionsOnSave"]["source.fixAll.eslint"],
            json!("always")
        );
        // Unpulled keys keep the Source value.
        assert_eq!(result["editor"]["fontSize"], json!(13));
    }

    #[test]
    fn test_paths_related_is_segmentwise() {
        let parent = KeyPath::new(vec![
            "[javascript]".into(),
            "editor.codeActionsOnSave".into(),
        ]);
        let leaf = parent.child("source.fixAll.eslint");
        assert!(paths_related(&parent, &leaf));
        assert!(paths_related(&leaf, &parent));
        assert!(paths_related(&leaf, &leaf));
        // Dotted-display overlap must NOT imply relatedness: "editor" is not
        // a segment prefix of "editor.codeActionsOnSave".
        let other = KeyPath::new(vec!["[javascript]".into(), "editor".into()]);
        assert!(!paths_related(&parent, &other));
    }

    #[test]
    fn test_build_merged_json_mixed() {
        use serde_json::json;
        let source = json!({"a": 1, "b": 2, "c": 3});
        let target = json!({"a": 10, "b": 20, "c": 30});
        let mut decisions = HashMap::new();
        decisions.insert(kp("a"), KeyResolution::Source);
        decisions.insert(kp("b"), KeyResolution::Target);
        // c has no decision -> defaults to target for unchanged keys

        let merged = build_merged_json(&source, &target, &decisions);
        assert_eq!(merged, json!({"a": 1, "b": 20, "c": 30}));
    }

    #[test]
    fn test_build_merged_json_added_key_source() {
        use serde_json::json;
        let source = json!({"a": 1, "new_key": "hello"});
        let target = json!({"a": 1});
        let mut decisions = HashMap::new();
        decisions.insert(kp("new_key"), KeyResolution::Source);

        let merged = build_merged_json(&source, &target, &decisions);
        assert_eq!(merged, json!({"a": 1, "new_key": "hello"}));
    }

    #[test]
    fn test_build_merged_json_added_key_target() {
        use serde_json::json;
        let source = json!({"a": 1, "new_key": "hello"});
        let target = json!({"a": 1});
        let mut decisions = HashMap::new();
        decisions.insert(kp("new_key"), KeyResolution::Target);

        let merged = build_merged_json(&source, &target, &decisions);
        assert_eq!(merged, json!({"a": 1}));
    }

    #[test]
    fn test_build_merged_json_removed_key_source() {
        use serde_json::json;
        let source = json!({"a": 1});
        let target = json!({"a": 1, "extra": "deployed"});
        let mut decisions = HashMap::new();
        decisions.insert(kp("extra"), KeyResolution::Source);

        let merged = build_merged_json(&source, &target, &decisions);
        assert_eq!(merged, json!({"a": 1}));
    }

    #[test]
    fn test_build_merged_json_removed_key_target() {
        use serde_json::json;
        let source = json!({"a": 1});
        let target = json!({"a": 1, "extra": "deployed"});
        let mut decisions = HashMap::new();
        decisions.insert(kp("extra"), KeyResolution::Target);

        let merged = build_merged_json(&source, &target, &decisions);
        assert_eq!(merged, json!({"a": 1, "extra": "deployed"}));
    }

    use crate::sync::{FileAnnotation, compute_file_annotation};

    #[test]
    fn file_annotation_source_changed_when_snapshot_equals_deployed() {
        let snapshot = Some(b"original".as_slice());
        let rendered = b"new-source";
        let deployed = b"original";
        assert_eq!(
            compute_file_annotation(snapshot, rendered, deployed),
            Some(FileAnnotation::SourceChanged)
        );
    }

    #[test]
    fn file_annotation_deployed_changed_when_snapshot_equals_rendered() {
        let snapshot = Some(b"original".as_slice());
        let rendered = b"original";
        let deployed = b"hand-edited";
        assert_eq!(
            compute_file_annotation(snapshot, rendered, deployed),
            Some(FileAnnotation::DeployedChanged)
        );
    }

    #[test]
    fn file_annotation_both_changed_when_all_three_differ() {
        let snapshot = Some(b"original".as_slice());
        let rendered = b"new-source";
        let deployed = b"hand-edited";
        assert_eq!(
            compute_file_annotation(snapshot, rendered, deployed),
            Some(FileAnnotation::BothChanged)
        );
    }

    #[test]
    fn file_annotation_none_when_snapshot_missing() {
        let snapshot: Option<&[u8]> = None;
        let rendered = b"new-source";
        let deployed = b"hand-edited";
        assert_eq!(compute_file_annotation(snapshot, rendered, deployed), None);
    }

    use crate::sync::{KeyAnnotation, compute_key_annotation};
    use serde_json::json;

    #[test]
    fn key_annotation_source_changed_when_snapshot_value_equals_deployed() {
        let snapshot = json!({ "font": { "size": 12 } });
        let rendered = json!({ "font": { "size": 14 } });
        let deployed = json!({ "font": { "size": 12 } });
        assert_eq!(
            compute_key_annotation(Some(&snapshot), &rendered, &deployed, &kp("font.size")),
            Some(KeyAnnotation::SourceChanged)
        );
    }

    #[test]
    fn key_annotation_deployed_changed_when_snapshot_value_equals_rendered() {
        let snapshot = json!({ "font": { "size": 12 } });
        let rendered = json!({ "font": { "size": 12 } });
        let deployed = json!({ "font": { "size": 18 } });
        assert_eq!(
            compute_key_annotation(Some(&snapshot), &rendered, &deployed, &kp("font.size")),
            Some(KeyAnnotation::DeployedChanged)
        );
    }

    #[test]
    fn key_annotation_both_changed_when_all_three_differ() {
        let snapshot = json!({ "font": { "size": 12 } });
        let rendered = json!({ "font": { "size": 14 } });
        let deployed = json!({ "font": { "size": 18 } });
        assert_eq!(
            compute_key_annotation(Some(&snapshot), &rendered, &deployed, &kp("font.size")),
            Some(KeyAnnotation::BothChanged)
        );
    }

    #[test]
    fn key_annotation_none_when_snapshot_missing_entirely() {
        let rendered = json!({ "font": { "size": 14 } });
        let deployed = json!({ "font": { "size": 18 } });
        assert_eq!(
            compute_key_annotation(None, &rendered, &deployed, &kp("font.size")),
            None
        );
    }

    #[test]
    fn key_annotation_none_when_snapshot_lacks_the_key() {
        let snapshot = json!({ "font": {} });
        let rendered = json!({ "font": { "size": 14 } });
        let deployed = json!({ "font": { "size": 18 } });
        assert_eq!(
            compute_key_annotation(Some(&snapshot), &rendered, &deployed, &kp("font.size")),
            None
        );
    }

    #[test]
    fn key_annotation_handles_nested_dotted_paths() {
        let snapshot = serde_json::json!({ "a": { "b": { "c": 1 } } });
        let rendered = serde_json::json!({ "a": { "b": { "c": 2 } } });
        let deployed = serde_json::json!({ "a": { "b": { "c": 1 } } });
        assert_eq!(
            compute_key_annotation(Some(&snapshot), &rendered, &deployed, &kp("a.b.c")),
            Some(KeyAnnotation::SourceChanged)
        );
    }

    #[test]
    fn array_pull_selective_keys_preserves_other_changes_and_trivia() {
        use clap::Parser;
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let root = temp.path().join("source");
        let order = root.join("orders/arrays");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&order).unwrap();
        let source = "{blend={files=[{name=\"settings.json\",from_config={\n  items = [\n    # keep\n    \"old\", # inline\n  ],\n  other = 1,\n}}]}}";
        let path = order.join("order.ncl");
        std::fs::write(&path, source).unwrap();
        let target = home.join("settings.json");
        std::fs::write(&target, json!({"items":["new"],"other":2}).to_string()).unwrap();
        let cli = crate::cli::Cli::parse_from([
            "blend",
            "--home",
            home.to_str().unwrap(),
            "--blend-dir",
            root.to_str().unwrap(),
            "sync",
        ]);
        let ctx = Context::new(&cli).unwrap();
        let report = pull_from_config_keys(
            &ctx,
            "arrays",
            0,
            &target,
            nickel::Format::Json,
            &[kp("items")],
            false,
        )
        .unwrap();
        assert_eq!(report.applied, vec![kp("items")]);
        assert!(report.unapplied.is_empty());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            source.replace("\"old\"", "\"new\"")
        );
    }

    #[test]
    fn array_pull_dry_run_plans_the_same_edits_without_writing() {
        use clap::Parser;
        for config in [
            "[\"old\"]",
            "[std.string.uppercase \"old\"]",
            "[\"old\",\"old\"]",
        ] {
            for selective in [false, true] {
                let temp = TempDir::new().unwrap();
                let root = temp.path().join("source");
                let home = temp.path().join("home");
                let order = root.join("orders/arrays");
                std::fs::create_dir_all(&home).unwrap();
                std::fs::create_dir_all(&order).unwrap();
                let source = format!(
                    "{{blend={{files=[{{name=\"settings.json\",from_config={config}}}]}}}}"
                );
                let path = order.join("order.ncl");
                std::fs::write(&path, &source).unwrap();
                let target = home.join("settings.json");
                // The duplicate case keeps one identical survivor, which is
                // ambiguous. The other cases exercise safe and computed edits.
                std::fs::write(
                    &target,
                    if config.contains(",") {
                        "[\"old\",\"new\"]"
                    } else {
                        "[\"new\"]"
                    },
                )
                .unwrap();
                let cli = crate::cli::Cli::parse_from([
                    "blend",
                    "--home",
                    home.to_str().unwrap(),
                    "--blend-dir",
                    root.to_str().unwrap(),
                    "sync",
                ]);
                let ctx = Context::new(&cli).unwrap();
                let pull = |dry_run| {
                    if selective {
                        pull_from_config_keys(
                            &ctx,
                            "arrays",
                            0,
                            &target,
                            nickel::Format::Json,
                            &[KeyPath::root()],
                            dry_run,
                        )
                        .unwrap()
                    } else {
                        pull_from_config(&ctx, "arrays", 0, &target, nickel::Format::Json, dry_run)
                            .unwrap()
                    }
                };
                let preview = pull(true);
                assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
                let actual = pull(false);
                assert_eq!(preview.applied, actual.applied);
                assert_eq!(preview.unapplied, actual.unapplied);
                assert_eq!(actual.any_applied(), config == "[\"old\"]");
            }
        }
    }
}
