//! Fast, selective access to a program's `save_states(...)` block.
//!
//! `save_states` is engine-generated and, by language rule, is always the final top-level
//! statement in a `.ie` file (see the spec). With large embedded blobs a single slot can be tens
//! of megabytes, so the naive "read the whole file and parse everything" path is what made
//! starting/loading/saving slow. This module exploits the end-of-file guarantee:
//!
//! * [`read_body`] streams the file only up to the `save_states(` line — the program body the
//!   parser and analyzer actually need — and never touches the (huge) tail.
//! * [`slot_labels`] / [`read_slot`] parse only the bytes of the one slot (or one `label`) asked
//!   for, byte-skipping every other slot's blob data instead of materializing it.
//! * [`write_slot`] rewrites the block by copying untouched slots verbatim (no parse / re-encode)
//!   and formatting only the slot being written.

use crate::save::{
    find_top_level_assignment, find_value_end, format_ie_value, quote_string, skip_string,
    skip_ws_and_comments,
};
use anyhow::{anyhow, Result};
use serde_json::{Map, Value};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;

const KEY: &str = "save_states";
pub const MAX_SLOTS: usize = 9;

/// Reads a program file up to — but not including — its top-level `save_states(` statement,
/// returning the program body. Because `save_states` is required to be the last statement, the
/// body is everything the parser/analyzer need, and this stops reading before the (potentially
/// enormous) serialized-state tail. Line-based, matching the save/splice path's notion of a
/// top-level statement (a `save_states(` at the start of a line, ignoring leading whitespace).
pub fn read_body(path: &Path) -> Result<String> {
    let mut reader = BufReader::new(File::open(path)?);
    let mut body = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_start();
        if !trimmed.starts_with("..") {
            if let Some(rest) = trimmed.strip_prefix(KEY) {
                // Only the call form `save_states( … )` is the save-states statement; anything else
                // (e.g. an insert that merely starts with the same letters) is program body.
                if rest.trim_start().starts_with('(') {
                    break;
                }
            }
        }
        body.push_str(&line);
    }
    Ok(body)
}

/// Locates the top-level `save_states( … )` call in `content`, returning
/// `(statement_start, args_open, args_close)` where `args_open` is the byte index of `(` and
/// `args_close` is one past the matching `)`.
fn locate(content: &str) -> Option<(usize, usize, usize)> {
    let (stmt_start, args_open) = find_top_level_assignment(content, KEY)?;
    let args_close = find_value_end(content, args_open)?;
    Some((stmt_start, args_open, args_close))
}

/// Walks the `key = value` entries of the object spanning `content[open..close]` (`open` at `(`,
/// `close` one past `)`), returning `(key, value_start, value_end)` for each without parsing the
/// values. Big blob values are skipped by delimiter matching, not materialized.
fn object_entries(content: &str, open: usize, close: usize) -> Result<Vec<(String, usize, usize)>> {
    let mut pos = open + 1;
    let end = close - 1;
    let mut out = Vec::new();
    while pos < end {
        pos = skip_ws_and_comments(content, pos);
        if pos >= end {
            break;
        }
        let (key, after_key) = read_key(content, pos)?;
        let eq = skip_ws_and_comments(content, after_key);
        if !content[eq..].starts_with('=') {
            return Err(anyhow!("expected '=' after key '{key}' in save_states"));
        }
        let val_start = skip_ws_and_comments(content, eq + 1);
        let val_end = skip_value(content, val_start)?;
        out.push((key, val_start, val_end));
        pos = val_end;
    }
    Ok(out)
}

/// Reads an entry key (bare identifier/number, or a quoted string) starting at `start`, returning
/// the decoded key and the byte index just past it.
fn read_key(content: &str, start: usize) -> Result<(String, usize)> {
    let start = skip_ws_and_comments(content, start);
    let ch = content[start..]
        .chars()
        .next()
        .ok_or_else(|| anyhow!("expected a key in save_states"))?;
    if ch == '\'' || ch == '"' {
        let end = skip_string(content, start).ok_or_else(|| anyhow!("unterminated key string"))?;
        let key = crate::parser::parse_insert_value(&content[start..end])?
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("save_states key is not a string"))?;
        Ok((key, end))
    } else {
        let mut pos = start;
        while pos < content.len() {
            let c = content[pos..].chars().next().unwrap();
            if c.is_whitespace() || c == '=' {
                break;
            }
            pos += c.len_utf8();
        }
        Ok((content[start..pos].to_string(), pos))
    }
}

/// Returns the byte index just past the value starting at `start`, without parsing it: strings and
/// bracketed `( … )` / `[ … ]` values are matched by their delimiters; bare scalars (numbers,
/// `true`/`false`/`NULL`) run to the next whitespace, comment, or closing delimiter.
fn skip_value(content: &str, start: usize) -> Result<usize> {
    let start = skip_ws_and_comments(content, start);
    let ch = content[start..]
        .chars()
        .next()
        .ok_or_else(|| anyhow!("unexpected end of save_states value"))?;
    match ch {
        '\'' | '"' => skip_string(content, start).ok_or_else(|| anyhow!("unterminated string")),
        '(' | '[' => find_value_end(content, start).ok_or_else(|| anyhow!("unbalanced delimiter")),
        _ => {
            let mut pos = start;
            while pos < content.len() {
                if crate::save::starts_comment_at(content, pos) {
                    break;
                }
                let c = content[pos..].chars().next().unwrap();
                if c.is_whitespace() || matches!(c, ')' | ']' | ',') {
                    break;
                }
                pos += c.len_utf8();
            }
            Ok(pos)
        }
    }
}

/// Reads the label of every slot (`1..=MAX_SLOTS`) without materializing slot data. Index `i` of
/// the result is slot `i + 1`: `None` if that slot is absent, else its label (or a placeholder if
/// the slot has no `label` field).
pub fn slot_labels(path: &Path) -> Result<Vec<Option<String>>> {
    let content = fs::read_to_string(path)?;
    let mut labels = vec![None; MAX_SLOTS];
    let Some((_, open, close)) = locate(&content) else {
        return Ok(labels);
    };
    for (key, vs, _ve) in object_entries(&content, open, close)? {
        let Ok(idx) = key.parse::<usize>() else {
            continue;
        };
        if !(1..=MAX_SLOTS).contains(&idx) {
            continue;
        }
        labels[idx - 1] = Some(slot_label(&content, vs)?);
    }
    Ok(labels)
}

/// Extracts just the `label` string of the slot object whose value begins at `value_start`,
/// byte-skipping the slot's other (potentially huge) fields.
fn slot_label(content: &str, value_start: usize) -> Result<String> {
    let vs = skip_ws_and_comments(content, value_start);
    if !content[vs..].starts_with('(') {
        return Ok("(Unlabelled Slot)".to_string());
    }
    let close = find_value_end(content, vs).ok_or_else(|| anyhow!("unbalanced slot object"))?;
    for (k, lvs, lve) in object_entries(content, vs, close)? {
        if k == "label" {
            if let Some(s) = crate::parser::parse_insert_value(&content[lvs..lve])?.as_str() {
                return Ok(s.to_string());
            }
        }
    }
    Ok("(Unlabelled Slot)".to_string())
}

/// Parses and returns only slot `index`'s stored state (`None` if the slot is absent). Every other
/// slot's bytes are byte-skipped, so a load pays for one slot's data, not the whole block.
pub fn read_slot(path: &Path, index: usize) -> Result<Option<Map<String, Value>>> {
    let content = fs::read_to_string(path)?;
    let Some((_, open, close)) = locate(&content) else {
        return Ok(None);
    };
    let key = index.to_string();
    for (k, vs, ve) in object_entries(&content, open, close)? {
        if k == key {
            let value = crate::parser::parse_insert_value(&content[vs..ve])?;
            return Ok(value
                .as_object()
                .map(|slot| crate::save::map_slot_keys(slot, crate::save::runtime_key)));
        }
    }
    Ok(None)
}

/// Writes `slot` into save-state slot `index`, rewriting the file. Untouched slots are copied
/// verbatim (their bytes are never parsed or re-encoded); only the written slot is formatted. If
/// the file has no `save_states` block yet, one is appended.
pub fn write_slot(path: &Path, index: usize, slot: &Value) -> Result<()> {
    let content = fs::read_to_string(path)?;
    let updated = splice_slot(&content, index, slot)?;
    fs::write(path, updated)?;
    Ok(())
}

fn splice_slot(content: &str, index: usize, slot: &Value) -> Result<String> {
    let key = index.to_string();
    let Some((stmt_start, open, close)) = locate(content) else {
        let mut obj = Map::new();
        obj.insert(key, slot.clone());
        return crate::save::splice_key_into_ie(content, KEY, &Value::Object(obj));
    };
    let entries = object_entries(content, open, close)?;

    let mut block = String::from("save_states(\n");
    let mut replaced = false;
    for (k, vs, ve) in &entries {
        block.push_str("    ");
        block.push_str(&quote_string(k));
        block.push_str(" = ");
        if *k == key {
            block.push_str(&format_ie_value(slot, 4));
            replaced = true;
        } else {
            // Copy the untouched slot's value verbatim — no parse, no re-encode.
            block.push_str(content[*vs..*ve].trim_end());
        }
        block.push('\n');
    }
    if !replaced {
        block.push_str("    ");
        block.push_str(&quote_string(&key));
        block.push_str(" = ");
        block.push_str(&format_ie_value(slot, 4));
        block.push('\n');
    }
    block.push(')');

    let mut out = String::with_capacity(content.len() + block.len());
    out.push_str(&content[..stmt_start]);
    out.push_str(&block);
    out.push_str(&content[close..]);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn write_temp(name: &str, content: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(name);
        let mut f = File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    #[test]
    fn read_body_stops_before_save_states() {
        let src = "print(text = 'hi')\nsave_states(\n    1 = (\n        label = 'A'\n    )\n)\n";
        let path = write_temp("ss_read_body.ie", src);
        let body = read_body(&path).unwrap();
        assert_eq!(body, "print(text = 'hi')\n");
    }

    #[test]
    fn read_body_returns_whole_file_without_save_states() {
        let src = "print(text = 'hi')\n";
        let path = write_temp("ss_no_save_states.ie", src);
        assert_eq!(read_body(&path).unwrap(), src);
    }

    #[test]
    fn read_body_ignores_save_states_lookalike_insert() {
        // A bare insert named similarly must not be mistaken for the block boundary.
        let src = "save_states_note = 'x'\nsave_states()\n";
        let path = write_temp("ss_lookalike.ie", src);
        assert_eq!(read_body(&path).unwrap(), "save_states_note = 'x'\n");
    }

    #[test]
    fn labels_read_without_materializing_other_slots() {
        let src = "p(text='x')\nsave_states(\n    1 = (\n        label = 'First'\n        order_index = 3\n    )\n    3 = (\n        order_index = 1\n        label = 'Third'\n    )\n)\n";
        let path = write_temp("ss_labels.ie", src);
        let labels = slot_labels(&path).unwrap();
        assert_eq!(labels[0].as_deref(), Some("First"));
        assert_eq!(labels[1], None);
        assert_eq!(labels[2].as_deref(), Some("Third"));
    }

    #[test]
    fn read_slot_parses_only_the_requested_slot() {
        let src = "p(text='x')\nsave_states(\n    2 = (\n        label = 'Two'\n        order_index = 5\n    )\n)\n";
        let path = write_temp("ss_read_slot.ie", src);
        let slot = read_slot(&path, 2).unwrap().expect("slot 2 present");
        assert_eq!(slot.get("label").and_then(Value::as_str), Some("Two"));
        assert!(read_slot(&path, 1).unwrap().is_none());
    }

    #[test]
    fn write_slot_preserves_other_slots_verbatim() {
        let src = "p(text='x')\nsave_states(\n    1 = (\n        label = 'keep'\n        blob = 'BIGDATA'\n    )\n)\n";
        let path = write_temp("ss_write_slot.ie", src);
        write_slot(&path, 2, &json!({ "label": "new" })).unwrap();
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.contains("blob = 'BIGDATA'"), "slot 1 kept:\n{after}");
        // Both slots re-locate and parse back correctly.
        assert_eq!(
            read_slot(&path, 1).unwrap().unwrap().get("label").and_then(Value::as_str),
            Some("keep")
        );
        assert_eq!(
            read_slot(&path, 2).unwrap().unwrap().get("label").and_then(Value::as_str),
            Some("new")
        );
    }

    #[test]
    fn write_slot_replaces_existing_slot_in_place() {
        let src = "p(text='x')\nsave_states(\n    1 = (\n        label = 'old'\n    )\n)\n";
        let path = write_temp("ss_replace_slot.ie", src);
        write_slot(&path, 1, &json!({ "label": "updated" })).unwrap();
        assert_eq!(
            read_slot(&path, 1).unwrap().unwrap().get("label").and_then(Value::as_str),
            Some("updated")
        );
    }

    #[test]
    fn write_slot_appends_block_when_absent() {
        let src = "p(text='x')\n";
        let path = write_temp("ss_append_block.ie", src);
        write_slot(&path, 1, &json!({ "label": "first" })).unwrap();
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.starts_with("p(text='x')\n"), "body preserved:\n{after}");
        assert_eq!(
            read_slot(&path, 1).unwrap().unwrap().get("label").and_then(Value::as_str),
            Some("first")
        );
    }
}
