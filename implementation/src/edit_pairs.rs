//! Human-in-the-loop capture of `chat` generations: renders one exchange as editable plain text,
//! parses the edited text back, and appends preference rows to a JSONL file.

use anyhow::{Result, anyhow};
use serde_json::{Map, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

const OPEN: &str = "<|";
const CLOSE: &str = "|>";
/// Marks a section whose body is JSON rather than text: `content` that is null or a block array,
/// and structured fields like `tool_calls`.
const JSON_MARK: &str = " json";

/// One message per `<|role|>` header, one `<|.field|>` header per field other than `role` and a
/// plain-string `content` (which is the role header's own body). Bodies are verbatim text, so
/// newlines and quotes read as themselves.
fn render(messages: &[Map<String, Value>]) -> String {
    let mut out = String::new();
    for message in messages {
        let role = message.get("role").map(value_text).unwrap_or_default();
        let inline_content = match message.get("content") {
            Some(Value::String(s)) => Some(s.clone()),
            _ => None,
        };
        push_section(&mut out, &role, inline_content.as_deref().unwrap_or(""));
        for (key, value) in message {
            if key == "role" || (key == "content" && inline_content.is_some()) {
                continue;
            }
            match value {
                Value::String(s) => push_section(&mut out, &format!(".{key}"), s),
                other => push_section(
                    &mut out,
                    &format!(".{key}{JSON_MARK}"),
                    &serde_json::to_string_pretty(other).unwrap_or_default(),
                ),
            }
        }
    }
    out
}

fn parse(text: &str) -> Result<Vec<Map<String, Value>>> {
    let mut messages: Vec<Map<String, Value>> = Vec::new();
    let mut section: Option<String> = None;
    let mut body = String::new();

    for line in text.split_inclusive('\n') {
        if let Some(name) = header_name(line) {
            flush_section(section.as_deref(), &mut body, &mut messages)?;
            section = Some(name);
            continue;
        }
        body.push_str(unescape_line(line).as_ref());
    }
    flush_section(section.as_deref(), &mut body, &mut messages)?;
    Ok(messages)
}

fn flush_section(
    section: Option<&str>,
    body: &mut String,
    messages: &mut Vec<Map<String, Value>>,
) -> Result<()> {
    let Some(name) = section else {
        if !body.trim().is_empty() {
            return Err(anyhow!(
                "edit-pairs: text before the first {OPEN}role{CLOSE} header"
            ));
        }
        body.clear();
        return Ok(());
    };
    // Editors normalize trailing blank lines, so a body never keeps them.
    while body.ends_with('\n') {
        body.pop();
    }
    let (field, is_json) = match name.strip_suffix(JSON_MARK) {
        Some(stripped) => (stripped, true),
        None => (name, false),
    };
    let value = if is_json {
        serde_json::from_str(body)
            .map_err(|e| anyhow!("edit-pairs: section '{field}' is not valid JSON: {e}"))?
    } else {
        Value::String(std::mem::take(body))
    };
    match field.strip_prefix('.') {
        Some(key) => {
            let message = messages.last_mut().ok_or_else(|| {
                anyhow!("edit-pairs: field '{key}' appears before any {OPEN}role{CLOSE} header")
            })?;
            message.insert(key.to_string(), value);
        }
        None => {
            let mut message = Map::new();
            message.insert("role".to_string(), Value::String(field.to_string()));
            message.insert("content".to_string(), value);
            messages.push(message);
        }
    }
    body.clear();
    Ok(())
}

/// The prompt, the output as generated, and the output as the user would rather have it.
#[derive(Debug, Clone, PartialEq)]
pub struct Pair {
    pub messages: Vec<Map<String, Value>>,
    pub rejected: Value,
    pub chosen: Value,
}

/// The editable document: the messages, then the generated output, then a copy of it for the user
/// to rewrite. `rejected` and `chosen` are the assistant's payload — the reply text on its own, or
/// an object when the turn also carried reasoning or tool calls.
pub fn render_pair(messages: &[Map<String, Value>], rejected: &Value) -> String {
    let mut sections = messages.to_vec();
    sections.push(output_section("rejected", rejected));
    sections.push(output_section("chosen", rejected));
    render(&sections)
}

pub fn parse_pair(text: &str) -> Result<Pair> {
    let mut messages = parse(text)?;
    let chosen = take_output(&mut messages, "chosen")?;
    let rejected = take_output(&mut messages, "rejected")?;
    Ok(Pair {
        messages,
        rejected,
        chosen,
    })
}

pub fn append(path: &Path, generation_args: &Value, pair: &Pair) -> Result<()> {
    let row = serde_json::json!({
        "chosen": pair.chosen,
        "rejected": pair.rejected,
        "generation_args": generation_args,
        "messages": pair.messages,
    });
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(file, "{}", serde_json::to_string(&row)?)?;
    Ok(())
}

fn output_section(name: &str, output: &Value) -> Map<String, Value> {
    let mut section = Map::new();
    section.insert("role".to_string(), Value::String(name.to_string()));
    match output {
        Value::Object(fields) => section.extend(fields.clone()),
        other => {
            section.insert("content".to_string(), other.clone());
        }
    }
    section
}

fn take_output(messages: &mut Vec<Map<String, Value>>, name: &str) -> Result<Value> {
    let is_named = messages
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        == Some(name);
    if !is_named {
        return Err(anyhow!(
            "edit-pairs: the document must end with {OPEN}rejected{CLOSE} then {OPEN}chosen{CLOSE}"
        ));
    }
    let mut section = messages.pop().expect("last section checked above");
    section.remove("role");
    // A reply that is only text stays plain text in the row; reasoning or tool calls make it an
    // object carrying them alongside `content`.
    match section.remove("content") {
        Some(content) if section.is_empty() => Ok(content),
        Some(content) => {
            let mut out = Map::new();
            out.insert("content".to_string(), content);
            out.extend(section);
            Ok(Value::Object(out))
        }
        None => Ok(Value::Object(section)),
    }
}

fn push_section(out: &mut String, name: &str, body: &str) {
    out.push_str(OPEN);
    out.push_str(name);
    out.push_str(CLOSE);
    out.push('\n');
    for line in body.split_inclusive('\n') {
        // A body line that would read as a header (or as an escaped one) gains a backslash.
        if line.trim_start_matches('\\').starts_with(OPEN) {
            out.push('\\');
        }
        out.push_str(line);
    }
    out.push_str("\n\n");
}

fn header_name(line: &str) -> Option<String> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let inner = line.strip_prefix(OPEN)?.strip_suffix(CLOSE)?;
    (!inner.is_empty()).then(|| inner.to_string())
}

fn unescape_line(line: &str) -> std::borrow::Cow<'_, str> {
    let rest = line.strip_prefix('\\').unwrap_or(line);
    if rest.trim_start_matches('\\').starts_with(OPEN) && line.starts_with('\\') {
        std::borrow::Cow::Owned(rest.to_string())
    } else {
        std::borrow::Cow::Borrowed(line)
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn messages(value: Value) -> Vec<Map<String, Value>> {
        value
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m.as_object().unwrap().clone())
            .collect()
    }

    fn round_trip(value: Value) {
        let original = messages(value);
        let text = render(&original);
        assert_eq!(parse(&text).expect("parse"), original, "text was:\n{text}");
    }

    #[test]
    fn renders_plain_text_bodies() {
        let text = render(&messages(json!([
            {"role": "system", "content": "Be \"terse\".\nAlways."},
            {"role": "user", "content": "Hi"}
        ])));
        assert_eq!(
            text,
            "<|system|>\nBe \"terse\".\nAlways.\n\n<|user|>\nHi\n\n"
        );
    }

    #[test]
    fn round_trips_simple_conversation() {
        round_trip(json!([
            {"role": "system", "content": "Be terse."},
            {"role": "user", "content": "Hi"},
            {"role": "assistant", "content": "Hello"}
        ]));
    }

    #[test]
    fn round_trips_structured_fields() {
        round_trip(json!([
            {"role": "assistant", "content": Value::Null, "tool_calls": [
                {"id": "1", "type": "function",
                 "function": {"name": "sh", "arguments": "{\"c\": \"ls\"}"}}
            ]},
            {"role": "tool", "tool_call_id": "1", "content": "out"},
            {"role": "user", "content": [
                {"type": "text", "text": "look"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA"}}
            ]}
        ]));
    }

    #[test]
    fn round_trips_bodies_that_look_like_headers() {
        round_trip(json!([
            {"role": "user", "content": "<|user|>\n\\<|user|>\nplain <|user|> inline"}
        ]));
    }

    #[test]
    fn round_trips_empty_and_blank_content() {
        round_trip(json!([
            {"role": "user", "content": ""},
            {"role": "assistant", "content": "a\n\nb"}
        ]));
    }

    #[test]
    fn parse_accepts_edited_whitespace_at_the_end_of_a_body() {
        let parsed = parse("<|user|>\nHi\n\n\n\n<|assistant|>\nHo").expect("parse");
        assert_eq!(parsed, messages(json!([
            {"role": "user", "content": "Hi"},
            {"role": "assistant", "content": "Ho"}
        ])));
    }

    #[test]
    fn parse_rejects_text_before_the_first_header() {
        assert!(parse("stray\n<|user|>\nHi\n").is_err());
    }

    #[test]
    fn parse_rejects_a_field_without_a_message() {
        assert!(parse("<|.tool_call_id|>\n1\n").is_err());
    }

    #[test]
    fn the_document_opens_with_chosen_copied_from_rejected() {
        let text = render_pair(
            &messages(json!([{"role": "user", "content": "Say hi"}])),
            &json!("Hello"),
        );
        assert_eq!(
            text,
            "<|user|>\nSay hi\n\n<|rejected|>\nHello\n\n<|chosen|>\nHello\n\n"
        );
    }

    #[test]
    fn an_untouched_document_round_trips() {
        let msgs = messages(json!([
            {"role": "system", "content": "Be terse."},
            {"role": "user", "content": "Say hi"}
        ]));
        let rejected = json!("Hello");
        let pair = parse_pair(&render_pair(&msgs, &rejected)).expect("parse");
        assert_eq!(pair.messages, msgs);
        assert_eq!(pair.rejected, rejected);
        assert_eq!(pair.chosen, rejected);
    }

    #[test]
    fn edits_to_the_prompt_reach_the_pair() {
        let pair = parse_pair(
            "<|system|>\nBe terse. Arrr.\n\n<|user|>\nSay hi\n\n<|rejected|>\nHello\n\n<|chosen|>\nAhoy\n",
        )
        .expect("parse");
        assert_eq!(
            pair.messages,
            messages(json!([
                {"role": "system", "content": "Be terse. Arrr."},
                {"role": "user", "content": "Say hi"}
            ]))
        );
        assert_eq!(pair.rejected, json!("Hello"));
        assert_eq!(pair.chosen, json!("Ahoy"));
    }

    #[test]
    fn a_reply_with_reasoning_or_tool_calls_stays_an_object() {
        let rejected = json!({
            "content": "",
            "reasoning_content": "thinking",
            "tool_calls": [{"id": "1", "type": "function",
                            "function": {"name": "sh", "arguments": "{}"}}]
        });
        let msgs = messages(json!([{"role": "user", "content": "run ls"}]));
        let pair = parse_pair(&render_pair(&msgs, &rejected)).expect("parse");
        assert_eq!(pair.rejected, rejected);
        assert_eq!(pair.chosen, rejected);
    }

    #[test]
    fn parse_pair_rejects_a_document_without_the_two_outputs() {
        assert!(parse_pair("<|user|>\nHi\n\n<|rejected|>\nHo\n").is_err());
        assert!(parse_pair("<|user|>\nHi\n").is_err());
    }

    #[test]
    fn the_row_orders_chosen_rejected_args_then_messages() {
        let dir = std::env::temp_dir().join(format!("ie-edit-pairs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("pairs.jsonl");
        let _ = std::fs::remove_file(&path);
        let pair = Pair {
            messages: messages(json!([{"role": "user", "content": "Say hi"}])),
            rejected: json!("Hello"),
            chosen: json!("Ahoy"),
        };
        append(&path, &json!({"model": "m"}), &pair).expect("append");
        append(&path, &json!({"model": "m"}), &pair).expect("append");
        let written = std::fs::read_to_string(&path).expect("read");
        let _ = std::fs::remove_file(&path);
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 2, "append only");
        assert_eq!(
            lines[0],
            "{\"chosen\":\"Ahoy\",\"rejected\":\"Hello\",\"generation_args\":{\"model\":\"m\"},\"messages\":[{\"role\":\"user\",\"content\":\"Say hi\"}]}"
        );
    }
}
