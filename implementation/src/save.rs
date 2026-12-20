use anyhow::{Result, anyhow};
use serde_json::{Map, Value};

const COMMENT_START: &str = "..";

/// Whether a comment opens at `pos`: a `..` at the start of the input or after whitespace. A `..`
/// glued to the end of a token is part of that token.
pub(crate) fn starts_comment_at(content: &str, pos: usize) -> bool {
    content[pos..].starts_with(COMMENT_START)
        && content[..pos].chars().next_back().is_none_or(char::is_whitespace)
}

pub fn splice_key_into_ie(content: &str, key: &str, new_value: &Value) -> Result<String> {
    let Some((assignment_start, value_start)) = find_top_level_assignment(content, key) else {
        // The key isn't in the program yet (e.g. saving in a program that has no `save_states`
        // line). Rather than failing the save, append a fresh top-level declaration at the bottom.
        // `save_states` is written in call form — `save_states( … )` — which is exactly the key
        // immediately followed by the object rendered as `( … )`.
        return Ok(append_top_level(content, key, new_value));
    };
    let value_end = find_value_end(content, value_start)
        .ok_or_else(|| anyhow!("Could not find end of value for key '{key}'"))?;
    let line_start = content[..assignment_start]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let key_indent = &content[line_start..assignment_start];
    // The formatter's `indent` is the column of the value's *closing* delimiter — which sits under
    // the key — and it indents inner entries one step (+4) past that. So the base is the key's own
    // column, not one step in from it; adding a step here was what over-indented every entry.
    let formatted = format_ie_value(new_value, key_indent.len());

    let mut out = String::new();
    out.push_str(&content[..value_start]);
    out.push_str(&formatted);
    out.push_str(&content[value_end..]);
    Ok(out)
}

/// Appends a new top-level declaration for `key` at the end of the program, in call form
/// (`key( … )`): the key followed directly by the value rendered as interpolation-engine source.
/// Used when saving into a program that has no existing line for the key.
fn append_top_level(content: &str, key: &str, value: &Value) -> String {
    let mut out = String::from(content);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(key);
    out.push_str(&format_ie_value(value, 0));
    out.push('\n');
    out
}

pub(crate) fn find_top_level_assignment(content: &str, key: &str) -> Option<(usize, usize)> {
    let mut pos = 0;
    while pos < content.len() {
        let line_start = pos;
        let line_end = content[pos..]
            .find('\n')
            .map(|i| pos + i)
            .unwrap_or(content.len());
        let line = &content[line_start..line_end];
        let trimmed = line.trim_start();
        if !trimmed.starts_with(COMMENT_START) {
            let leading = line.len() - trimmed.len();
            if let Some(rest) = trimmed.strip_prefix(key) {
                let rest = rest.trim_start();
                if let Some(after_eq) = rest.strip_prefix('=') {
                    let assignment_start = line_start + leading;
                    let value_start = line_end - after_eq.len();
                    return Some((assignment_start, skip_ws_and_comments(content, value_start)));
                }
                if rest.starts_with('(') {
                    let assignment_start = line_start + leading;
                    let value_start = line_end - rest.len();
                    return Some((assignment_start, skip_ws_and_comments(content, value_start)));
                }
            }
        }
        pos = line_end.saturating_add(1);
    }
    None
}

pub(crate) fn skip_ws_and_comments(content: &str, mut pos: usize) -> usize {
    loop {
        while pos < content.len() {
            let ch = content[pos..].chars().next().unwrap();
            if !ch.is_whitespace() {
                break;
            }
            pos += ch.len_utf8();
        }
        if starts_comment_at(content, pos) {
            while pos < content.len() {
                let ch = content[pos..].chars().next().unwrap();
                pos += ch.len_utf8();
                if ch == '\n' {
                    break;
                }
            }
        } else {
            break;
        }
    }
    pos
}

pub(crate) fn find_value_end(content: &str, start: usize) -> Option<usize> {
    let opener = content[start..].chars().next()?;
    let closer = match opener {
        '(' => ')',
        '[' => ']',
        _ => return None,
    };
    let mut pos = start;
    let mut depth = 0usize;
    while pos < content.len() {
        let ch = content[pos..].chars().next()?;
        if ch == '\'' || ch == '"' {
            pos = skip_string(content, pos)?;
            continue;
        }
        if starts_comment_at(content, pos) {
            pos = skip_comment(content, pos);
            continue;
        }
        if ch == opener {
            depth += 1;
        } else if ch == closer {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(pos + ch.len_utf8());
            }
        }
        pos += ch.len_utf8();
    }
    None
}

pub(crate) fn skip_string(content: &str, start: usize) -> Option<usize> {
    let quote = content[start..].chars().next()?;
    let mut pos = start + quote.len_utf8();
    let triple =
        content[pos..].starts_with(quote) && content[pos + quote.len_utf8()..].starts_with(quote);
    if triple {
        pos += quote.len_utf8() * 2;
    }
    while pos < content.len() {
        let ch = content[pos..].chars().next()?;
        pos += ch.len_utf8();
        if ch == '\\' {
            if let Some(next) = content[pos..].chars().next() {
                pos += next.len_utf8();
            }
            continue;
        }
        if ch == quote {
            if !triple {
                return Some(pos);
            }
            if content[pos..].starts_with(quote)
                && content[pos + quote.len_utf8()..].starts_with(quote)
            {
                return Some(pos + quote.len_utf8() * 2);
            }
        }
    }
    None
}

fn skip_comment(content: &str, mut pos: usize) -> usize {
    while pos < content.len() {
        let ch = content[pos..].chars().next().unwrap();
        pos += ch.len_utf8();
        if ch == '\n' {
            break;
        }
    }
    pos
}

/// Renders a value as interpolation-language source, one entry per line. `indent` is the column of
/// the value's *closing* delimiter; inner entries sit one step (+4) past it. `format_ie_inline` is
/// the same source on one line.
pub fn format_ie_value(value: &Value, indent: usize) -> String {
    match value {
        Value::Array(items) => format_ie_array(items, indent),
        Value::Object(map) => format_ie_object(map, indent),
        scalar => format_ie_scalar(scalar),
    }
}

/// Renders a value as interpolation-language source on one line: `[a b]`,
/// `(foo=bar whitespace='is quoted')`. Parses back to the same value, like `format_ie_value`.
pub fn format_ie_inline(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(format_ie_inline).collect();
            format!("[{}]", items.join(" "))
        }
        Value::Object(map) => {
            let entries: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}={}", quote_string(k), format_ie_inline(v)))
                .collect();
            format!("({})", entries.join(" "))
        }
        scalar => format_ie_scalar(scalar),
    }
}

/// A scalar leaf. The language has no null: outside JSON is converted on entry
/// (`common::from_json`), so a null here is an engine bug, not a value to write.
fn format_ie_scalar(value: &Value) -> String {
    match value {
        Value::String(v) => quote_string(v),
        Value::Bool(v) => v.to_string(),
        Value::Number(v) => v.to_string(),
        Value::Null => unreachable!("{}", crate::common::NO_NULL),
        Value::Array(_) | Value::Object(_) => unreachable!("not a scalar"),
    }
}

fn format_ie_object(map: &Map<String, Value>, indent: usize) -> String {
    if map.is_empty() {
        return "()".to_string();
    }
    let pad = " ".repeat(indent);
    let inner = " ".repeat(indent + 4);
    let mut out = String::from("(\n");
    for (key, value) in map {
        out.push_str(&inner);
        // Keys are just strings.
        out.push_str(&quote_string(key));
        out.push_str(" = ");
        out.push_str(&format_ie_value(value, indent + 4));
        out.push('\n');
    }
    out.push_str(&pad);
    out.push(')');
    out
}

fn format_ie_array(items: &[Value], indent: usize) -> String {
    if items.is_empty() {
        return "[]".to_string();
    }
    let pad = " ".repeat(indent);
    let inner = " ".repeat(indent + 4);
    let mut out = String::from("[\n");
    for value in items {
        out.push_str(&inner);
        out.push_str(&format_ie_value(value, indent + 4));
        out.push('\n');
    }
    out.push_str(&pad);
    out.push(']');
    out
}

/// Whether `text` can be written bare and read back unchanged. A bare token ends at whitespace,
/// `.`, and the structural characters; `{` opens an interpolation and `\` escapes.
pub(crate) fn quote_string(text: &str) -> String {
    if crate::common::is_bare_value(text) {
        return text.to_string();
    }
    let mut out = String::from("'");
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            crate::common::ESCAPE => out.push('\\'),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod inline_key_tests {
    use super::*;

    #[test]
    fn generated_keys_round_trip_through_the_readable_spelling() {
        let runtime = format!("{}call_concat_1", crate::common::GENERATED_MARK);
        assert_eq!(inline_key(&runtime), "(inline_call_concat_1)");
        assert_eq!(runtime_key("(inline_call_concat_1)"), runtime);
        // A key the program named is untouched in both directions, parentheses included.
        assert_eq!(inline_key("name"), "name");
        assert_eq!(runtime_key("name"), "name");
        assert_eq!(runtime_key("(notours)"), "(notours)");
        // Nothing a save holds should carry the raw mark.
        let slot = map_slot_keys(
            &serde_json::json!({ "inserts": { runtime.clone(): "v", "x": "1" } })
                .as_object()
                .unwrap()
                .clone(),
            inline_key,
        );
        let text = format_ie_value(&Value::Object(slot), 0);
        assert!(text.contains("(inline_call_concat_1)"), "{text}");
        assert!(!text.contains(crate::common::GENERATED_MARK), "{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn splices_save_states_ie_object() {
        let source = ".. comment\nprint(text = 'x')\nsave_states()\n";
        let updated = splice_key_into_ie(source, "save_states", &json!({"1": {"label": "A"}}))
            .expect("splice");

        assert!(
            updated.contains("save_states(\n    1 = (\n        label = A\n    )\n)"),
            "entries should nest one step under the top-level key, got:\n{updated}"
        );
    }

    #[test]
    fn appends_save_states_when_missing() {
        // A program with no `save_states` line must not crash the save; the line is created at the
        // bottom of the file in call form.
        let source = "print(text = 'x')\n";
        let updated = splice_key_into_ie(source, "save_states", &json!({"1": {"label": "A"}}))
            .expect("splice should append rather than fail");
        assert!(
            updated.starts_with("print(text = 'x')\n"),
            "existing content is preserved, got:\n{updated}"
        );
        assert!(
            updated.contains("save_states(\n    1 = (\n        label = A\n    )\n)"),
            "a new save_states declaration is appended at the bottom, got:\n{updated}"
        );
        // The appended program re-parses, with the spliced state intact.
        let mut ctx =
            crate::model::ProgramLoadContext::new(std::path::PathBuf::from("/tmp/x.ie"), None)
                .unwrap();
        let dir = std::env::temp_dir().join("ie-save-append");
        std::fs::create_dir_all(&dir).unwrap();
        ctx.program_path = dir.join("prog.ie");
        std::fs::write(&ctx.program_path, &updated).unwrap();
        // The body still parses, and the appended slot is readable through the selective loader.
        crate::parser::load_program(&mut ctx).expect("re-parse appended program");
        let slot = crate::save_states::read_slot(&ctx.program_path, 1)
            .expect("read slot")
            .expect("slot 1 present");
        assert_eq!(slot.get("label").and_then(Value::as_str), Some("A"));
    }

    #[test]
    fn appends_save_states_when_file_lacks_trailing_newline() {
        // No trailing newline on the last line: the appended declaration still starts on its own.
        let updated = splice_key_into_ie("print(text = 'x')", "save_states", &json!({}))
            .expect("splice");
        assert_eq!(updated, "print(text = 'x')\nsave_states()\n");
    }

    #[test]
    fn strings_are_quoted_only_when_they_cannot_be_written_bare() {
        assert_eq!(quote_string("key"), "key");
        assert_eq!(quote_string("foo_bar"), "foo_bar");
        assert_eq!(quote_string("a-1"), "a-1");
        assert_eq!(quote_string("..key"), "'..key'");
        assert_eq!(quote_string("a.b"), "a.b");
        assert_eq!(quote_string("1.66"), "1.66");
        assert_eq!(quote_string("#key"), "#key");
        assert_eq!(quote_string("my/file.txt"), "my/file.txt");
        assert_eq!(quote_string("'key"), r"'\'key'");
        assert_eq!(quote_string("|key"), "'|key'");
        assert_eq!(quote_string("two words"), "'two words'");
        assert_eq!(quote_string("a{b}"), "'a{b}'");
        assert_eq!(quote_string("back\\slash"), r"'back\\slash'");
        assert_eq!(quote_string(""), "''");
    }

    #[test]
    fn awkward_keys_and_values_survive_a_splice_and_reload() {
        // Anything written bare must read back unchanged, on both sides of the `=`.
        let awkward = json!({
            "plain": "plain",
            "dotted": "a.b",
            "spaced": "two words",
            "escaped": "back\\slash",
            "braced": "a{b}",
            "empty": "",
            "punct": "3.14",
            "a.b": "dotted key",
            "with space": "spaced key",
        });
        let updated = splice_key_into_ie("print(text = 'x')\n", "save_states", &json!({"1": awkward.clone()}))
            .expect("splice");

        let mut ctx =
            crate::model::ProgramLoadContext::new(std::path::PathBuf::from("/tmp/x.ie"), None)
                .unwrap();
        let dir = std::env::temp_dir().join("ie-save-roundtrip");
        std::fs::create_dir_all(&dir).unwrap();
        ctx.program_path = dir.join("prog.ie");
        std::fs::write(&ctx.program_path, &updated).unwrap();
        crate::parser::load_program(&mut ctx).expect("re-parse spliced program");

        let slot = crate::save_states::read_slot(&ctx.program_path, 1)
            .expect("read slot")
            .expect("slot 1 present");
        assert_eq!(Value::Object(slot), awkward, "spliced source:\n{updated}");
    }

    #[test]
    fn keys_and_values_render_identically() {
        let rendered = format_ie_value(&json!({"foo": "foo", "a.b": "a.b"}), 0);
        assert_eq!(rendered, "(\n    foo = foo\n    a.b = a.b\n)");
    }

    #[test]
    fn blob_ref_round_trips_through_save_format() {
        // A blob is a plain reserved-key object, so save/load is free — but verify the .ie
        // text it serializes to parses back into the identical Ref value.
        let r = crate::blob::Ref::new("/img/a.png", Some("image/png".to_string()));
        let ie = format_ie_value(&r.to_value(), 0);
        let parsed = crate::parser::parse_insert_value(&ie).expect("re-parse saved blob");
        assert_eq!(crate::blob::Ref::from_value(&parsed), Some(r));
    }
}

/// How a generated insert key is spelled in a save state. `save_states` is part of the `.ie` source,
/// so the runtime's noncharacter prefix is written as `(inline_…)`: visible, typeable, and quoted by
/// `quote_string` because of the parentheses.
pub fn inline_key(key: &str) -> String {
    match key.strip_prefix(crate::common::GENERATED_MARK) {
        Some(rest) => format!("(inline_{rest})"),
        None => key.to_string(),
    }
}

/// The inverse of [`inline_key`]. A program that writes a key literally named `(inline_…)` would be
/// decoded as a generated one; the cost of that is the key being hidden from `show_inserts`, which
/// is not worth code to prevent.
pub fn runtime_key(key: &str) -> String {
    match key.strip_prefix("(inline_").and_then(|r| r.strip_suffix(')')) {
        Some(rest) if !rest.is_empty() => format!("{}{rest}", crate::common::GENERATED_MARK),
        _ => key.to_string(),
    }
}

/// Rewrites every key of a save slot's `inserts` (and the slot's own keys) between the two
/// spellings. Applied at the save/load boundary, so nothing else has to know about either form.
pub fn map_slot_keys(slot: &Map<String, Value>, f: fn(&str) -> String) -> Map<String, Value> {
    let mut out = Map::new();
    for (key, value) in slot {
        let value = match (key.as_str(), value) {
            ("inserts", Value::Object(inserts)) => {
                let mut mapped = Map::new();
                for (k, v) in inserts {
                    mapped.insert(f(k), v.clone());
                }
                Value::Object(mapped)
            }
            _ => value.clone(),
        };
        out.insert(f(key), value);
    }
    out
}
