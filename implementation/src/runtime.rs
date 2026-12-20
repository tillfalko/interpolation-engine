use std::borrow::Cow;
use crate::audio_web;
use crate::chat::{
    ChatArgs, ChatResult, ChatStats, ChatStreamCallbacks, build_chat_request_body,
    normalize_api_base_url, run_chat,
};
use crate::common::{resolve_path, wildcard_match};
use crate::interp::{
    ESCAPE, INSERT_START, INSERT_STOP, delete_interpdata, get_interpdata, get_simple_insertkey,
    interpolate_parts, recursive_escape, recursive_interpolate,
    recursive_unescape, render_embedded, set_interpdata, unescape_braces, value_to_string,
};
use crate::math::eval_math;
use crate::model::{FunctionDef, NamedProc, Program, ProgramLoadContext, Task};
use crate::parser::parse_function_interpolation;
use crate::ui::{UiCommandHandle, UiEvent, start_ui};
use anyhow::{Result, anyhow};
use async_recursion::async_recursion;
use chrono::Utc;
use futures::stream::{FuturesUnordered, StreamExt};
use rand::random;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::fs::OpenOptions;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use tokio::sync::Mutex;
use tokio::time::{Duration, sleep};
use tokio_util::sync::CancellationToken;

#[derive(Debug)]
pub struct UserVisibleError {
    message: String,
}

impl UserVisibleError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for UserVisibleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for UserVisibleError {}

const ANSI_GRAY: &str = "\x1b[90m";
const ANSI_RESET: &str = "\x1b[0m";

#[derive(Default)]
struct ThinkingDisplayState {
    displayed_reasoning: bool,
    inserted_output_gap: bool,
    tail: String,
    color_active: bool,
}

#[derive(Clone, Default)]
struct RuntimeStatus {
    current_model: Option<String>,
    current_api_url: Option<String>,
    last_chat: Option<LastChatStatus>,
    /// The most recent finished `chat`, kept for the menu's edit-pairs capture. Only recorded when
    /// `--edit-pairs-file` is set.
    last_exchange: Option<LastExchange>,
}

#[derive(Clone)]
struct LastExchange {
    generation_args: Value,
    /// The prompt as sent, without the reply.
    messages: Vec<Map<String, Value>>,
    /// The reply the model produced: its text, or an object when the turn also carried reasoning
    /// or tool calls.
    rejected: Value,
}

#[derive(Clone)]
struct LastChatStatus {
    model: Option<String>,
    api_url: Option<String>,
    stats: ChatStats,
    context_limit: Option<u64>,
}

#[derive(Clone)]
pub struct RuntimeOptions {
    /// Headless agent mode: drive the program through a file-backed session instead of the TUI.
    pub agent_mode: bool,
    /// Session file. Holds the serialized state, the printed transcript, and the pending input
    /// request, so a later invocation can resume exactly where this one halted.
    pub session_path: Option<PathBuf>,
    /// The one answer this invocation supplies (a "continue" call). The first input request the
    /// program reaches consumes it; the next request with no answer left is the halt point. `None`
    /// means a fresh start (halt at the very first request).
    pub agent_input: Option<String>,
    pub log_path: Option<PathBuf>,
    pub history_path: Option<PathBuf>,
    /// Append-only JSONL of edit pairs; `Some` adds the main-menu item that records them.
    pub edit_pairs_path: Option<PathBuf>,
    #[cfg(feature = "audio")]
    pub audio_port: u16,
}

#[derive(Clone)]
struct State {
    data: Map<String, Value>,
    scope_parent: Option<Arc<Mutex<State>>>,
    scope_read_keys: HashSet<String>,
    scope_write_keys: HashSet<String>,
    /// Where a `return` also goes: the caller's state and the target its call named. A
    /// non-atomic function calls `return` whenever it likes and each assignment is the caller's
    /// value at that moment, so every one is committed as it happens rather than only the last one
    /// once the call returns. An atomic function's scope holds its return value until the body finishes, so
    /// the same path commits it exactly once — the difference needs no special case here.
    result_forward: Option<(Arc<Mutex<State>>, OutputTarget)>,
    // A mirror of `data["output"]` rendered for the live terminal: identical text, but image blobs
    // are real kitty escapes instead of the `[image: …]` placeholders kept in `output` (which must
    // stay legible/small for save state and the agent payload). Not serialized — it only exists to
    // repaint the UI on a menu open/close without turning images back into placeholders. On a
    // non-graphics terminal (and in agent mode) it equals `output`.
    display_output: String,
}

struct Logger {
    file: Option<StdMutex<std::fs::File>>,
}

impl Logger {
    fn new(path: &Option<PathBuf>) -> Result<Self> {
        let file = if let Some(path) = path {
            Some(StdMutex::new(
                OpenOptions::new().create(true).append(true).open(path)?,
            ))
        } else {
            None
        };
        Ok(Self { file })
    }

    fn log(&self, event: &str, fields: Value) {
        let file = match self.file.as_ref() {
            Some(file) => file,
            None => return,
        };
        let map = match fields {
            Value::Object(map) => map,
            Value::Null => Map::new(),
            other => {
                let mut map = Map::new();
                map.insert("data".to_string(), other);
                map
            }
        };
        // Space between date and time (not the RFC3339 `T`) — this is a human-read log, not a
        // machine-parsed one, and the space is easier to scan.
        let ts = Utc::now().format("%Y-%m-%d %H:%M:%S%.3fZ").to_string();
        let Some(text) = format_pretty_event(event, &map, &ts) else {
            return;
        };
        if let Ok(mut guard) = file.lock() {
            let _ = writeln!(guard, "{}", text);
            let _ = guard.flush();
        }
    }
}

const PREVIEW_SHORT: usize = 80;
const PREVIEW_LONG: usize = 140;

/// Shared prefix for the value a fallible builtin returns on an *expected* runtime failure — a
/// missing file, an unreachable host, a read error. The failure is an ordinary string, not a crash,
/// so a program tests it with `{x} ?( 'Error: *' : … )` and an LLM reads it directly. Programmer
/// errors (a missing required argument, a type the analyzer rejects) still abort the program.
const ERROR_PREFIX: &str = "Error: ";

/// Builds the `Error: …` string value a fallible builtin returns for an expected runtime failure.
/// Braces are escaped like any stored text, so the message interpolates back out verbatim.
fn runtime_failure(detail: impl std::fmt::Display) -> Value {
    recursive_escape(Value::String(format!("{ERROR_PREFIX}{detail}")))
}

fn format_pretty_event(event: &str, fields: &Map<String, Value>, ts: &str) -> Option<String> {
    let mut lines = Vec::new();
    match event {
        "program_start" => {
            let program = map_string(fields, "program").unwrap_or_default();
            let order_len = map_i64(fields, "order_len").unwrap_or(0);
            let agent_mode = map_bool(fields, "agent_mode").unwrap_or(false);
            let audio_port = map_i64(fields, "audio_port")
                .map(|port| format!(", audio_port={port}"))
                .unwrap_or_default();
            lines.push(format!(
                "[{ts}] Program start: {program} (order_len={order_len}, agent_mode={agent_mode}{audio_port})"
            ));
        }
        "program_complete" => {
            lines.push(format!("[{ts}] Reached end of order list."));
        }
        "program_terminated" => {
            let tasks = map_string(fields, "tasks").unwrap_or_default();
            if tasks.is_empty() {
                lines.push(format!("[{ts}] Terminated by user."));
            } else {
                lines.push(format!("[{ts}] Terminated by user while executing: {tasks}."));
            }
        }
        "program_end" => {
            let success = map_bool(fields, "success").unwrap_or(true);
            if !success {
                lines.push(format!("[{ts}] Program ended with error."));
            }
        }
        "program_error" => {
            let error = map_string(fields, "error").unwrap_or_else(|| "unknown error".to_string());
            push_error_block(&mut lines, ts, "Runtime error", &error);
        }
        "task_start" => {
            let label = map_string(fields, "label").unwrap_or_else(|| "task".to_string());
            let inputs = fields
                .get("inputs")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            if inputs.is_empty() {
                lines.push(format!("[{ts}] {label}"));
            } else {
                lines.push(format!("[{ts}] {label}: {inputs}"));
            }
        }
        "user_input" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            let value = map_value(fields, "value")
                .map(|v| preview_value(v, PREVIEW_SHORT))
                .unwrap_or_else(|| "\"\"".to_string());
            if output_name.is_empty() {
                lines.push(format!("[{ts}] User entered {value}."));
            } else {
                lines.push(format!("[{ts}] User entered {value} -> {output_name}."));
            }
        }
        "user_edit" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            let bytes = map_i64(fields, "bytes").unwrap_or(0);
            if output_name.is_empty() {
                lines.push(format!("[{ts}] User edited text ({bytes} bytes)."));
            } else {
                lines.push(format!(
                    "[{ts}] User edited text -> {output_name} ({bytes} bytes)."
                ));
            }
        }
        "user_choice" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            let choice = map_value(fields, "choice")
                .map(|v| preview_value(v, PREVIEW_SHORT))
                .unwrap_or_else(|| "\"\"".to_string());
            let index = map_i64(fields, "index").unwrap_or(-1);
            if output_name.is_empty() {
                lines.push(format!("[{ts}] User selected {choice} (index {index})."));
            } else {
                lines.push(format!(
                    "[{ts}] User selected {choice} (index {index}) -> {output_name}."
                ));
            }
        }
        "random_choice" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            let choice = map_value(fields, "choice")
                .map(|v| preview_value(v, PREVIEW_SHORT))
                .unwrap_or_else(|| "\"\"".to_string());
            let index = map_i64(fields, "index").unwrap_or(-1);
            if output_name.is_empty() {
                lines.push(format!("[{ts}] Random choice {choice} (index {index})."));
            } else {
                lines.push(format!(
                    "[{ts}] Random choice {choice} (index {index}) -> {output_name}."
                ));
            }
        }
        "goto" => {
            let target = map_string(fields, "target").unwrap_or_default();
            lines.push(format!("[{ts}] goto -> {target}."));
        }
        "match" => {
            // Sub-entry: the subject and the 1-based branch it selected.
            let branch = map_i64(fields, "branch").unwrap_or(0);
            let value = map_string(fields, "value").unwrap_or_default();
            lines.push(format!("[{ts}]     match: {value} => branch {branch}"));
        }
        "replace_step" => {
            // One value-changing pass of a replace: `rule` is the 1-based rule that fired. The final
            // no-op pass (a rule matched but left the value unchanged, which is how `until stable`
            // stops) is never logged, so every step here is a real change.
            let rule = map_i64(fields, "rule").unwrap_or(0);
            let before = map_string(fields, "before").unwrap_or_default();
            let after = map_string(fields, "after").unwrap_or_default();
            lines.push(format!("[{ts}]     replace: {before} ={rule}=> {after}"));
        }
        "delete" | "delete_except" => {
            let count = map_i64(fields, "count").unwrap_or(0);
            let keys = fields
                .get("keys")
                .map(|v| preview_value(v, PREVIEW_LONG))
                .unwrap_or_default();
            if keys.is_empty() {
                lines.push(format!("[{ts}] {event}: {count} keys."));
            } else {
                lines.push(format!("[{ts}] {event}: {count} keys {keys}."));
            }
        }
        "math" => {
            // Sub-entry, like a replace step: the evaluated expression and the value it reduced to.
            // The header already shows the source input and what it interpolated to.
            let expression = map_string(fields, "expression").unwrap_or_default();
            let result = map_string(fields, "result").unwrap_or_default();
            lines.push(format!("[{ts}]     math: \"{expression}\" => \"{result}\""));
        }
        "write" => {
            let path = map_string(fields, "path").unwrap_or_default();
            let bytes = map_i64(fields, "bytes").unwrap_or(0);
            lines.push(format!("[{ts}] write: '{path}' ({bytes} bytes)."));
        }
        "speak" => {
            let voice = map_string(fields, "voice_sample_path").unwrap_or_default();
            let instruction = map_string(fields, "tts_instruction").unwrap_or_default();
            let speed = fields.get("voice_speed").map(value_to_string).unwrap_or_default();
            let text_len = map_i64(fields, "text_len").unwrap_or(0);
            lines.push(format!(
                "[{ts}] speak: voice_sample_path='{voice}' tts_instruction='{instruction}' \
                 voice_speed={speed} text_len={text_len}."
            ));
        }
        "chat_start" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            let messages = map_i64(fields, "messages").unwrap_or(0);
            lines.push(format!(
                "[{ts}] Chat start{} (messages={messages}).",
                named(&output_name)
            ));
        }
        "chat_error" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            let error = map_string(fields, "error").unwrap_or_default();
            let label = if output_name.is_empty() {
                "Chat error".to_string()
            } else {
                format!("Chat error: {output_name}")
            };
            push_error_block(&mut lines, ts, &label, &error);
            if let Some(messages) = fields.get("messages") {
                lines.push(format_chat_transcript(
                    messages,
                    fields.get("request_args"),
                    fields.get("assistant_reasoning"),
                    fields.get("assistant_raw"),
                    fields.get("assistant_tool_calls"),
                ));
            }
        }
        "chat_interrupted" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            lines.push(format!("[{ts}] Chat interrupted{}.", named(&output_name)));
            if let Some(messages) = fields.get("messages") {
                lines.push(format_chat_transcript(
                    messages,
                    fields.get("request_args"),
                    fields.get("assistant_reasoning"),
                    fields.get("assistant_raw"),
                    fields.get("assistant_tool_calls"),
                ));
            }
        }
        "chat_done" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            let outputs = map_i64(fields, "outputs").unwrap_or(0);
            let visual_len = map_i64(fields, "visual_len").unwrap_or(0);
            lines.push(format!(
                "[{ts}] Chat done{} (outputs={outputs}, visual_len={visual_len}).",
                named(&output_name)
            ));
            let messages = fields.get("messages");
            let assistant_reasoning = fields.get("assistant_reasoning");
            let assistant = fields.get("assistant_raw");
            let assistant_tool_calls = fields.get("assistant_tool_calls");
            if messages.is_some()
                || assistant_reasoning.is_some()
                || assistant.is_some()
                || assistant_tool_calls.is_some()
            {
                lines.push(format_chat_transcript(
                    messages.unwrap_or(&Value::Null),
                    fields.get("request_args"),
                    assistant_reasoning,
                    assistant,
                    assistant_tool_calls,
                ));
            }
        }
        "menu_save" => {
            let slot = map_i64(fields, "slot").unwrap_or(0);
            let label = map_string(fields, "label").unwrap_or_default();
            lines.push(format!("[{ts}] Saved slot {slot} ('{label}')."));
        }
        "menu_load" => {
            let slot = map_i64(fields, "slot").unwrap_or(0);
            let label = map_string(fields, "label").unwrap_or_default();
            lines.push(format!("[{ts}] Loaded slot {slot} ('{label}')."));
        }
        "menu_reload" => {
            lines.push(format!("[{ts}] Reloaded and restarted program."));
        }
        "menu_quit" => {
            lines.push(format!("[{ts}] Quit requested from menu."));
        }
        "tts" => {
            let msg = map_string(fields, "msg").unwrap_or_default();
            let error = fields.get("error").and_then(Value::as_bool).unwrap_or(false);
            let warning = fields.get("warning").and_then(Value::as_bool).unwrap_or(false);
            let tag = match (error, warning) {
                (true, _) => "TTS ERROR",
                (_, true) => "!!! TTS WARNING",
                _ => "TTS",
            };
            lines.push(format!("[{ts}] {tag}: {msg}"));
        }
        "chat_retry" => {
            let output_name = map_string(fields, "output_name").unwrap_or_default();
            let reason = map_string(fields, "reason").unwrap_or_default();
            let label = if output_name.is_empty() {
                "Chat retry".to_string()
            } else {
                format!("Chat retry: {output_name}")
            };
            let finish = fields
                .get("finish_reason")
                .and_then(Value::as_str)
                .map(|r| format!(", finish_reason {r}"))
                .unwrap_or_default();
            lines.push(format!("[{ts}] {label} ({reason}{finish}). Model output below:"));
            // The raw completion is shown even when empty, so a retry never hides what came back.
            let raw = match fields.get("assistant_raw") {
                Some(Value::String(raw)) if !raw.is_empty() => Value::String(raw.clone()),
                _ => Value::String("(empty: the model sent no content)".to_string()),
            };
            lines.push(format_chat_transcript(
                fields.get("messages").unwrap_or(&Value::Null),
                fields.get("request_args"),
                fields.get("assistant_reasoning"),
                Some(&raw),
                None,
            ));
        }
        _ => {}
    }

    if lines.is_empty() {
        return None;
    }
    Some(lines.join("\n"))
}

fn push_error_block(lines: &mut Vec<String>, ts: &str, label: &str, error: &str) {
    let parts: Vec<&str> = error.lines().collect();
    if parts.is_empty() {
        lines.push(format!("[{ts}] {label}: unknown error"));
        return;
    }
    if parts.len() == 1 {
        lines.push(format!("[{ts}] {label}: {}", parts[0]));
        return;
    }
    lines.push(format!("[{ts}] {label}."));
    for part in parts {
        lines.push(format!("  {part}"));
    }
}

fn format_chat_transcript(
    messages: &Value,
    request_args: Option<&Value>,
    assistant_reasoning: Option<&Value>,
    assistant: Option<&Value>,
    assistant_tool_calls: Option<&Value>,
) -> String {
    let mut lines = Vec::new();
    lines.push("----------------------------MESSAGES--------------------------".to_string());
    let mut sections = Vec::new();

    if let Some(args) = request_args {
        sections.push(crate::save::format_ie_value(args, 0));
    }

    if let Some(arr) = messages.as_array() {
        for msg in arr {
            if let Some(obj) = msg.as_object() {
                // Never invent a role here: a message that reached the log without one is worth
                // seeing as it is, not dressed up as a user turn.
                let role = obj
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("(no role)")
                    .to_uppercase();
                let mut header = role.clone();
                // A tool-result message names the call it answers; show that linkage.
                if let Some(id) = obj.get("tool_call_id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        header.push_str(&format!(" [answering {id}]"));
                    }
                }
                // A replayed turn's own thinking, shown before the text it led to — the same order
                // the response's reasoning and content are rendered in below.
                if let Some(reasoning) = obj.get("reasoning_content").and_then(Value::as_str) {
                    if !reasoning.is_empty() {
                        sections.push(format!("{role}_REASONING\n{reasoning}"));
                    }
                }
                let content = chat_message_content_text(obj.get("content"));
                let mut section = format!("{header}\n{content}");
                // An assistant message that requested tool calls carries them out-of-band from
                // `content` (which is usually empty on such a turn) — render them inline.
                if let Some(rendered) = render_tool_calls(obj.get("tool_calls")) {
                    if !content.is_empty() {
                        section.push('\n');
                    }
                    section.push_str(&rendered);
                }
                sections.push(section);
            }
        }
    }

    if let Some(Value::String(reasoning)) = assistant_reasoning {
        if !reasoning.is_empty() {
            sections.push(format!("ASSISTANT_REASONING\n{reasoning}"));
        }
    }

    if let Some(Value::String(raw)) = assistant {
        if !raw.is_empty() {
            sections.push(format!("ASSISTANT\n{raw}"));
        }
    }

    // The tool calls the model emitted on this turn. On a pure tool-call turn the assistant
    // content above is empty, so this is the only record of what the model actually did.
    if let Some(rendered) = render_tool_calls(assistant_tool_calls) {
        sections.push(format!("ASSISTANT_TOOL_CALLS\n{rendered}"));
    }

    for (idx, section) in sections.iter().enumerate() {
        lines.push(section.clone());
        if idx + 1 < sections.len() {
            lines.push(String::new());
        }
    }

    lines.push("--------------------------------------------------------------".to_string());
    lines.join("\n")
}

/// A chat message's `content` for the log. Usually a plain string, but a user message carrying
/// images is an OpenAI content-block array `[{type:text,text}, {type:image_url,image_url:{url}}]`;
/// `as_str()` on that yields nothing, which is why such messages used to log blank. Render text
/// blocks as their text and image blocks as `[image: …]` placeholders so nothing is dropped.
fn chat_message_content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                let Some(obj) = block.as_object() else { continue };
                match obj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            parts.push(t.to_string());
                        }
                    }
                    Some("image_url") => {
                        let url = obj
                            .get("image_url")
                            .and_then(|u| u.get("url"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        parts.push(format!("[image: {}]", short_image_url(url)));
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// Shorten an image URL for the log: a `data:` URL's base64 payload is huge, so keep only its
/// `data:<mime>` prefix; ordinary URLs are shown as-is.
fn short_image_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("data:") {
        let mime = rest.split([';', ',']).next().unwrap_or("");
        format!("data:{mime} …")
    } else {
        url.to_string()
    }
}

/// Renders a list of tool calls as an interpolation-language list of `( id, name, arguments )`
/// objects, with each call's `arguments` parsed back into an object (falling back to the raw string
/// the model produced if it is not valid JSON). Returns `None` when there are no calls, so callers
/// can skip the section entirely. Accepts both shapes that occur in the log: the model's emitted
/// calls (`{id, name, arguments}`) and the OpenAI wire form replayed in conversation messages
/// (`{id, function: {name, arguments}}`).
fn render_tool_calls(calls: Option<&Value>) -> Option<String> {
    let arr = calls?.as_array()?;
    let normalized: Vec<Value> = arr
        .iter()
        .filter_map(|call| {
            let (name, id, arguments) = tool_call_fields(call);
            if name.is_empty() && arguments.is_empty() {
                return None;
            }
            let arguments = serde_json::from_str::<Value>(&arguments)
                .unwrap_or(Value::String(arguments));
            let mut obj = Map::new();
            obj.insert("id".to_string(), Value::String(id));
            obj.insert("name".to_string(), Value::String(name));
            obj.insert("arguments".to_string(), arguments);
            Some(Value::Object(obj))
        })
        .collect();
    (!normalized.is_empty()).then(|| crate::save::format_ie_value(&Value::Array(normalized), 0))
}

/// Pulls `(name, id, arguments-as-string)` out of one tool call, tolerating both the emitted shape
/// and the nested-`function` wire shape. `arguments` is returned as the raw JSON string the model
/// produced (or a re-serialized object), to be pretty-printed by the caller.
fn tool_call_fields(call: &Value) -> (String, String, String) {
    let obj = call.as_object();
    let function = obj.and_then(|o| o.get("function")).and_then(Value::as_object);
    let str_field = |key: &str| -> String {
        function
            .and_then(|f| f.get(key))
            .or_else(|| obj.and_then(|o| o.get(key)))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let name = str_field("name");
    let id = obj
        .and_then(|o| o.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let arguments = match function
        .and_then(|f| f.get("arguments"))
        .or_else(|| obj.and_then(|o| o.get("arguments")))
    {
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
        None => String::new(),
    };
    (name, id, arguments)
}

/// A compact JSON record of the model's emitted tool calls for the log: `{id, name, arguments}`
/// per call, with `arguments` kept as the raw string the model produced.
fn tool_calls_for_log(calls: &[crate::chat::ToolCall]) -> Value {
    Value::Array(
        calls
            .iter()
            .map(|c| {
                json!({
                    "id": c.id,
                    "name": c.name,
                    "arguments": c.arguments,
                })
            })
            .collect(),
    )
}

fn map_string(fields: &Map<String, Value>, key: &str) -> Option<String> {
    fields.get(key).map(|v| match v {
        Value::String(s) => s.clone(),
        _ => value_to_string(v),
    })
}

fn map_i64(fields: &Map<String, Value>, key: &str) -> Option<i64> {
    fields.get(key).and_then(Value::as_i64)
}

fn map_bool(fields: &Map<String, Value>, key: &str) -> Option<bool> {
    fields.get(key).and_then(Value::as_bool)
}

fn map_value<'a>(fields: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    fields.get(key)
}

fn parse_boolish(value: Option<Value>, default: bool) -> bool {
    match value {
        Some(Value::Bool(b)) => b,
        Some(Value::String(s)) if s == "true" => true,
        Some(Value::String(s)) if s == "false" => false,
        _ => default,
    }
}

fn note_thinking_text(state: &mut ThinkingDisplayState, text: &str) {
    if text.is_empty() {
        return;
    }
    state.displayed_reasoning = true;
    state.tail.push_str(text);
    let char_count = state.tail.chars().count();
    if char_count > 8 {
        state.tail = state
            .tail
            .chars()
            .skip(char_count.saturating_sub(8))
            .collect();
    }
}

fn thinking_output_separator(state: &mut ThinkingDisplayState) -> &'static str {
    if !state.displayed_reasoning || state.inserted_output_gap {
        return "";
    }
    state.inserted_output_gap = true;
    let normalized = state.tail.replace("\r\n", "\n");
    let trailing_breaks = normalized
        .chars()
        .rev()
        .take_while(|ch| matches!(ch, '\n' | '\r'))
        .count();
    match trailing_breaks {
        0 => "\n\n",
        1 => "\n",
        _ => "",
    }
}

fn thinking_output_prefix(state: &mut ThinkingDisplayState, colorize: bool) -> String {
    let mut prefix = String::new();
    if colorize && state.color_active {
        prefix.push_str(ANSI_RESET);
        state.color_active = false;
    }
    prefix.push_str(thinking_output_separator(state));
    prefix
}

fn style_thinking_text(state: &mut ThinkingDisplayState, text: &str, colorize: bool) -> String {
    if colorize && !state.color_active {
        state.color_active = true;
        format!("{ANSI_GRAY}{text}")
    } else {
        text.to_string()
    }
}

fn finish_thinking_text(state: &mut ThinkingDisplayState, colorize: bool) -> &'static str {
    if colorize && state.color_active {
        state.color_active = false;
        ANSI_RESET
    } else {
        ""
    }
}

/// How a value's type reads in a runtime diagnostic, in the language's own terms (no numbers or
/// booleans: those are strings like any other scalar).
fn type_name_of(value: &Value) -> &'static str {
    match value {
        Value::Array(_) => "list",
        Value::Object(_) if crate::blob::is_ref(value) => "blob",
        Value::Object(_) if crate::interp::is_rich_text(value) => "string with an embedded blob",
        Value::Object(_) => "object",
        _ => "string",
    }
}

fn preview_value(value: &Value, max_len: usize) -> String {
    preview_text(&value_to_string(value), max_len)
}

fn preview_text(text: &str, max_len: usize) -> String {
    let len = text.chars().count();
    let snippet = if len <= max_len {
        text.to_string()
    } else {
        let head = (max_len.saturating_sub(5)) / 2;
        let tail = max_len.saturating_sub(5) - head;
        let prefix: String = text.chars().take(head).collect();
        let suffix: String = text
            .chars()
            .rev()
            .take(tail)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("{prefix}[...]{suffix}")
    };
    // A preview is a one-line summary, so make embedded control characters visible as escapes rather
    // than letting a newline or tab break the log entry across lines.
    snippet
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

/// A value abbreviated for the log, wrapped in quotes when it is a string so the reader can see its
/// bounds (leading/trailing whitespace, emptiness). Non-strings render in `.ie` syntax, unquoted.
fn quoted_preview(value: &Value, max_len: usize) -> String {
    match value {
        Value::String(s) => format!("\"{}\"", preview_text(s, max_len)),
        _ => preview_value(value, max_len),
    }
}

/// The display name for a task input field in the log header. Most fields read fine by their key;
/// the replace subject is the exception — `item` is the value flowing *in*, so it reads as
/// `Input`.
fn input_label(cmd: &str, field: &str) -> &'static str {
    match (cmd, field) {
        ("replace", "item") => "Input",
        _ => "",
    }
}

/// The runtime-determined inputs of a task, formatted for the header as `Name=<src>="<value>"`. Only
/// fields that interpolation actually changed are listed: a field whose source is a plain literal is
/// already visible in the program, so repeating it in the log is noise. `src` is the source template
/// (`{input}`), `value` the abbreviated result. `chat` is skipped — its messages/params are huge and
/// it has its own dedicated transcript logging.
/// A task field as the log shows its source: an expression the parser lowered into the field
/// (`f(…)`, `#(…)`, `@(…)`, a `{ … }` block) is named, not dumped as the task it became.
/// `": name"` after a log event's label, or nothing when the result has no name of its own.
fn named(output_name: &str) -> String {
    if output_name.is_empty() { String::new() } else { format!(": {output_name}") }
}

fn log_source(value: &Value) -> Value {
    match value {
        Value::Object(obj) if obj.get("__expr").and_then(Value::as_bool) == Some(true) => {
            let cmd = obj.get("cmd").and_then(Value::as_str).unwrap_or("");
            Value::String(match cmd {
                "replace" if obj.get("repeat").and_then(Value::as_bool) == Some(true) => "@@(…)".to_string(),
                "replace" => "@(…)".to_string(),
                "math" => "#(…)".to_string(),
                "proc" => "{ … }".to_string(),
                "call_function" => {
                    format!("{}(…)", obj.get("function_name").and_then(Value::as_str).unwrap_or(""))
                }
                other => format!("{other}(…)"),
            })
        }
        Value::Object(obj) => Value::Object(obj.iter().map(|(k, v)| (k.clone(), log_source(v))).collect()),
        Value::Array(items) => Value::Array(items.iter().map(log_source).collect()),
        other => other.clone(),
    }
}

fn runtime_inputs(
    cmd: &str,
    raw: &Task,
    interp: &Task,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Vec<String> {
    if cmd == "chat" {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (key, raw_val) in raw {
        if matches!(
            key.as_str(),
            "cmd" | "line" | "output_name" | "traceback_label" | "cases" | "maps" | "tasks"
                | "preludes" | "racer"
        ) {
            continue;
        }
        // What the field resolves to at runtime: prefer the task-level interpolation (it also
        // resolves `{f(...)}` function calls); but match/replace deliberately leave their
        // subject (`text`/`item`) raw for the handler to interpolate, so fall back to interpolating
        // it here — otherwise the header could never show the subject. A strict failure (undefined
        // key) means the task itself is about to fail; show the raw source rather than pre-empt it.
        let displayed = match interp.get(key) {
            Some(v) if v != raw_val => v.clone(),
            _ => recursive_interpolate(inserts, raw_val.clone(), ctx, true)
                .unwrap_or_else(|_| raw_val.clone()),
        };
        // Unchanged by interpolation ⇒ a plain literal, already in the source; skip it.
        if displayed == *raw_val {
            continue;
        }
        let name = match input_label(cmd, key) {
            "" => key.as_str(),
            label => label,
        };
        let raw_text = value_to_string(&log_source(raw_val));
        let value = quoted_preview(&displayed, PREVIEW_SHORT);
        // Showing the source template next to its value only helps when the template is something
        // the author wrote. A field that reads a generated insert (`source={inline_destructure_1}`) would
        // print a name that appears nowhere in the program, so only the value goes out.
        if is_generated_insert_ref(&raw_text) {
            out.push(format!("{name}={value}"));
            continue;
        }
        let src = preview_text(&redact_generated_refs(&raw_text), PREVIEW_SHORT);
        out.push(format!("{name}={src}={value}"));
    }
    out
}

fn merge_chat_extra_body(
    program_extra: Option<&Value>,
    task_extra: Option<&Value>,
) -> Result<Option<Map<String, Value>>> {
    let mut merged = Map::new();
    let mut has_any = false;

    if let Some(value) = program_extra {
        let object = value
            .as_object()
            .ok_or_else(|| anyhow!("completion_args.extra_body must be an object"))?;
        merged.extend(object.clone());
        has_any = true;
    }

    if let Some(value) = task_extra {
        let object = value
            .as_object()
            .ok_or_else(|| anyhow!("chat.extra_body must be an object"))?;
        merge_json_objects(&mut merged, object);
        has_any = true;
    }

    if has_any { Ok(Some(merged)) } else { Ok(None) }
}

fn merge_json_objects(base: &mut Map<String, Value>, overlay: &Map<String, Value>) {
    for (k, v) in overlay {
        if let (Some(Value::Object(base_obj)), Value::Object(overlay_obj)) = (base.get_mut(k), v) {
            merge_json_objects(base_obj, overlay_obj);
        } else {
            base.insert(k.clone(), v.clone());
        }
    }
}

fn build_chat_completion(
    task: &Task,
    completion_args: &Map<String, Value>,
) -> Result<Map<String, Value>> {
    // Keys that are not request parameters: they define the conversation (handled by
    // build_chat_messages) or are engine bookkeeping. They are stripped from *both* the global
    // defaults and the task, so a `system`/`prompt` set in generation_args never leaks in as a
    // bogus top-level field.
    let not_a_param = |k: &str| {
        matches!(
            k,
            "cmd" | "output_name" | "pattern" | "line" | "traceback_label" | "extra_body"
        ) || crate::chat::CHAT_MESSAGE_KEYS.contains(&k)
    };
    let mut completion = completion_args.clone();
    completion.retain(|k, _| !not_a_param(k));
    for (k, v) in task {
        if not_a_param(k) {
            continue;
        }
        completion.insert(k.clone(), v.clone());
    }

    match merge_chat_extra_body(completion_args.get("extra_body"), task.get("extra_body"))? {
        Some(extra) => {
            completion.insert("extra_body".to_string(), Value::Object(extra));
        }
        None => {
            completion.remove("extra_body");
        }
    }

    // The parameters leave the program here, so escaped braces become plain ones.
    match recursive_unescape(Value::Object(completion)) {
        Value::Object(completion) => Ok(completion),
        _ => unreachable!("an object unescapes to an object"),
    }
}

/// Evaluates the `generation_args` defaults against the current state: embedded expressions run,
/// interpolations resolve. The message fields are left alone — `build_chat_messages` interpolates
/// `messages`/`prompt`/`system` itself (and desugars image blobs while doing it), so touching them
/// here would interpolate them twice.
async fn evaluate_generation_args(
    state: Arc<Mutex<State>>,
    completion_args: &Map<String, Value>,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: &str,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Result<Map<String, Value>> {
    let mut out = Map::new();
    for (key, value) in completion_args {
        if matches!(key.as_str(), "messages" | "prompt" | "system") {
            out.insert(key.clone(), value.clone());
            continue;
        }
        let expanded = expand_function_interpolations(
            state.clone(),
            value.clone(),
            exec.clone(),
            token.child_token(),
            format!("{runtime_label}/generation_args"),
        )
        .await?;
        out.insert(key.clone(), recursive_interpolate(inserts, expanded, ctx, true)?);
    }
    Ok(out)
}

fn build_chat_messages(
    task: &Task,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    completion_args: &Map<String, Value>,
) -> Result<Vec<Map<String, Value>>> {
    // Resolve messages/prompt/system against the global generation_args defaults, so a conversation
    // (or just a system prompt) can be set globally and overridden per call.
    let args = crate::chat::effective_chat_args(task, completion_args);
    if let Some(messages) = args.get("messages").cloned() {
        return interpolate_messages(messages, inserts, ctx);
    }

    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("chat requires either messages or prompt"))?;

    let mut out = Vec::new();
    if let Some(system) = args.get("system").and_then(Value::as_str) {
        let mut message = Map::new();
        message.insert("role".to_string(), Value::String("system".to_string()));
        message.insert(
            "content".to_string(),
            interpolate_chat_content(system, inserts, ctx)?,
        );
        out.push(message);
    }

    let mut message = Map::new();
    message.insert("role".to_string(), Value::String("user".to_string()));
    message.insert(
        "content".to_string(),
        interpolate_chat_content(prompt, inserts, ctx)?,
    );
    out.push(message);
    Ok(out)
}

/// Interpolates one chat message's content, desugaring embedded image blobs. With no blobs the
/// result is a trimmed string (unchanged wire format); with blobs it is the OpenAI
/// content-block array `[{type:text,...}, {type:image_url,...}]`.
fn interpolate_chat_content(
    content: &str,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Result<Value> {
    let parts = interpolate_parts(inserts, content, ctx)?;
    chat_content_from_parts(parts)
}

fn chat_content_from_parts(parts: Vec<Value>) -> Result<Value> {
    // Text leaving for the LLM is unescaped to its literal braces (the model should see `{x}`,
    // not the internal escaped form), mirroring how `print` renders to the user.
    // The common no-image case stays a plain string so the wire format is unchanged.
    // The OpenAI API has no rich text, so style ANSI is stripped from everything bound for it.
    if parts.len() == 1 {
        if let Value::String(s) = &parts[0] {
            let text = crate::color::strip_ansi(&unescape_braces(s));
            return Ok(Value::String(text.trim().to_string()));
        }
    }
    let mut blocks = Vec::new();
    for part in parts {
        if let Some(r) = crate::blob::Ref::from_value(&part) {
            if r.class() != crate::blob::MimeClass::Image {
                return Err(anyhow!(
                    "chat: only images can be placed in a message; '{}' is not an image",
                    r.uri
                ));
            }
            let url = image_ref_to_url(&r)?;
            blocks.push(json!({"type": "image_url", "image_url": {"url": url}}));
        } else if let Value::String(s) = part {
            if !s.trim().is_empty() {
                let text = crate::color::strip_ansi(&unescape_braces(&s));
                blocks.push(json!({"type": "text", "text": text}));
            }
        }
    }
    Ok(Value::Array(blocks))
}

/// Resolves an image blob to a URL for the chat API: a remote blob passes its URL straight
/// through (the provider fetches it); a local blob is read and inlined as a base64 `data:` URI
/// in its original format (providers accept jpeg/webp/gif/png — no transcoding needed here).
fn image_ref_to_url(r: &crate::blob::Ref) -> Result<String> {
    let mime = r.effective_mime().unwrap_or_else(|| "image/png".to_string());
    // Eager blob: the bytes are already inline as base64.
    if let Some(data) = &r.data {
        return Ok(format!("data:{mime};base64,{data}"));
    }
    if r.is_remote() {
        return Ok(r.uri.clone());
    }
    let bytes =
        fs::read(&r.uri).map_err(|e| anyhow!("chat: cannot read image '{}': {e}", r.uri))?;
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:{mime};base64,{b64}"))
}

/// The reply the model just produced, as a captured pair records it: the text on its own, or an
/// object when the turn also carried reasoning or tool calls.
fn assistant_output(
    raw: &str,
    reasoning: &str,
    tool_calls: &[crate::chat::ToolCall],
) -> Value {
    if reasoning.is_empty() && tool_calls.is_empty() {
        return Value::String(raw.to_string());
    }
    let mut out = Map::new();
    out.insert("content".to_string(), Value::String(raw.to_string()));
    if !reasoning.is_empty() {
        out.insert(
            "reasoning_content".to_string(),
            Value::String(reasoning.to_string()),
        );
    }
    if !tool_calls.is_empty() {
        out.insert(
            "tool_calls".to_string(),
            program_tool_calls_to_wire(&tool_calls_to_value(tool_calls)),
        );
    }
    Value::Object(out)
}

/// Shows the last generation in the editor and, if the text comes back changed, appends the
/// preference pair to the `--edit-pairs-file` log. Text the user leaves untouched records nothing.
async fn capture_edit_pair(
    path: &Path,
    ui: &UiCommandHandle,
    exchange: &LastExchange,
) -> Result<()> {
    let before = crate::edit_pairs::render_pair(&exchange.messages, &exchange.rejected);
    let mut text = before.clone();
    loop {
        // Reopening keeps the text the user just wrote, so a malformed edit is repaired, not redone.
        text = ui.user_edit(text).await?;
        if text == before {
            return Ok(());
        }
        let err = match crate::edit_pairs::parse_pair(&text) {
            Ok(pair) => {
                return crate::edit_pairs::append(path, &exchange.generation_args, &pair);
            }
            Err(err) => err,
        };
        let choice = ui
            .select_index(
                vec!["Edit Again".to_string(), "Skip".to_string()],
                Some(format!(
                    "The edited exchange could not be read back, so nothing was recorded.\n{err}"
                )),
                false,
            )
            .await?;
        if choice == 1 {
            return Ok(());
        }
    }
}

fn build_chat_request_args_for_log(chat_args: &ChatArgs) -> Value {
    let mut request = build_chat_request_body(chat_args);
    request.remove("messages");
    Value::Object(request)
}

fn task_log_label(task: &Task, runtime_label: &str) -> String {
    let cmd = task_command_label(task);
    if let Some(line) = task.get("line").and_then(Value::as_i64) {
        return format!("{cmd}:{line}");
    }
    if runtime_label.is_empty() {
        cmd.to_string()
    } else {
        runtime_label.to_string()
    }
}

/// The `output` string held in a state data map (empty when absent).
fn output_of(data: &Map<String, Value>) -> String {
    data.get("output")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

impl State {
    fn from_data(data: Map<String, Value>) -> Self {
        let display_output = output_of(&data);
        Self {
            data,
            scope_parent: None,
            scope_read_keys: HashSet::new(),
            scope_write_keys: HashSet::new(),
            result_forward: None,
            display_output,
        }
    }

    fn scoped(
        data: Map<String, Value>,
        parent: Arc<Mutex<State>>,
        read_keys: HashSet<String>,
        write_keys: HashSet<String>,
    ) -> Self {
        let display_output = output_of(&data);
        Self {
            data,
            scope_parent: Some(parent),
            scope_read_keys: read_keys,
            scope_write_keys: write_keys,
            result_forward: None,
            display_output,
        }
    }

    fn from_default(default_state: &Map<String, Value>) -> Self {
        let mut data = default_state.clone();
        if !data.contains_key("output") {
            data.insert("output".to_string(), Value::String(String::new()));
        }
        let display_output = output_of(&data);
        Self {
            data,
            scope_parent: None,
            scope_read_keys: HashSet::new(),
            scope_write_keys: HashSet::new(),
            result_forward: None,
            display_output,
        }
    }

    fn inserts(&self) -> &Map<String, Value> {
        self.data
            .get("inserts")
            .and_then(Value::as_object)
            .expect("state.inserts must be an object")
    }

    fn inserts_mut(&mut self) -> &mut Map<String, Value> {
        self.data
            .get_mut("inserts")
            .and_then(Value::as_object_mut)
            .expect("state.inserts must be an object")
    }

    fn get_output(&self) -> String {
        self.data
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn set_output(&mut self, text: String) {
        self.data.insert("output".to_string(), Value::String(text));
    }

    /// Replaces the whole state, re-deriving the display mirror. Assigning `data` directly would
    /// leave `display_output` holding the previous program's transcript.
    fn replace_data(&mut self, mut data: Map<String, Value>) {
        if !data.contains_key("output") {
            data.insert("output".to_string(), Value::String(String::new()));
        }
        self.display_output = output_of(&data);
        self.data = data;
    }

    /// The live-terminal transcript mirror (images as escapes, not placeholders).
    fn get_display_output(&self) -> String {
        self.display_output.clone()
    }
}

pub async fn run_program(
    program: &mut Program,
    ctx: &ProgramLoadContext,
    args: &[String],
    options: RuntimeOptions,
) -> Result<()> {
    // TTS plays through a local browser page (`audio_web`), stood up by the first `speak` or voiced
    // `chat` that runs (`ensure_audio_ui`): a program whose voice is switched off loads nothing.
    #[cfg(feature = "audio")]
    audio_web::init_config(audio_web::AudioWebConfig {
        enabled: false,
        port: options.audio_port,
    });
    // `{ARGn}` is only valid when at least n positional arguments were supplied. This depends on
    // the actual invocation, so it is checked here at start-up rather than in static analysis.
    crate::analyzer::check_program_arguments(program, args.len())?;
    // Agent mode resumes from a saved session when one is present (a "continue" invocation),
    // otherwise it starts fresh. The transcript is cumulative across invocations.
    let mut transcript_seed = String::new();
    let restored_state: Option<Map<String, Value>> = if options.agent_mode {
        options
            .session_path
            .as_deref()
            .and_then(read_session)
            .and_then(|sess| {
                transcript_seed = sess
                    .get("transcript")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                sess.get("state").and_then(Value::as_object).cloned()
            })
    } else {
        None
    };
    let seed_len = transcript_seed.len();

    let state = Arc::new(Mutex::new(match restored_state {
        Some(data) => State::from_data(data),
        None => State::from_default(&program.default_state),
    }));
    let logger = Arc::new(Logger::new(&options.log_path)?);
    let edit_pairs_path = options.edit_pairs_path.clone().map(Arc::new);
    let runtime_status = Arc::new(Mutex::new(RuntimeStatus::default()));
    let active_tasks: ActiveTasks = Arc::new(StdMutex::new(BTreeMap::new()));

    let program_start = json!({
        "program": ctx.program_path.to_string_lossy(),
        "order_len": program.order.len(),
        "agent_mode": options.agent_mode,
    });
    #[cfg(feature = "audio")]
    let program_start = {
        let mut fields = program_start;
        fields["audio_port"] = json!(options.audio_port);
        fields
    };
    logger.log("program_start", program_start);
    {
        let mut st = state.lock().await;
        let inserts = st.inserts_mut();
        for (i, arg) in args.iter().enumerate() {
            let key = format!("ARG{}", i + 1);
            let escaped = arg
                .replace(INSERT_START, &format!("{ESCAPE}{INSERT_START}"))
                .replace(INSERT_STOP, &format!("{ESCAPE}{INSERT_STOP}"));
            inserts.insert(key, Value::String(escaped));
        }
    }

    let mut completion_args = program.completion_args.clone();
    update_runtime_defaults(runtime_status.clone(), &completion_args).await;
    let ctx = Arc::new(ctx.clone());

    // Agent mode is headless: no terminal UI thread.
    let (ui_cmd, mut ui_events, ui_join) = if options.agent_mode {
        (None, None, None)
    } else {
        let (cmd, events, join) = start_ui(options.history_path.clone());
        (Some(cmd), Some(events), Some(join))
    };

    let io = if options.agent_mode {
        Io::Agent(Arc::new(Mutex::new(AgentIo::new(
            transcript_seed,
            options.agent_input.clone(),
        ))))
    } else {
        Io::Ui(ui_cmd.clone().unwrap())
    };

    // Surfaced out of the run block so the end-of-run audio drain can be skipped on a user quit.
    let mut terminated_by_user = false;
    let run_result = async {
        if !program.order.is_empty() {
            io.set_output(state.lock().await.get_output()).await;
        }

        let mut menu_open = false;
        let mut kill = false;
        // What was running when the user quit (snapshotted at the cancel, before the branches unwind).
        let mut terminated_tasks = String::new();

        let mut finished = false;
        while !finished {
            if kill {
                terminated_by_user = true;
                break;
            }

            if menu_open {
                if let (Io::Ui(ui), Some(_events)) = (&io, &mut ui_events) {
                    // Menu interactions must start from committed program output only.
                    // Streamed chat chunks displayed before task completion are transient, so we
                    // re-sync here to clear any half-generated text after an interrupt. Use the
                    // display mirror so committed images stay as images, not placeholders.
                    let committed_output = state.lock().await.get_display_output();
                    ui.set_output(committed_output);
                    let action = main_menu(
                        program,
                        &state,
                        &mut completion_args,
                        runtime_status.clone(),
                        ui,
                        &ctx,
                        logger.clone(),
                        options.edit_pairs_path.as_deref(),
                    )
                    .await?;
                    match action {
                        MenuAction::Close => {
                            menu_open = false;
                            // Menu overlays are transient UI. Re-sync to committed output so
                            // closing the menu always restores canonical bottom anchoring. Use the
                            // display mirror so images survive the repaint as images.
                            let committed_output = state.lock().await.get_display_output();
                            ui.set_output(committed_output);
                        }
                        MenuAction::Quit => {
                            terminated_by_user = true;
                            break;
                        }
                    }
                    continue;
                } else {
                    menu_open = false;
                }
            }

            let task_index = {
                let st = state.lock().await;
                cursor_index(&program.order, st.data.get("order_index")) - 1
            };
            let Some(task) = program.order.get(task_index as usize).cloned() else {
                break;
            };

            let token = CancellationToken::new();
            let exec = ExecCtx {
                completion_args: Arc::new(completion_args.clone()),
                named_procs: Arc::new(program.named_procs.clone()),
                functions: Arc::new(program.functions.clone()),
                ctx: ctx.clone(),
                io: io.clone(),
                logger: logger.clone(),
                runtime_status: runtime_status.clone(),
                active: active_tasks.clone(),
                edit_pairs_path: edit_pairs_path.clone(),
            };
            // The root scope's path is empty, so a top-level statement's path is just its segment.
            let exec_fut = execute_task(
                state.clone(),
                task,
                exec,
                token.child_token(),
                child_segment(&program.order, task_index as usize),
            );
            let mut exec_fut = Box::pin(exec_fut);

            if let (Io::Ui(ui), Some(events)) = (&io, &mut ui_events) {
                let mut pending_ui_event: Option<UiEvent> = None;
                loop {
                    tokio::select! {
                        // Poll events first (`biased`): on quit we must read the active-task registry
                        // before the task future is polled, since polling it lets an interactive leaf
                        // (user_input/…) observe its own cancellation and deregister, which would drop
                        // it from the "while executing" list. Events are sparse keypresses, so giving
                        // them priority can't starve task progress.
                        biased;
                        ev = events.recv() => {
                            match ev {
                                Some(UiEvent::ToggleMenu) => {
                                    token.cancel();
                                    ui.cancel_input();
                                    pending_ui_event = Some(UiEvent::ToggleMenu);
                                }
                                Some(UiEvent::Quit) => {
                                    terminated_tasks = snapshot_active_tasks(&active_tasks);
                                    token.cancel();
                                    ui.cancel_input();
                                    pending_ui_event = Some(UiEvent::Quit);
                                }
                                None => {}
                            }
                        }
                        res = &mut exec_fut => {
                            match res {
                                Ok(TaskOutcome::None) => {
                                    finished = advance_root(&state, &program.order, task_index + 2).await;
                                    break;
                                }
                                Ok(TaskOutcome::Goto(target)) => {
                                    let idx = find_label_index(&program.order, &target)?;
                                    advance_root(&state, &program.order, (idx + 2) as i64).await;
                                    break;
                                }
                                Err(e) => {
                                    if is_cancelled(&e) || token.is_cancelled() {
                                        // A menu/quit press may already be queued (the user pressed
                                        // it the same moment the task ended); honor it if so.
                                        while let Ok(ev) = events.try_recv() {
                                            match ev {
                                                UiEvent::ToggleMenu => menu_open = true,
                                                UiEvent::Quit => {
                                                    terminated_tasks = snapshot_active_tasks(&active_tasks);
                                                    kill = true;
                                                    terminated_by_user = true;
                                                }
                                            }
                                        }
                                        // Otherwise this was an internal cancellation that leaked
                                        // here (not a user request), so do NOT open the menu — just
                                        // break and let the order item resume. Opening the menu here
                                        // was the cause of the "menu appears without Esc" bug.
                                        break;
                                    }
                                    return Err(e);
                                }
                            }
                        }
                    }

                    // Once the user requests menu/quit we must let the cancelled task unwind.
                    // Dropping `exec_fut` immediately skips task-level cleanup, including
                    // `chat_interrupted` logging for partial streamed generations.
                    if let Some(ui_event) = pending_ui_event.take() {
                        match exec_fut.await {
                            Ok(TaskOutcome::None) => {
                                finished = advance_root(&state, &program.order, task_index + 2).await;
                            }
                            Ok(TaskOutcome::Goto(target)) => {
                                let idx = find_label_index(&program.order, &target)?;
                                advance_root(&state, &program.order, (idx + 2) as i64).await;
                            }
                            Err(e) => {
                                if !(is_cancelled(&e) || token.is_cancelled()) {
                                    return Err(e);
                                }
                            }
                        }

                        match ui_event {
                            UiEvent::ToggleMenu => {
                                menu_open = true;
                            }
                            UiEvent::Quit => {
                                kill = true;
                                terminated_by_user = true;
                            }
                        }
                        break;
                    }
                }
            } else {
                let outcome = exec_fut.await?;
                match outcome {
                    TaskOutcome::None => {
                        finished = advance_root(&state, &program.order, task_index + 2).await;
                    }
                    TaskOutcome::Goto(target) => {
                        let idx = find_label_index(&program.order, &target)?;
                        advance_root(&state, &program.order, (idx + 2) as i64).await;
                    }
                }
            }
        }

        if terminated_by_user {
            logger.log(
                "program_terminated",
                json!({ "reason": "user", "tasks": terminated_tasks }),
            );
        } else {
            logger.log("program_complete", json!({ "reason": "end_of_order" }));
        }

        Ok::<(), anyhow::Error>(())
    }
    .await;

    // Let queued audio finish playing before exit — but only on a natural end. If the user quit,
    // exit promptly rather than making them wait out the remaining audio.
    if audio_ui_started() && !terminated_by_user {
        audio_web::wait_for_idle(
            Duration::from_millis(300),
            Duration::from_secs(10),
            Duration::from_millis(1200),
        )
        .await;
    }

    if let (Io::Ui(ui), Some(join)) = (&io, ui_join) {
        ui.shutdown();
        let _ = join.join();
    }

    // Agent mode: persist the session (state + transcript + pending request) so a later invocation
    // can resume, and print this turn's new transcript to stdout. A `NeedsInput` halt is a normal
    // pause for the agent, not a failure, so it is recorded as `awaiting_input` and returns Ok.
    if let (Io::Agent(agent), Some(session_file)) = (&io, options.session_path.as_ref()) {
        let transcript = agent.lock().await.transcript().to_string();
        let state_data = state.lock().await.data.clone();
        let args_json: Vec<Value> = args.iter().cloned().map(Value::String).collect();
        let mut session = json!({
            "program": ctx.program_path.to_string_lossy(),
            "args": args_json,
            "state": state_data,
            "transcript": transcript,
            "request": Value::Null,
            "error": Value::Null,
            "status": "done",
        });
        match &run_result {
            Err(err) if needs_input(err).is_some() => {
                session["status"] = json!("awaiting_input");
                session["request"] = needs_input(err).unwrap().to_json();
            }
            Err(err) => {
                session["status"] = json!("error");
                session["error"] = Value::String(err.to_string());
            }
            Ok(()) => {}
        }
        if let Err(e) = write_session(session_file, &session) {
            eprintln!("warning: failed to write session: {e}");
        }
        let delta = transcript.get(seed_len..).unwrap_or("").to_string();
        print_agent_turn(&delta, &session);
    }

    // For the agent, halting to ask for input is a clean pause, not an error exit.
    let run_result = match run_result {
        Err(err) if needs_input(&err).is_some() => Ok(()),
        other => other,
    };

    if let Err(err) = &run_result {
        logger.log("program_error", json!({ "error": err.to_string() }));
    }
    logger.log("program_end", json!({ "success": run_result.is_ok() }));
    run_result
}

#[derive(Debug)]
enum TaskOutcome {
    None,
    Goto(String),
}

/// The ambient context every task execution needs: the program's procs/functions/completion
/// defaults plus the live IO, logging, and cancellation handles. It is threaded through the whole
/// execution call tree, so it is bundled here and passed (and cheaply cloned — every field is an
/// `Arc` or a clonable handle) as one value rather than as a dozen separate arguments.
#[derive(Clone)]
pub struct ExecCtx {
    completion_args: Arc<Map<String, Value>>,
    named_procs: Arc<HashMap<String, NamedProc>>,
    functions: Arc<HashMap<String, FunctionDef>>,
    ctx: Arc<ProgramLoadContext>,
    io: Io,
    logger: Arc<Logger>,
    runtime_status: Arc<Mutex<RuntimeStatus>>,
    active: ActiveTasks,
    edit_pairs_path: Option<Arc<PathBuf>>,
}

impl ExecCtx {
    /// An execution context with no procs, functions or completion args, an append-only agent
    /// transcript for IO, and logging off. Enough to drive the data-path entry points that take an
    /// `&ExecCtx` only to run replacement preludes and log — which is what benchmarks need, and the
    /// reason those entry points are callable from outside the crate at all.
    pub fn headless(ctx: Arc<ProgramLoadContext>) -> Result<Self> {
        Ok(Self {
            completion_args: Arc::new(Map::new()),
            named_procs: Arc::new(HashMap::new()),
            functions: Arc::new(HashMap::new()),
            ctx,
            io: Io::Agent(Arc::new(Mutex::new(AgentIo::new(String::new(), None)))),
            logger: Arc::new(Logger::new(&None)?),
            runtime_status: Arc::new(Mutex::new(RuntimeStatus::default())),
            active: Arc::new(StdMutex::new(BTreeMap::new())),
            edit_pairs_path: None,
        })
    }
}

/// Registry of the blocking leaf tasks running right now, keyed by `(line, runtime_label)` so it
/// reads top-to-bottom; the value is the `cmd:line` label. All parallel branches share one registry,
/// so a quit can report everything that was in flight at that instant (see [`is_trackable_leaf`]).
type ActiveTasks = Arc<StdMutex<BTreeMap<(i64, String), String>>>;

/// Whether a command is a blocking leaf worth listing as "in flight" on quit. Containers
/// (`proc`/`parallel_*`/proc & function calls) only wait on their children, and pure-CPU
/// builtins finish instantly, so neither is useful here — only the operations that actually park.
fn is_trackable_leaf(cmd: &str) -> bool {
    matches!(
        cmd,
        "user_input"
            | "user_choice"
            | "user_edit"
            | "await_insert"
            | "await_empty"
            | "sleep"
            | "shell"
            | "open"
            | "chat"
            | "speak"
    )
}

/// RAII registration of an in-flight leaf task: it leaves the registry on drop, i.e. when the task
/// finishes or unwinds, so the registry always reflects exactly what is parked right now.
struct ActiveTaskGuard {
    active: ActiveTasks,
    key: (i64, String),
}

impl Drop for ActiveTaskGuard {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.key);
        }
    }
}

/// The comma-joined `cmd:line` labels of every leaf task currently parked, in source order.
fn snapshot_active_tasks(active: &ActiveTasks) -> String {
    active
        .lock()
        .map(|active| active.values().cloned().collect::<Vec<_>>().join(", "))
        .unwrap_or_default()
}

/// The kind a scope path uses for a task. `task_command_label` with spaces removed, so a segment
/// always splits as `kind n` on its last space.
fn path_kind(task: &Task) -> String {
    // A statement whose arguments had to be lowered is wrapped in a block with its preludes. The
    // wrapper stands for that statement, so it takes its kind: otherwise interpolating a call into
    // an argument would rename the statement's segment and move every same-kind sibling after it.
    if let Some(kind) = task.get("path_kind").and_then(Value::as_str) {
        return kind.to_string();
    }
    if task.get("lowered").and_then(Value::as_bool) == Some(true) {
        if let Some(statement) = task
            .get("tasks")
            .and_then(Value::as_array)
            .and_then(|tasks| tasks.last())
            .and_then(Value::as_object)
        {
            return path_kind(statement);
        }
    }
    task_command_label(task).replace(' ', "")
}

/// The segment naming `tasks[index]`: its kind, and how many same-kind siblings precede it. Naming
/// a kind is what lets a cursor survive edits that add or remove statements of other kinds.
fn child_segment(tasks: &[Task], index: usize) -> String {
    let kind = path_kind(&tasks[index]);
    let nth = tasks[..index].iter().filter(|t| path_kind(t) == kind).count() + 1;
    format!("{kind} {nth}")
}

/// The 1-based index a stored cursor names, or 1 when it names no child here — which is what a
/// cursor written by a different version of the program looks like.
fn cursor_index(tasks: &[Task], cursor: Option<&Value>) -> i64 {
    let Some((kind, nth)) = cursor
        .and_then(Value::as_str)
        .and_then(|text| text.rsplit_once(' '))
    else {
        return 1;
    };
    let Ok(nth) = nth.parse::<usize>() else {
        return 1;
    };
    let mut seen = 0;
    for (index, task) in tasks.iter().enumerate() {
        if path_kind(task) == kind {
            seen += 1;
            if seen == nth {
                return index as i64 + 1;
            }
        }
    }
    1
}

/// A scope's state key: the root scope keeps the name `order_index`, every nested scope is keyed by
/// its own path.
fn scope_key(label: &str) -> String {
    if label.is_empty() {
        "order_index".to_string()
    } else {
        label.to_string()
    }
}

/// Appends a segment to a scope path. The root path is empty, so no path starts with a separator.
fn join_label(parent: &str, segment: &str) -> String {
    if parent.is_empty() {
        segment.to_string()
    } else {
        format!("{parent}/{segment}")
    }
}

/// The path of each branch of a parallel construct, named by position: a branch is identified by
/// where it is written, since there is nothing else to tell two of them apart.
fn branch_keys(runtime_label: &str, count: usize) -> Vec<String> {
    (1..=count)
        .map(|k| join_label(runtime_label, &format!("branch {k}")))
        .collect()
}

/// Records every branch of a construct being entered, in one lock with the check that it has not
/// been entered already. The entry doubles as the branch's starting cursor: a branch that keeps one
/// overwrites it as it advances, and drops it when it finishes.
async fn enter_branches(state: &Arc<Mutex<State>>, keys: &[String]) {
    let mut st = state.lock().await;
    if keys.iter().any(|k| st.data.contains_key(k)) {
        return;
    }
    for key in keys {
        st.data.insert(key.clone(), Value::String(String::new()));
    }
}

/// Moves the root cursor to `index`, returning whether the program has run out of statements.
async fn advance_root(state: &Arc<Mutex<State>>, order: &[Task], index: i64) -> bool {
    set_cursor(state, "order_index", order, index).await;
    index < 1 || index > order.len() as i64
}

/// Stores a scope's cursor, which only ever names a child that exists: a scope with nothing left to
/// run drops its cursor instead (its parent is about to move past it).
async fn set_cursor(state: &Arc<Mutex<State>>, key: &str, tasks: &[Task], index: i64) {
    let mut st = state.lock().await;
    match tasks.get((index - 1).max(0) as usize) {
        Some(_) if index >= 1 => {
            let segment = child_segment(tasks, (index - 1) as usize);
            st.data.insert(key.to_string(), Value::String(segment));
        }
        _ => {
            st.data.remove(key);
        }
    }
}

fn is_assign_task(task: &Task) -> bool {
    task.get("assign").and_then(Value::as_bool) == Some(true)
}

/// Whether `key` is an insert the parser minted for itself rather than one the program named.
/// Lowering a nested expression (`a = f(b[0])`, a destructuring assignment, a `{f(x)}`
/// interpolation) needs somewhere to park the intermediate value, and that somewhere is a
/// `__index_1` / `__call_f_2` / `__destructure_3` insert. Those names are an artifact of how the
/// engine takes a statement apart; nobody writing or reading an `.ie` program should meet one, so
/// they are erased when their block finishes and hidden from the log and from `show_inserts`. A
/// save state is the one place they can still surface: a save taken mid-block catches a scratch
/// insert that the resume depends on, so it has to be serialized where it is.
pub(crate) fn is_generated_insert(key: &str) -> bool {
    key.starts_with(crate::common::GENERATED_MARK)
}

/// Whether `key` is a capture group (`1`, `2`, …). Numeric names are reserved for the `{n}` a
/// match/replace binds (the analyzer forbids assigning to them), so every numeric insert is
/// a capture. Each capturing construct clears these on entry, giving its body a fresh capture scope.
fn is_capture_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `text` is exactly an interpolation of a generated insert, i.e. `{inline_destructure_1}`.
fn is_generated_insert_ref(text: &str) -> bool {
    text.strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
        .is_some_and(|key| is_generated_insert(key) && !key.contains(['{', '}']))
}

/// Rewrites interpolations of generated inserts back into something resembling what the author
/// wrote. A statement like `w = 'got {double(text = hi)} here'` has its call hoisted into a temp, so
/// by the time the assignment runs its template reads `got {inline_call_double_2} here` — a name from
/// nowhere. The call's own name survives in the temp, so it goes back into the preview.
fn redact_generated_refs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let opener = format!("{{{}", crate::common::GENERATED_MARK);
    while let Some(start) = rest.find(&opener) {
        let Some(end) = rest[start..].find('}') else {
            break;
        };
        out.push_str(&rest[..start]);
        out.push_str(&generated_ref_preview(&rest[start + 1..start + end]));
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    out
}

fn generated_ref_preview(key: &str) -> String {
    let call_prefix = format!("{}call_", crate::common::GENERATED_MARK);
    match key
        .strip_prefix(&call_prefix)
        .and_then(|rest| rest.rsplit_once('_'))
    {
        Some((name, _)) => format!("{{{name}(…)}}"),
        // Every other temp holds an expression (an index, a slice, a replacement) whose source text
        // the lowering did not keep. Its resolved value follows in the same header line anyway.
        None => "{…}".to_string(),
    }
}

/// The generated inserts written by the direct children of a block — every `output_name` (single)
/// or `outputs` (a proc's several) that names a scratch insert.
fn generated_outputs(tasks: &[Task]) -> Vec<String> {
    let mut out = Vec::new();
    for obj in tasks {
        for field in ["output_name", "returns"] {
            if let Some(name) = obj.get(field).and_then(Value::as_str) {
                if is_generated_insert(name) {
                    out.push(name.to_string());
                }
            }
        }
        for name in obj
            .get("outputs")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if is_generated_insert(name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

fn task_command_label(task: &Task) -> &str {
    if is_assign_task(task) {
        "assign"
    } else {
        match task.get("cmd").and_then(Value::as_str).unwrap_or("task") {
            // Both call forms read as one thing to the author, and a proc with a declared signature
            // is still a proc.
            "call_proc" | "call_function" => "call",
            "declared_proc" => "proc",
            other => other,
        }
    }
}

/// Commands that log indented sub-entries showing how their value evolved (`match` picks a branch,
/// `replace` rewrites in passes, `math` reduces an expression). Their header is kept even when it
/// would otherwise be empty, so those sub-entries stay attached to a source line.
fn logs_sub_entries(cmd: &str) -> bool {
    matches!(cmd, "match" | "replace" | "math")
}

fn task_error(task: &Task, message: impl Into<String>) -> anyhow::Error {
    let message = message.into();
    match task.get("line").and_then(Value::as_i64) {
        Some(line) => anyhow!("line {line}: {message}"),
        None => anyhow!("{message}"),
    }
}

/// Prefixes an error with the source line of the task it came from, so failures from any builtin
/// (not just the few that call `task_error`) point at a line. Errors that already carry a `line `
/// prefix (i.e. raised deeper in a nested call/proc/parallel branch) keep their innermost, more
/// precise location instead of being re-wrapped.
fn attach_line(line: Option<i64>, error: anyhow::Error) -> anyhow::Error {
    let text = error.to_string();
    // `cancelled` and `NeedsInput` are control signals (menu/quit/race abort, agent halt), not
    // located failures; an error already carrying a `line ` prefix came from a deeper call — keep
    // its more precise location.
    let is_control = text == "cancelled" || needs_input(&error).is_some();
    match line {
        Some(line) if !is_control && !text.starts_with("line ") => {
            anyhow!("line {line}: {error}")
        }
        _ => error,
    }
}

fn match_patterns_preview(cases: &[Value]) -> String {
    let patterns: Vec<String> = cases
        .iter()
        .filter_map(|case| case.get("pattern"))
        .map(crate::common::pattern_source)
        .collect();
    if patterns.len() > 8 {
        return format!("{}, ... +{} more", patterns[..8].join(", "), patterns.len() - 8);
    }
    patterns.join(", ")
}

fn no_match_error(task: &Task, value_text: &str, cases: &[Value]) -> anyhow::Error {
    let patterns = match_patterns_preview(cases);
    task_error(
        task,
        format!(
            "match subject resolved to '{value_text}', but no branch pattern matched it. Branch patterns: {patterns}"
        ),
    )
}

/// Runs one task, tagging any failure with that task's own source line.
///
/// Wrapping `execute_task_inner` puts the tag around the prologue too — field interpolation and the
/// assignment path both run before the command dispatch. `attach_line` keeps the innermost tag, so
/// every nesting level can wrap.
#[async_recursion(?Send)]
async fn execute_task(
    state: Arc<Mutex<State>>,
    task: Task,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: String,
) -> Result<TaskOutcome> {
    let line = task.get("line").and_then(Value::as_i64);
    execute_task_inner(state, task, exec, token, runtime_label)
        .await
        .map_err(|error| attach_line(line, error))
}

#[async_recursion(?Send)]
async fn execute_task_inner(
    state: Arc<Mutex<State>>,
    task: Task,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: String,
) -> Result<TaskOutcome> {
    let ExecCtx { completion_args, named_procs, ctx, io, logger, runtime_status, active, .. } = exec.clone();
    if token.is_cancelled() {
        return Err(anyhow!("cancelled"));
    }
    let task = if task.get("cmd").and_then(Value::as_str) == Some(crate::common::INPUT_CMD) {
        resolve_input_task(state.clone(), task, &exec, &token, &runtime_label).await?
    } else {
        task
    };

    let log_label = task_log_label(&task, &runtime_label);
    let log_cmd = task_command_label(&task).to_string();
    let log_line = task.get("line").and_then(Value::as_i64);
    // Keep the pre-interpolation task so the header can show each runtime input as
    // `source="value"` — the source template alongside what it interpolated to.
    let raw_task = task.clone();

    let expanded = expand_function_interpolations(
        state.clone(),
        Value::Object(task),
        exec.clone(),
        token.child_token(),
        runtime_label.clone(),
    )
    .await?;
    let inserts_snapshot = snapshot_inserts(state.clone()).await;
    let interpolated = recursive_interpolate(&inserts_snapshot, expanded, &ctx, true)?;
    let task = interpolated
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow!("Task must be object after interpolation"))?;

    // The header: `label:line: Name=<src>="<value>"` for each field interpolation changed. Static
    // fields are omitted — they are already in the program source, so anyone reading the log has
    // them. Logged after interpolation so the resolved values are available; a failed interpolation
    // surfaces as its own error line instead.
    let inputs = runtime_inputs(&log_cmd, &raw_task, &task, &inserts_snapshot, &ctx);
    // A header with no inputs carries nothing but a line number the reader can already see in the
    // source (`assign:80`, `proc:84`), so it is dropped. The exception is a task that logs
    // indented sub-entries: those need a header to hang off, or they float unattributed.
    if !inputs.is_empty() || logs_sub_entries(&log_cmd) {
        logger.log(
            "task_start",
            json!({ "label": log_label, "inputs": inputs }),
        );
    }
    if is_assign_task(&task) {
        if task.get("cmd").is_some() {
            return Err(anyhow!("Assignment task must not also specify cmd"));
        }
        let item = task.get("item").cloned().unwrap_or(Value::Null);
        let target = OutputTarget::from_task(&task)?;
        target.commit(state, item).await?;
        return Ok(TaskOutcome::None);
    }

    let cmd = task
        .get("cmd")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Task missing cmd"))?
        .to_string();

    // Register this task as in-flight while it runs if it is a blocking leaf, so a quit can report
    // what was parked. The guard outlives the dispatch below (it parks inside it) and deregisters on
    // drop, when the task completes or unwinds.
    let _active_guard = is_trackable_leaf(&cmd).then(|| {
        let line = log_line.unwrap_or_default();
        let key = (line, runtime_label.clone());
        let label = match log_line {
            Some(line) => format!("{cmd}:{line}"),
            None => cmd.clone(),
        };
        if let Ok(mut active) = active.lock() {
            active.insert(key.clone(), label);
        }
        ActiveTaskGuard { active: active.clone(), key }
    });

    // Run the dispatch in an inline block so any error escaping a builtin can be tagged with this
    // task's source line before it propagates (see `attach_line`).
    let result: Result<TaskOutcome> = async move {
    match cmd.as_str() {
        "list_join" => {
            let list = as_array(&task, "list")?;
            // `before`, `between`, and `after` are optional, each defaulting to "".
            let before = as_string_or_empty(&task, "before");
            let between = as_string_or_empty(&task, "between");
            let after = as_string_or_empty(&task, "after");
            let target = OutputTarget::from_task(&task)?;
            // Build via parts so a list of images joins into embeddable rich text rather than
            // flattening each image: before, each element (with `between` between them), then after.
            let mut pieces: Vec<Value> = vec![Value::String(before)];
            for (i, item) in list.iter().enumerate() {
                if i > 0 {
                    pieces.push(Value::String(between.clone()));
                }
                pieces.push(item.clone());
            }
            pieces.push(Value::String(after));
            let joined = crate::interp::join_values(pieces);
            target.commit(state, joined).await?;
        }
        "text_split" => {
            let item = as_string(&task, "item")?;
            let between = as_string(&task, "between")?;
            let target = OutputTarget::from_task(&task)?;
            let trim_entries = parse_boolish(task.get("trim_entries").cloned(), false);
            let discard_empty = parse_boolish(task.get("discard_empty").cloned(), false);
            let split = split_text(&item, &between, trim_entries, discard_empty)?;
            target.commit(state, Value::Array(split)).await?;
        }
        "range" => {
            // Both ends included, counting up; `to` below `from` is the empty list, so
            // `range(from = 1 to = {n})` runs `n` times, including zero.
            let bound = |field: &str| {
                eval_math_index(&task.get(field).cloned().unwrap_or(Value::Null), &inserts_snapshot, &ctx)
                    .map_err(|e| anyhow!("range: '{field}' must be a whole number: {e:#}"))
            };
            let (from, to) = (bound("from")?, bound("to")?);
            let target = OutputTarget::from_task(&task)?;
            let list = (from..=to).map(|n| Value::String(n.to_string())).collect();
            target.commit(state, Value::Array(list)).await?;
        }
        "strip" => {
            let text = as_string(&task, "text")?;
            let target = OutputTarget::from_task(&task)?;
            // `chars` is a string used as a *set* of characters to strip from both ends. When it is
            // absent (not merely empty), strip all whitespace instead; an explicit empty `chars`
            // strips nothing.
            let stripped = match task.get("chars") {
                None => text.trim().to_string(),
                Some(chars) => {
                    let set: Vec<char> = chars
                        .as_str()
                        .ok_or_else(|| anyhow!("strip.chars must be a string"))?
                        .chars()
                        .collect();
                    text.trim_matches(|c| set.contains(&c)).to_string()
                }
            };
            target.commit(state, Value::String(stripped)).await?;
        }
        "list_concat" => {
            let lists = as_array(&task, "lists")?;
            let target = OutputTarget::from_task(&task)?;
            let mut out = Vec::new();
            for list in lists {
                if let Some(arr) = list.as_array() {
                    out.extend(arr.clone());
                } else {
                    return Err(anyhow!("list_concat expects lists of arrays"));
                }
            }
            target.commit(state, Value::Array(out)).await?;
        }
        "list_append" => {
            let list = as_array(&task, "list")?;
            let item = task.get("item").cloned().unwrap_or(Value::Null);
            let target = OutputTarget::from_task(&task)?;
            let mut new_list = list.clone();
            new_list.push(item);
            target.commit(state, Value::Array(new_list)).await?;
        }
        "list_remove" => {
            let list = as_array(&task, "list")?;
            let item = task.get("item").cloned().unwrap_or(Value::Null);
            let target = OutputTarget::from_task(&task)?;
            let mut new_list = list.clone();
            if let Some(pos) = new_list.iter().position(|v| *v == item) {
                new_list.remove(pos);
            }
            target.commit(state, Value::Array(new_list)).await?;
        }
        "list_index" => {
            let list = as_array(&task, "list")?;
            let index_val = task.get("index").cloned().unwrap_or(Value::Null);
            let index = eval_index(&index_val, &inserts_snapshot, &ctx, list.len())?;
            let target = OutputTarget::from_task(&task)?;
            let item = list
                .get(index)
                .ok_or_else(|| anyhow!("Index out of bounds"))?
                .clone();
            target.commit(state, item).await?;
        }
        "list_slice" => {
            let list = as_array(&task, "list")?;
            let from_val = task.get("from_index").cloned().unwrap_or(Value::Null);
            let to_val = task.get("to_index").cloned().unwrap_or(Value::Null);
            let from = eval_math_index(&from_val, &inserts_snapshot, &ctx)?;
            let to = eval_math_index(&to_val, &inserts_snapshot, &ctx)?;
            if to == 0 {
                let target = OutputTarget::from_task(&task)?;
                target.commit(state, Value::Array(Vec::new())).await?;
                return Ok(TaskOutcome::None);
            };
            let Some((start, end)) = crate::interp::slice_indices(from, to, list.len())? else {
                let target = OutputTarget::from_task(&task)?;
                target.commit(state, Value::Array(Vec::new())).await?;
                return Ok(TaskOutcome::None);
            };
            let slice = list[start..=end].to_vec();
            let target = OutputTarget::from_task(&task)?;
            target.commit(state, Value::Array(slice)).await?;
        }
        "user_choice" => {
            // `list` is optional, defaulting to [] (an empty menu, e.g. a bare "press to
            // continue"); when present it must still be an array.
            let list = match task.get("list") {
                Some(_) => as_array(&task, "list")?,
                None => Vec::new(),
            };
            // `description` is optional, defaulting to ""; an empty description shows no heading.
            let description = match raw_text(&task, "description", &inserts_snapshot) {
                Some((raw, inserts)) => match render_widget_prompt(&raw, &inserts, &ctx, &io)? {
                    rendered if rendered.is_empty() => None,
                    rendered => Some(rendered),
                },
                None => None,
            };
            let target = OutputTarget::from_task(&task)?;
            if list.is_empty() {
                let _ = await_with_cancel(
                    &token,
                    io.select_index(Vec::new(), description.clone(), true),
                )
                .await?;
                // An empty menu only waits for a key press; it chooses nothing.
                target.commit(state, Value::String(String::new())).await?;
            } else {
                let graphics = terminal_graphics(&io);
                let options = list
                    .iter()
                    .map(|v| render_choice_option(v, graphics))
                    .collect::<Vec<_>>();
                let choice_index = await_with_cancel(
                    &token,
                    io.select_index(options, description.clone(), true),
                )
                .await?;
                let choice = list
                    .get(choice_index)
                    .ok_or_else(|| anyhow!("Choice index out of bounds"))?
                    .clone();
                logger.log(
                    "user_choice",
                    json!({
                        "output_name": target.label(),
                        "index": choice_index,
                        "choice": value_to_string(&choice),
                    }),
                );
                target.commit(state, choice).await?;
            }
        }
        "user_input" => {
            let (raw_prompt, inserts) = required_raw_text(&task, "prompt", &inserts_snapshot)?;
            let prompt = render_widget_prompt(&raw_prompt, &inserts, &ctx, &io)?;
            let target = OutputTarget::from_task(&task)?;
            // `default` pre-fills the line, ready to accept or edit.
            let default = as_string_or_empty(&task, "default");
            let input = await_with_cancel(&token, io.user_input(prompt, default, true)).await?;
            let escaped = input
                .replace(INSERT_START, &format!("{ESCAPE}{INSERT_START}"))
                .replace(INSERT_STOP, &format!("{ESCAPE}{INSERT_STOP}"));
            logger.log(
                "user_input",
                json!({
                    "output_name": target.label(),
                    "value": input,
                }),
            );
            target.commit(state, Value::String(escaped)).await?;
        }
        "user_edit" => {
            let item = as_string(&task, "item")?;
            let target = OutputTarget::from_task(&task)?;
            let edited = await_with_cancel(&token, io.user_edit(item)).await?;
            let escaped = edited
                .replace(INSERT_START, &format!("{ESCAPE}{INSERT_START}"))
                .replace(INSERT_STOP, &format!("{ESCAPE}{INSERT_STOP}"));
            logger.log(
                "user_edit",
                json!({
                    "output_name": target.label(),
                    "bytes": edited.len(),
                }),
            );
            target.commit(state, Value::String(escaped)).await?;
        }
        "await_insert" => {
            let name = as_string(&task, "name")?;
            loop {
                if token.is_cancelled() {
                    return Err(anyhow!("cancelled"));
                }
                if snapshot_inserts(state.clone())
                    .await
                    .get(&name)
                    .is_some_and(value_is_non_empty)
                {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        }
        "await_empty" => {
            // The exact inverse of `await_insert`: block while the key holds a real value, return
            // the moment it is empty (`""`/`[]`/`{}`) or absent. An undefined key is already empty,
            // so this returns immediately.
            let name = as_string(&task, "name")?;
            loop {
                if token.is_cancelled() {
                    return Err(anyhow!("cancelled"));
                }
                if !snapshot_inserts(state.clone())
                    .await
                    .get(&name)
                    .is_some_and(value_is_non_empty)
                {
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
        }
        "call_proc" => {
            let name = as_string(&task, "proc_name")?;
            let call_inputs = as_string_array(&task, "inputs")?;
            let call_outputs = as_string_array(&task, "outputs")?;
            let proc = named_procs
                .get(&name)
                .cloned()
                .ok_or_else(|| anyhow!("Unknown named proc '{name}'"))?;
            if proc.inputs != call_inputs {
                return Err(anyhow!(
                    "Named proc '{name}' called with inputs {:?}, but definition expects {:?}",
                    call_inputs,
                    proc.inputs
                ));
            }
            if proc.outputs != call_outputs {
                return Err(anyhow!(
                    "Named proc '{name}' called with outputs {:?}, but definition writes {:?}",
                    call_outputs,
                    proc.outputs
                ));
            }
            return execute_task(
                state,
                proc.body,
                exec.clone(),
                token,
                format!("{runtime_label}/{name}"),
            )
            .await;
        }
        "call_function" => {
            execute_function_call(
                state,
                task,
                exec.clone(),
                token,
                runtime_label,
            )
            .await?;
        }
        "destructure" => {
            let source = task.get("source").cloned().unwrap_or(Value::Null);
            let pattern = task.get("pattern").cloned().unwrap_or(Value::Null);
            let mut bindings: Vec<(String, Value)> = Vec::new();
            destructure_bind(&pattern, &source, &mut bindings)
                .map_err(|msg| anyhow!("destructuring assignment failed: {msg}"))?;
            for (key, value) in bindings {
                set_state_insert(state.clone(), &key, value).await?;
            }
        }
        "declared_proc" => {
            return execute_proc(
                state,
                task,
                exec.clone(),
                token,
                runtime_label,
            )
            .await;
        }
        "parallel_wait" => {
            let tasks = as_task_array(&task, "tasks")?;
            // A `&` wait only returns once every branch has finished, but the branches finish at
            // different times. If a fast branch completes while a slow sibling is still in flight
            // and the construct is then interrupted (menu, or a save that is later loaded), the
            // whole `parallel_wait` is re-entered on resume and must not re-run the branch that
            // already finished — that would repeat its side effects (e.g. a second `chat`
            // generation, differing from the output already shown and about to be committed).
            // So entry records every branch and completion removes one: a branch with no entry has
            // finished. Both halves happen under a single lock, so a state that holds no entry for
            // any branch is one where the construct has not started — which its parent's cursor,
            // still naming the construct, tells apart from one that finished.
            // The language has no error handling (other than the few builtins that return an error
            // *value*): a critical fault in any branch must crash the whole program at once. So a
            // `&` must NOT block on a healthy sibling once another branch has faulted — otherwise a
            // branch parked forever (e.g. `await_insert` whose key is never set) would trap the
            // error indefinitely and the program would hang with no message. Branches therefore run
            // under a shared `group` token; the first real fault cancels it so the still-pending
            // siblings unwind immediately, and we then surface that fault. Cancellation (menu/quit)
            // and an agent-input halt (`NeedsInput`) are control signals, not faults, and are
            // propagated without clearing the resume markers, exactly as before.
            let group = token.child_token();
            let branch_keys = branch_keys(&runtime_label, tasks.len());
            enter_branches(&state, &branch_keys).await;
            let mut futures = Vec::new();
            for (index, t) in tasks.into_iter().enumerate() {
                let branch_key = branch_keys[index].clone();
                if !state.lock().await.data.contains_key(&branch_key) {
                    // Completed in an earlier run that was interrupted before its siblings; the
                    // branch's effects are already in the (restored) state, so do not re-run it.
                    continue;
                }
                let child_label = branch_key.clone();
                let state_branch = state.clone();
                let group_branch = group.clone();
                let branch = execute_task(
                    state.clone(),
                    t,
                    exec.clone(),
                    group.child_token(),
                    child_label,
                );
                futures.push(async move {
                    let res = branch.await;
                    match &res {
                        Ok(_) => {
                            state_branch.lock().await.data.remove(&branch_key);
                        }
                        // A genuine fault (not a cancel/halt control signal): abort the siblings now
                        // so the wait can't hang on one that is parked.
                        Err(e) if !is_cancelled(e) && needs_input(e).is_none() => {
                            group_branch.cancel();
                        }
                        _ => {}
                    }
                    res
                });
            }
            let results = futures::future::join_all(futures).await;
            // A real fault takes priority over any sibling's control signal: `&` has no recovery, so
            // surface (and log) it immediately and crash. Cancellation / agent-input halts are kept
            // aside and only propagated if no branch actually faulted. A goto in one branch does not
            // abort its siblings — they all run to completion, then the first (in source order) goto
            // unwinds to the enclosing scope that owns the label.
            let mut pending_goto = None;
            let mut pending_control: Option<anyhow::Error> = None;
            for res in results {
                match res {
                    Ok(TaskOutcome::Goto(target)) => {
                        pending_goto.get_or_insert(target);
                    }
                    Ok(_) => {}
                    Err(e) if is_cancelled(&e) || needs_input(&e).is_some() => {
                        pending_control.get_or_insert(e);
                    }
                    Err(e) => {
                        logger.log(
                            "parallel_wait_branch_error",
                            json!({
                                "runtime_label": runtime_label,
                                "line": task.get("line").and_then(Value::as_i64),
                                "error": e.to_string(),
                            }),
                        );
                        return Err(e);
                    }
                }
            }
            // No fault. A cancellation or agent-input halt unwinds without clearing sub-indices, so a
            // resume continues the in-flight branches and skips the finished ones.
            if let Some(e) = pending_control {
                return Err(e);
            }
            // Every branch finished successfully: the construct is complete, so drop all of its
            // sub-indices and `__done` markers.
            clear_order_indices(state.clone(), &scope_key(&runtime_label)).await;
            if let Some(target) = pending_goto {
                return Ok(TaskOutcome::Goto(target));
            }
        }
        "parallel_race" => {
            let tasks = as_task_array(&task, "tasks")?;
            let group = token.child_token();
            let mut futures = FuturesUnordered::new();
            for (index, t) in tasks.into_iter().enumerate() {
                let child_label = join_label(&runtime_label, &format!("branch {}", index + 1));
                futures.push(execute_task(
                    state.clone(),
                    t,
                    exec.clone(),
                    group.child_token(),
                    child_label,
                ));
            }
            let mut first_result = None;
            let mut pending_input: Option<anyhow::Error> = None;
            while let Some(res) = futures.next().await {
                match res {
                    // A branch parked on agent input (`NeedsInput`) cannot win the race — in agent
                    // mode `user_input | chat` must let the chat complete. Remember it in case every
                    // branch is parked, but keep waiting for one that actually completes.
                    Err(e) if needs_input(&e).is_some() => {
                        pending_input.get_or_insert(e);
                    }
                    // A branch that reports `cancelled` while the race itself was not cancelled was
                    // aborted by something external to the race — e.g. its interactive widget was
                    // superseded by a sibling branch's prompt (two prompts active at once). That is
                    // not a real race outcome: it must not win, and must not propagate a cancellation
                    // up to the top executor (which would misread it as a menu/quit request). Drop
                    // that branch and keep waiting for a genuine result, like `NeedsInput` above.
                    Err(e) if is_cancelled(&e) && !token.is_cancelled() => {
                        continue;
                    }
                    other => {
                        group.cancel();
                        first_result = Some(other);
                        break;
                    }
                }
            }
            // Always drain the remaining branches before returning. On external cancellation,
            // a cheap branch like `user_input` can finish first, but long-running branches such
            // as `chat` still need a chance to observe cancellation and emit their partial logs.
            while let Some(res) = futures.next().await {
                let _ = res;
            }
            // Both external cancellation and a `NeedsInput` halt (every branch parked on input) are
            // control signals that must preserve sub-indices so a resume continues the in-flight
            // branches instead of restarting the race; only a real completion clears them.
            let halted_for_input = first_result.is_none() && pending_input.is_some();
            let was_cancelled = matches!(first_result.as_ref(), Some(Err(e)) if is_cancelled(e));
            if !was_cancelled && !halted_for_input {
                clear_order_indices(state.clone(), &scope_key(&runtime_label)).await;
            }
            if let Some(res) = first_result {
                // The winning branch may have reached a goto; having cancelled the losers above,
                // its goto now unwinds to the enclosing scope that owns the label.
                return Ok(res?);
            } else if let Some(e) = pending_input {
                return Err(e);
            }
        }
        "parallel_one_sided" => {
            // A one-sided race (`|&` / `&|`): exactly two branches, one racer and one waiter. The
            // racer's completion ends the construct and cancels the waiter; the waiter's completion
            // just drops it from the wait set, after which we keep waiting for the racer (so the
            // racer can run as long as it likes while the waiter is a background daemon, or vice
            // versa). With no error handling in the language, a critical fault in *either* branch
            // aborts the whole program at once, exactly like `&`. Cancellation (menu/quit) and an
            // agent-input halt (`NeedsInput`) are control signals, propagated without clearing the
            // resume markers.
            let tasks = as_task_array(&task, "tasks")?;
            let racer_index = task.get("racer").and_then(Value::as_i64).unwrap_or(0) as usize;
            let group = token.child_token();
            let branch_keys = branch_keys(&runtime_label, tasks.len());
            enter_branches(&state, &branch_keys).await;
            let mut futures = FuturesUnordered::new();
            for (index, t) in tasks.into_iter().enumerate() {
                let is_racer = index == racer_index;
                // The waiter can finish before the racer and then survive an interruption, so its
                // entry being gone is what stops a resume from re-running its side effects. The
                // racer never outlives a completed construct (its completion clears the subtree),
                // so its own entry is never consulted.
                let branch_key = branch_keys[index].clone();
                if !is_racer && !state.lock().await.data.contains_key(&branch_key) {
                    continue;
                }
                let child_label = branch_key.clone();
                let state_branch = state.clone();
                let branch = execute_task(
                    state.clone(),
                    t,
                    exec.clone(),
                    group.child_token(),
                    child_label,
                );
                futures.push(async move {
                    let res = branch.await;
                    if !is_racer && res.is_ok() {
                        state_branch.lock().await.data.remove(&branch_key);
                    }
                    (is_racer, res)
                });
            }
            let mut racer_result: Option<Result<TaskOutcome>> = None;
            let mut pending_control: Option<anyhow::Error> = None;
            while let Some((is_racer, res)) = futures.next().await {
                match res {
                    // A genuine fault in either branch: crash the whole program now.
                    Err(e) if !is_cancelled(&e) && needs_input(&e).is_none() => {
                        logger.log(
                            "parallel_one_sided_branch_error",
                            json!({
                                "runtime_label": runtime_label,
                                "line": task.get("line").and_then(Value::as_i64),
                                "error": e.to_string(),
                            }),
                        );
                        group.cancel();
                        return Err(e);
                    }
                    // Cancellation / agent-input halt: a control signal, not a race outcome. Keep it
                    // aside and keep waiting — a parked waiter (e.g. `chat` in agent mode) must not
                    // end the group, and the racer may still complete.
                    Err(e) => {
                        pending_control.get_or_insert(e);
                    }
                    Ok(outcome) => {
                        if is_racer {
                            group.cancel();
                            racer_result = Some(Ok(outcome));
                            break;
                        }
                        // The waiter finished cleanly; nothing ends here. Keep waiting for the racer.
                    }
                }
            }
            // Let the cancelled waiter observe cancellation and emit any partial logs.
            while futures.next().await.is_some() {}
            if let Some(res) = racer_result {
                // The construct completed via the racer; drop its sub-indices and `__done` markers.
                clear_order_indices(state.clone(), &scope_key(&runtime_label)).await;
                // Having cancelled the waiter above, a goto reached by the racer now unwinds to the
                // enclosing scope that owns the label.
                return Ok(res?);
            }
            // No racer completion: a cancellation or agent-input halt unwinds without clearing
            // sub-indices, so a resume continues the in-flight racer and skips a finished waiter.
            if let Some(e) = pending_control {
                return Err(e);
            }
        }
        "proc" => {
            let tasks = as_task_array(&task, "tasks")?;
            let sub_index_label = scope_key(&runtime_label);
            let outcome = execute_subtasks(
                &tasks,
                state.clone(),
                exec.clone(),
                token.child_token(),
                runtime_label.clone(),
                &sub_index_label,
            )
            .await?;
            {
                let mut st = state.lock().await;
                st.data.remove(&sub_index_label);
                // The block is finished, so its scratch inserts have been consumed by the statement
                // they were lowered for. Drop them here rather than at each producer: this is the
                // one point that knows the whole group ran.
                // What the group hands outward stays: a block's value (the key its `return` writes),
                // and a lowered statement's own result (its last task's output; the tasks before it
                // are that statement's scratch).
                let mut kept: Vec<String> = task.get("returns").and_then(Value::as_str).map(str::to_string).into_iter().collect();
                if task.get("lowered").and_then(Value::as_bool) == Some(true) {
                    kept.extend(tasks.last().map(|last| generated_outputs(std::slice::from_ref(last))).unwrap_or_default());
                }
                for name in generated_outputs(&tasks) {
                    if !kept.contains(&name) {
                        st.inserts_mut().remove(&name);
                    }
                }
            }
            // A goto that the block did not own propagates to the enclosing scope.
            return Ok(outcome);
        }
        "label" => {}
        "unescape" => {
            let item = task.get("item").cloned().unwrap_or(Value::Null);
            let target = OutputTarget::from_task(&task)?;
            let unescaped = recursive_unescape(item);
            // `unescape` is the explicit opt-in to interpolate external content, so it is strict:
            // a `{key}` in that content that resolves to nothing is an error like anywhere else.
            let interpolated = recursive_interpolate(&inserts_snapshot, unescaped, &ctx, true)?;
            target.commit(state, interpolated).await?;
        }
        "print" => {
            // `text` is left raw by the interpolation pass (see the exempt list) so embedded
            // image blobs survive; interpolate it here into parts. Saved output keeps the text
            // placeholder; the terminal gets inline images when it supports graphics.
            let (raw, inserts) = required_raw_text(&task, "text", &inserts_snapshot)?;
            let parts = interpolate_parts(&inserts, &raw, &ctx)?;
            // Styling rides inside the text as ANSI (from `{RED}`/`{BOLD}`/`{#FFAA00}` style keys),
            // so it is part of the stored transcript and survives save/reload and menu redraws —
            // the word-wrapper already treats ANSI as zero-width. Append an implicit RESET so a
            // trailing style never bleeds into the next print.
            let stored = parts_display_string(&parts, false) + crate::color::RESET;
            let display = parts_display_string(&parts, terminal_graphics(&io)) + crate::color::RESET;
            append_state_output(state.clone(), &stored, &display).await;
            io.write(output_tail(&display)).await;
            io.flush_output().await;
        }
        "sleep" => {
            let seconds_val = task.get("seconds").cloned().unwrap_or(Value::Null);
            let seconds = if let Some(s) = seconds_val.as_str() {
                rust_decimal::prelude::ToPrimitive::to_f64(&eval_math(&inserts_snapshot, s, &ctx)?)
                    .ok_or_else(|| anyhow!("sleep: '{s}' is not a number of seconds"))?
            } else {
                seconds_val.as_f64().unwrap_or(0.0)
            };
            tokio::select! {
                _ = sleep(Duration::from_millis((seconds * 1000.0) as u64)) => {}
                _ = token.cancelled() => return Err(anyhow!("cancelled")),
            }
        }
        "clear" => {
            set_state_output(state.clone(), String::new(), String::new()).await;
            io.clear().await;
        }
        "shell" => {
            // The command is about to leave the engine, so unescape it to literal braces — a
            // command built from escaped external text (e.g. an LLM's `awk '{print}'`) must run
            // verbatim, not with the internal escape markers.
            let command = unescape_braces(&as_string(&task, "command")?);
            let target = OutputTarget::from_task(&task)?;
            let stdin_data = task
                .get("stdin")
                .and_then(Value::as_str)
                .map(unescape_braces)
                .unwrap_or_default();
            let cwd = task
                .get("cwd")
                .and_then(Value::as_str)
                .map(unescape_braces);
            let timeout_secs = task
                .get("timeout")
                .and_then(num_arg)
                .unwrap_or(30.0)
                .max(0.0);
            let max_output = task
                .get("max_output")
                .and_then(num_arg)
                .map(|n| n as usize)
                .unwrap_or(1_048_576);
            let result = run_shell(
                &command,
                &stdin_data,
                cwd.as_deref(),
                &ctx.program_dir,
                timeout_secs,
                max_output,
                &token,
            )
            .await?;
            logger.log(
                "shell",
                json!({
                    "output_name": target.label(),
                    "exit": result.get("exit_code").and_then(Value::as_str),
                }),
            );
            // Shell output is external text: store it brace-escaped so any `{...}` it contains is
            // inert and never interpolates. It is unescaped again at output boundaries.
            target.commit(state, recursive_escape(result)).await?;
        }
        "open" => {
            let uri = as_string(&task, "uri")?;
            let target = OutputTarget::from_task(&task)?;
            let mime_override = task.get("mime").and_then(Value::as_str).map(str::to_string);
            let value = open_resource(&uri, mime_override, &ctx).await?;
            target.commit(state, value).await?;
        }
        "goto" => {
            let target = as_string(&task, "name")?;
            if target != "CONTINUE" {
                logger.log("goto", json!({ "target": target.clone() }));
                return Ok(TaskOutcome::Goto(target));
            }
        }
        "match" => {
            let cases = task
                .get("cases")
                .and_then(Value::as_array)
                .ok_or_else(|| task_error(&task, "match cases must be array"))?;

            // The subject keeps its real type: a string template, or a list literal like
            // `[ {a}, {b} ]`. It is interpolated structurally (never flattened to a string),
            // so list subjects can be matched element-wise.
            let raw_subject = task
                .get("text")
                .cloned()
                .ok_or_else(|| task_error(&task, "match requires a text subject"))?;
            // Strict, like everywhere else: every interpolated key must be assigned — unless a `~`
            // arm is present, which catches a subject whose lookup resolved to nothing. The analyzer
            // proves the subject is otherwise defined, so this only fires when there is a `~` to catch.
            let subject = match recursive_interpolate(&inserts_snapshot, raw_subject, &ctx, true) {
                Ok(value) => value,
                Err(error)
                    if any_undefined_pattern(cases) && crate::interp::is_missing_key(&error) =>
                {
                    undefined_subject()
                }
                Err(error) => return Err(error),
            };

            let mut selected = None;
            let mut captures: Vec<Value> = Vec::new();
            'cases: for (case_index, case) in cases.iter().enumerate() {
                let obj = case
                    .as_object()
                    .ok_or_else(|| task_error(&task, "match case must be object"))?;
                let pattern = obj
                    .get("pattern")
                    .ok_or_else(|| task_error(&task, "match case has no pattern"))?;
                // Patterns interpolate strictly, like the subject. `{n}` first becomes a
                // backreference sentinel so it is matched against capture n, not looked up.
                let pattern = interpolate_pattern(pattern, &inserts_snapshot, &ctx)?;
                let mut case_captures = Vec::new();
                if structural_match(&pattern, &subject, &mut case_captures) {
                    selected = Some((case_index, obj));
                    captures = case_captures;
                    break 'cases;
                }
            }
            let subject_preview = preview_value(&subject, PREVIEW_LONG);
            let (case_index, selected_case) =
                selected.ok_or_else(|| no_match_error(&task, &subject_preview, cases))?;
            let branch_tasks = selected_case
                .get("tasks")
                .and_then(Value::as_array)
                .ok_or_else(|| task_error(&task, "match case tasks must be array"))?
                .iter()
                .map(|value| {
                    value
                        .as_object()
                        .cloned()
                        .ok_or_else(|| task_error(&task, "match case task must be object"))
                })
                .collect::<Result<Vec<_>>>()?;
            logger.log(
                "match",
                json!({
                    "value": quoted_preview(&subject, PREVIEW_SHORT),
                    "branch": case_index + 1,
                }),
            );

            // The branch is its own capture scope. Clear every `{n}` an enclosing match/replace/
            // bound so the branch sees only this match's captures (not the outer ones at
            // higher indices), then bind `{1}`, `{2}`, … . The cleared outer captures are restored
            // after the branch, so the enclosing scope resumes intact.
            let before = snapshot_inserts(state.clone()).await;
            let outer_caps: Vec<(String, Value)> = before
                .iter()
                .filter(|(key, _)| is_capture_key(key))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            for (key, _) in &outer_caps {
                delete_state_insert(state.clone(), key).await;
            }
            for (i, capture) in captures.iter().enumerate() {
                set_state_insert(state.clone(), &(i + 1).to_string(), capture.clone()).await?;
            }

            let match_index_label = join_label(&runtime_label, "match");
            let branch_result = execute_subtasks(
                &branch_tasks,
                state.clone(),
                exec.clone(),
                token.child_token(),
                format!("{runtime_label}/match"),
                &match_index_label,
            )
            .await;

            // Drop this match's captures, then restore the enclosing scope's.
            for i in 0..captures.len() {
                delete_state_insert(state.clone(), &(i + 1).to_string()).await;
            }
            for (key, value) in outer_caps {
                set_state_insert(state.clone(), &key, value).await?;
            }
            // Clear the branch's progress counter on successful completion, so a
            // re-entry of the same match (e.g. inside a loop, which reuses the
            // runtime label) starts the branch fresh instead of resuming past its
            // end and skipping the body. On error the counter is kept for resume,
            // mirroring how loop/proc bodies treat their own order index.
            if branch_result.is_ok() {
                state.lock().await.data.remove(&match_index_label);
            }
            // A goto out of the branch unwinds to the enclosing scope that owns the label.
            return Ok(branch_result?);
        }
        "replace" => {
            let item = task.get("item").cloned().unwrap_or(Value::Null);
            let target = OutputTarget::from_task(&task)?;
            let maps = task
                .get("maps")
                .and_then(Value::as_array)
                .ok_or_else(|| anyhow!("replacement maps must be array"))?
                .clone();
            let repeat = task.get("repeat").and_then(Value::as_bool) == Some(true);
            // The header already reported the subject; the per-pass steps are logged from inside
            // apply_replacement_maps as the value evolves.
            let result = apply_replacement_maps(
                item,
                &maps,
                &inserts_snapshot,
                &ctx,
                repeat,
                &exec,
                &token,
                &runtime_label,
            )
            .await?;
            target.commit(state, result).await?;
        }
        "show_inserts" => {
            let mut inserts = snapshot_inserts(state.clone()).await;
            inserts.retain(|key, _| !is_generated_insert(key));
            // Show the state as indented interpolation-engine source (the save format), never JSON.
            let text = crate::save::format_ie_value(&Value::Object(inserts), 0);
            let _ = await_with_cancel(
                    &token,
                io.select_index(vec!["Dismiss".to_string()], Some(text), true),
            )
            .await?;
        }
        "random_choice" => {
            let list = as_array(&task, "list")?;
            let target = OutputTarget::from_task(&task)?;
            if list.is_empty() {
                return Err(anyhow!("random_choice list is empty"));
            }
            let idx = random::<usize>() % list.len();
            let item = list.get(idx).cloned().unwrap_or(Value::Null);
            logger.log(
                "random_choice",
                json!({
                    "output_name": target.label(),
                    "index": idx,
                    "choice": value_to_string(&item),
                }),
            );
            target.commit(state, item).await?;
        }
        "shuffle" => {
            let mut list = as_array(&task, "list")?;
            let target = OutputTarget::from_task(&task)?;
            rand::seq::SliceRandom::shuffle(list.as_mut_slice(), &mut rand::thread_rng());
            target.commit(state, Value::Array(list)).await?;
        }
        "delete" => {
            let wildcards = as_array(&task, "wildcards")?;
            let mut deleted = Vec::new();
            let keys = snapshot_inserts(state.clone())
                .await
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            for k in keys {
                if wildcards
                    .iter()
                    .any(|w| wildcard_match(&value_to_string(w), &k))
                {
                    delete_state_insert(state.clone(), &k).await;
                    deleted.push(k);
                }
            }
            logger.log(
                "delete",
                json!({
                    "count": deleted.len(),
                    "keys": deleted,
                }),
            );
        }
        "delete_except" => {
            let wildcards = as_array(&task, "wildcards")?;
            let mut deleted = Vec::new();
            let keys = snapshot_inserts(state.clone())
                .await
                .keys()
                .cloned()
                .collect::<Vec<_>>();
            for k in keys {
                if !wildcards
                    .iter()
                    .any(|w| wildcard_match(&value_to_string(w), &k))
                {
                    delete_state_insert(state.clone(), &k).await;
                    deleted.push(k);
                }
            }
            logger.log(
                "delete_except",
                json!({
                    "count": deleted.len(),
                    "keys": deleted,
                }),
            );
        }
        "math" => {
            let target = OutputTarget::from_task(&task)?;
            let source = as_string(&task, "expression")?;
            let result = crate::math::eval_expression(&inserts_snapshot, &source, &ctx)?;
            let result = crate::math::format_number(result);
            logger.log(
                "math",
                json!({
                    "output_name": target.label(),
                    "expression": source,
                    "result": result,
                }),
            );
            target.commit(state, Value::String(result)).await?;
        }
        "set_index" => {
            // `name[i] = v`: `current` reads the value held in `name` (strictly, so it must exist),
            // which is changed at `path` and stored back.
            let target = OutputTarget::from_task(&task)?;
            let mut root = recursive_interpolate(
                &inserts_snapshot,
                task.get("current").cloned().unwrap_or(Value::Null),
                &ctx,
                true,
            )?;
            let path = task.get("path").and_then(Value::as_array).cloned().unwrap_or_default();
            let value = match task.get("value") {
                Some(v) => Some(recursive_interpolate(&inserts_snapshot, v.clone(), &ctx, true)?),
                None => None,
            };
            set_at_path(&mut root, &path, value, &inserts_snapshot, &ctx)?;
            target.commit(state, root).await?;
        }
        "write" => {
            let item = task.get("item").cloned().unwrap_or(Value::Null);
            let path = as_string(&task, "path")?;
            let resolved = resolve_path(&ctx, &path);
            let parent = resolved
                .parent()
                .unwrap_or_else(|| std::path::Path::new("."));
            if !parent.is_dir() {
                return Err(anyhow!(
                    "write path '{}' does not exist",
                    resolved.display()
                ));
            }
            if resolved.is_dir() {
                return Err(anyhow!(
                    "write path '{}' is a directory",
                    resolved.display()
                ));
            }
            // Stringify in interpolation-engine syntax (a list/object writes as `[..]`/`(k=v ..)`,
            // never JSON); `value_to_string` already handles scalars.
            let content = value_to_string(&recursive_unescape(item));
            let bytes = content.len();
            fs::write(&resolved, &content)?;
            logger.log(
                "write",
                json!({
                    "path": resolved.to_string_lossy(),
                    "bytes": bytes,
                }),
            );
        }
        "speak" => {
            // `text` is left raw by the interpolation pass (like `print`'s) so embedded blobs
            // survive; the parts are the spoken runs and the audio blobs, in written order.
            let (raw, inserts) = required_raw_text(&task, "text", &inserts_snapshot)?;
            let parts = interpolate_parts(&inserts, &raw, &ctx)?;
            let segments = speech_segments(&parts)?;
            // Voice settings the call leaves out come from `generation_args`, evaluated now like a
            // `chat`'s, so they see the inserts as they are at this call.
            let mut args = task.clone();
            let defaults = crate::chat::speak_defaults(&task, completion_args.as_ref());
            if !defaults.is_empty() {
                args.extend(
                    evaluate_generation_args(
                        state.clone(),
                        &defaults,
                        exec.clone(),
                        token.child_token(),
                        &runtime_label,
                        &inserts_snapshot,
                        &ctx,
                    )
                    .await?,
                );
            }
            let path_arg = |key: &str| -> Result<Option<String>> {
                match args.get(key) {
                    Some(_) => Ok(Some(
                        resolve_path(&ctx, &as_string(&args, key)?).to_string_lossy().to_string(),
                    )),
                    None => Ok(None),
                }
            };
            let voice_sample_path = path_arg("voice_sample_path")?;
            let voice_transcript_path = path_arg("voice_transcript_path")?;
            let tts_instruction = map_string(&args, "tts_instruction").unwrap_or_default();
            let voice_speed = voice_speed(args.get("voice_speed"))?;
            let spoken_chars: usize = segments
                .iter()
                .map(|seg| match seg {
                    SpeechSegment::Text(text) => text.len(),
                    SpeechSegment::Audio(_) => 0,
                })
                .sum();
            logger.log(
                "speak",
                json!({
                    "voice_sample_path": voice_sample_path.clone().unwrap_or_default(),
                    "tts_instruction": tts_instruction,
                    "voice_speed": voice_speed.to_string(),
                    "text_len": spoken_chars,
                    "segments": segments.len(),
                }),
            );
            // Audio plays through the browser page; only meaningful in the interactive UI.
            if !segments.is_empty() {
                if let Io::Ui(_) = &io {
                    // Only text loads the speech model; audio blobs alone just play.
                    if segments.iter().any(|seg| matches!(seg, SpeechSegment::Text(_))) {
                        ensure_speech_ui(&ctx, &logger);
                    } else {
                        ensure_audio_ui(&ctx, &logger);
                    }
                    if let Err(e) = play_speech(
                        &segments,
                        voice_sample_path,
                        voice_transcript_path,
                        tts_instruction,
                        voice_speed,
                        &token,
                    ).await {
                        audio_web::set_error(format!("speak: {e:#}"));
                        logger.log("tts", json!({ "msg": format!("speak: {e:#}"), "error": true }));
                    }
                }
            }
        }
        "chat" => {
            let target = OutputTarget::from_task(&task)?;

            // `generation_args` values are templates, not literals: they are evaluated here, per
            // call, so a chat sees the inserts as they are now rather than as they were at load.
            // That is what lets `generation_args(show = {blind} @(true: false false: true))`
            // track a `blind` that flips mid-run.
            let completion_args = evaluate_generation_args(
                state.clone(),
                completion_args.as_ref(),
                exec.clone(),
                token.child_token(),
                &runtime_label,
                &inserts_snapshot,
                &ctx,
            )
            .await?;
            let completion_args = Arc::new(completion_args);

            let mut completion = build_chat_completion(&task, completion_args.as_ref())?;

            let start_str = completion
                .remove("start_str")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            let stop_str = completion
                .remove("stop_str")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            let hide_start_str = completion
                .remove("hide_start_str")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            let hide_stop_str = completion
                .remove("hide_stop_str")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            // One output unless asked otherwise. A value that isn't a whole number names no number
            // of outputs, so it is an error rather than a quiet fallback to 1.
            let n_outputs = match completion.remove("n_outputs") {
                None | Some(Value::Null) => 1,
                Some(value) => {
                    let text = value_to_string(&value);
                    text.trim().parse::<i64>().map_err(|_| {
                        anyhow!("chat n_outputs must be a whole number, got '{text}'")
                    })?
                }
            };
            crate::chat::check_n_outputs(n_outputs, &start_str)?;
            let show = parse_boolish(completion.remove("show"), true);
            let show_thinking = parse_boolish(completion.remove("show_thinking"), false);
            let choices_list = completion
                .remove("choices_list")
                .and_then(|v| v.as_array().cloned())
                .map(|arr| arr.iter().map(value_to_string).collect::<Vec<_>>());
            // `enable_tts = 'true'` speaks the streamed reply in the cloned voice.
            let enable_tts = match completion.remove("enable_tts").map(|v| value_to_string(&v)).as_deref() {
                None | Some("false") => false,
                Some("true") => true,
                Some(other) => {
                    return Err(anyhow!("enable_tts must be 'true' or 'false', got '{other}'"))
                }
            };
            let voice_sample_path = completion
                .remove("voice_sample_path")
                .and_then(|v| v.as_str().map(|s| s.to_string()));
            let voice_transcript_path = completion
                .remove("voice_transcript_path")
                .and_then(|v| v.as_str().map(|s| s.to_string()));
            let tts_instruction = completion
                .remove("tts_instruction")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_default();
            let voice_speed = voice_speed(completion.remove("voice_speed").as_ref())?;
            let api_url = completion
                .remove("api_url")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_else(crate::chat::default_api_url);
            let api_key = completion
                .remove("api_key")
                .and_then(|v| v.as_str().map(|s| s.to_string()))
                .unwrap_or_else(crate::chat::default_api_key);
            let model_name = completion
                .get("model")
                .and_then(Value::as_str)
                .map(|s| s.to_string());
            let extra_body = completion
                .remove("extra_body")
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            update_runtime_current_chat_defaults(
                runtime_status.clone(),
                model_name.clone(),
                api_url.clone(),
            )
            .await;

            let messages = build_chat_messages(&task, &inserts_snapshot, &ctx, completion_args.as_ref())?;
            let messages_for_log = messages.clone();

            logger.log(
                "chat_start",
                json!({
                    "output_name": target.label(),
                    "messages": messages.len(),
                }),
            );
            let tts_writer = if let (Io::Ui(_), true) = (&io, enable_tts) {
                let path = voice_sample_path.as_deref().ok_or_else(|| {
                    anyhow!("enable_tts needs a voice_sample_path — the reference .wav whose voice is cloned")
                })?;
                ensure_speech_ui(&ctx, &logger);
                let resolved = resolve_path(&ctx, path);
                if !resolved.exists() {
                    return Err(anyhow!(
                        "voice_sample_path does not exist: {}",
                        resolved.display()
                    ));
                }
                if resolved.is_dir() {
                    return Err(anyhow!(
                        "voice_sample_path is a directory, expected a .wav file: {}",
                        resolved.display()
                    ));
                }
                let transcript = voice_transcript_path.as_deref().ok_or_else(|| {
                    anyhow!("enable_tts needs a voice_transcript_path — the clip's exact transcript")
                })?;
                let transcript = resolve_path(&ctx, transcript);
                match crate::tts::TtsSession::start(
                    resolved.to_string_lossy().to_string(),
                    transcript.to_string_lossy().to_string(),
                    tts_instruction,
                    voice_speed,
                ) {
                    Ok(session) => Some(Arc::new(StdMutex::new(session))),
                    Err(e) => {
                        audio_web::set_error(format!("chat: {e:#}"));
                        logger.log("tts", json!({ "msg": format!("chat: {e:#}"), "error": true }));
                        None
                    }
                }
            } else {
                None
            };
            let ui_stream = match &io {
                Io::Ui(ui) => Some(ui.clone()),
                Io::Agent(_) => None,
            };

            let (
                ChatResult {
                    outputs,
                    visual_output,
                    raw,
                    stats,
                    tool_calls,
                    ..
                },
                request_args_for_log,
                assistant_reasoning,
            ) = loop {
                // `( n_outputs_done = k ) = chat(...)` grants write permission to `k` for the whole
                // call, not just at the end: the count starts at 0 and is set to the true number of
                // finished outputs as each one lands. Set, never incremented, so a parallel branch
                // that clobbers or deletes the key is corrected by the next output rather than
                // leaving the count permanently wrong.
                let progress_key = target.binding_for("n_outputs_done");
                let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel::<usize>();
                if let Some(key) = &progress_key {
                    set_state_insert(state.clone(), key, Value::String("0".to_string())).await?;
                }
                let chat_args = ChatArgs {
                    messages: messages.clone(),
                    completion_args: completion.clone(),
                    start_str: start_str.clone(),
                    stop_str: stop_str.clone(),
                    hide_start_str: hide_start_str.clone(),
                    hide_stop_str: hide_stop_str.clone(),
                    n_outputs,
                    show,
                    choices_list: choices_list.clone(),
                    extra_body: extra_body.clone(),
                    api_url: api_url.clone(),
                    api_key: api_key.clone(),
                    outputs_done: progress_key.as_ref().map(|_| progress_tx),
                };
                let request_args_for_log = build_chat_request_args_for_log(&chat_args);
                let streamed_raw_partial = Arc::new(StdMutex::new(String::new()));
                let streamed_raw_partial_for_cb = streamed_raw_partial.clone();
                let streamed_reasoning_partial = Arc::new(StdMutex::new(String::new()));
                let streamed_reasoning_partial_for_cb = streamed_reasoning_partial.clone();
                let thinking_display = Arc::new(StdMutex::new(ThinkingDisplayState::default()));
                let thinking_display_for_visual = thinking_display.clone();
                let thinking_display_for_reasoning = thinking_display.clone();
                let io_clone = io.clone();
                let io_clone_for_reasoning = io.clone();
                let io_clone_for_finish = io.clone();
                let ui_stream = ui_stream.clone();
                let ui_stream_for_reasoning = ui_stream.clone();
                let ui_stream_for_finish = ui_stream.clone();
                let tts_clone = tts_writer.clone();
                let mut on_raw_text = move |text: &str| -> Result<()> {
                    if let Ok(mut partial) = streamed_raw_partial_for_cb.lock() {
                        partial.push_str(text);
                    }
                    Ok(())
                };
                let mut on_visual_text = move |text: &str| -> Result<()> {
                    // Display is what `show = false` suppresses; the TTS write below still runs, so
                    // a hidden reply is still spoken.
                    if show {
                        let prefix = thinking_display_for_visual
                            .lock()
                            .map(|mut state| thinking_output_prefix(&mut state, ui_stream.is_some()))
                            .unwrap_or_default();
                        let text_owned = format!("{prefix}{text}");
                        if let Some(ui) = &ui_stream {
                            ui.write(text_owned.clone());
                        } else {
                            let io2 = io_clone.clone();
                            tokio::spawn(async move {
                                io2.write(text_owned).await;
                            });
                        }
                    }
                    if let Some(writer) = tts_clone.as_ref() {
                        let mut guard = writer
                            .lock()
                            .map_err(|_| anyhow!("TTS writer lock poisoned"))?;
                        guard.write(text);
                    }
                    Ok(())
                };
                let mut on_reasoning_text = move |text: &str| -> Result<()> {
                    if let Ok(mut partial) = streamed_reasoning_partial_for_cb.lock() {
                        partial.push_str(text);
                    }
                    if !show_thinking {
                        return Ok(());
                    }
                    let text_owned = thinking_display_for_reasoning
                        .lock()
                        .map(|mut state| {
                            note_thinking_text(&mut state, text);
                            style_thinking_text(&mut state, text, ui_stream_for_reasoning.is_some())
                        })
                        .unwrap_or_else(|_| text.to_string());
                    if let Some(ui) = &ui_stream_for_reasoning {
                        ui.write(text_owned);
                    } else {
                        let io2 = io_clone_for_reasoning.clone();
                        tokio::spawn(async move {
                            io2.write(text_owned).await;
                        });
                    }
                    Ok(())
                };
                let result = {
                    let chat = run_chat(
                        chat_args,
                        ChatStreamCallbacks {
                            on_raw_text: Some(&mut on_raw_text),
                            on_visual_text: Some(&mut on_visual_text),
                            on_reasoning_text: Some(&mut on_reasoning_text),
                        },
                    );
                    tokio::pin!(chat);
                    loop {
                        tokio::select! {
                            res = &mut chat => break res,
                            _ = token.cancelled() => break Err(anyhow!("cancelled")),
                            Some(done) = progress_rx.recv() => {
                                if let Some(key) = &progress_key {
                                    set_state_insert(
                                        state.clone(),
                                        key,
                                        Value::String(done.to_string()),
                                    )
                                    .await?;
                                }
                            }
                        }
                    }
                };
                let thinking_suffix = thinking_display
                    .lock()
                    .map(|mut state| {
                        finish_thinking_text(&mut state, ui_stream_for_finish.is_some()).to_string()
                    })
                    .unwrap_or_default();
                if !thinking_suffix.is_empty() {
                    if let Some(ui) = &ui_stream_for_finish {
                        ui.write(thinking_suffix);
                    } else {
                        let io2 = io_clone_for_finish.clone();
                        tokio::spawn(async move {
                            io2.write(thinking_suffix).await;
                        });
                    }
                }
                let ChatResult {
                    outputs,
                    visual_output,
                    raw,
                    stats,
                    tool_calls,
                    finish_reason,
                } = match result {
                    Ok(result) => result,
                    Err(err) => {
                        let assistant_partial = streamed_raw_partial
                            .lock()
                            .map(|s| s.clone())
                            .unwrap_or_default();
                        let assistant_partial = if assistant_partial.is_empty() {
                            Value::Null
                        } else {
                            Value::String(assistant_partial)
                        };
                        let assistant_reasoning_partial = streamed_reasoning_partial
                            .lock()
                            .map(|s| s.clone())
                            .unwrap_or_default();
                        let assistant_reasoning_partial = if assistant_reasoning_partial.is_empty()
                        {
                            Value::Null
                        } else {
                            Value::String(assistant_reasoning_partial)
                        };
                        if is_cancelled(&err) {
                            // The stream was cut short (lost a `|` race, or a menu/quit). Leave a
                            // transcript marker so the agent sees the output is partial.
                            io.mark_interrupted().await;
                            logger.log(
                                "chat_interrupted",
                                json!({
                                    "output_name": target.label(),
                                    "messages": messages_for_log.clone(),
                                    "request_args": request_args_for_log,
                                    "assistant_reasoning": assistant_reasoning_partial,
                                    "assistant_raw": assistant_partial,
                                }),
                            );
                            return Err(err);
                        }
                        io.write(format!("\n{}\n", err)).await;
                        logger.log(
                            "chat_error",
                            json!({
                                "output_name": target.label(),
                                "error": err.to_string(),
                                "messages": messages_for_log.clone(),
                                "request_args": request_args_for_log,
                                "assistant_reasoning": assistant_reasoning_partial,
                                "assistant_raw": assistant_partial,
                            }),
                        );
                        return Err(UserVisibleError::new(err.to_string()).into());
                    }
                };
                let assistant_reasoning = streamed_reasoning_partial
                    .lock()
                    .map(|s| s.clone())
                    .unwrap_or_default();
                // A turn that emitted tool calls is complete even with no textual content: the
                // OpenAI protocol sends the call under `delta.tool_calls` and leaves `content`
                // empty, so the output filter yields zero outputs. Only treat zero outputs as a
                // failed generation worth retrying when the model also produced no tool calls.
                // An unlimited `n_outputs` takes whatever the model emits, so anything but nothing
                // is a complete generation.
                let required = crate::chat::output_limit(n_outputs).unwrap_or(1);
                let wanted = match crate::chat::output_limit(n_outputs) {
                    Some(n) => n.to_string(),
                    None => "at least 1".to_string(),
                };
                if outputs.len() < required && tool_calls.is_empty() {
                    // Record what the model actually produced so a retry isn't a black box: its raw
                    // completion and reasoning (the usual cause is the output filter finding fewer
                    // than `n_outputs` delimited sections in otherwise-nonempty text).
                    logger.log(
                        "chat_retry",
                        json!({
                            "output_name": target.label(),
                            "reason": format!("expected {wanted} outputs, got {}", outputs.len()),
                            "finish_reason": finish_reason.clone(),
                            "parsed_outputs": outputs.clone(),
                            "assistant_raw": raw.clone(),
                            "assistant_reasoning": if assistant_reasoning.is_empty() {
                                Value::Null
                            } else {
                                Value::String(assistant_reasoning.clone())
                            },
                            "messages": messages_for_log.clone(),
                            "request_args": request_args_for_log.clone(),
                        }),
                    );
                    io.write(format!(
                        "\n(Expected {wanted} outputs, got {}. Retrying.)\n",
                        outputs.len()
                    ))
                    .await;
                    sleep(Duration::from_secs(2)).await;
                    continue;
                }
                break (
                    ChatResult {
                        outputs,
                        visual_output,
                        raw,
                        stats,
                        tool_calls,
                        finish_reason,
                    },
                    request_args_for_log,
                    assistant_reasoning,
                );
            };

            // Close the TTS input now (starts synthesizing the trailing text) but DON'T block on
            // playback yet — the reply's text must be committed and flushed to the transcript first,
            // or the visible output appears to freeze until the speech finishes. The blocking wait
            // (wait/race semantics) happens after the output is on screen, below.
            let tts_playback = if let Some(writer) = tts_writer.as_ref() {
                let mut guard = writer
                    .lock()
                    .map_err(|_| anyhow!("TTS writer lock poisoned"))?;
                guard.finish();
                guard.close_input();
                Some(guard.playback())
            } else {
                None
            };

            let outputs_len = outputs.len();
            let visual_len = visual_output.len();
            update_last_chat_status(
                runtime_status.clone(),
                model_name.clone(),
                api_url.clone(),
                stats.clone(),
            )
            .await;
            // `chat` returns an object `(reasoning, content, output, tool_calls)`. `content` is
            // everything the model wrote; `output` is what `start_str`/`stop_str` and `n_outputs`
            // pulled out of it — a string for one output, a list of strings for several. With no
            // extraction the two are the same text. LLM output is external text, so the whole
            // envelope is stored brace-escaped — any `{...}` the model emits (in content, output,
            // reasoning, or tool arguments) is inert and never interpolates; it is unescaped again
            // at output boundaries.
            let output = if crate::chat::is_multi_output(n_outputs) {
                Value::Array(outputs.iter().cloned().map(Value::String).collect())
            } else {
                Value::String(outputs.first().cloned().unwrap_or_default())
            };
            let mut envelope = Map::new();
            envelope.insert(
                "reasoning".to_string(),
                Value::String(assistant_reasoning.clone()),
            );
            envelope.insert("content".to_string(), Value::String(raw.clone()));
            envelope.insert("output".to_string(), output);
            envelope.insert(
                "n_outputs_done".to_string(),
                Value::String(outputs.len().to_string()),
            );
            envelope.insert("tool_calls".to_string(), tool_calls_to_value(&tool_calls));
            target
                .commit(state.clone(), recursive_escape(Value::Object(envelope)))
                .await?;

            logger.log(
                "chat_done",
                json!({
                    "output_name": target.label(),
                    "outputs": outputs_len,
                    "visual_len": visual_len,
                    "messages": messages_for_log,
                    "request_args": request_args_for_log.clone(),
                    "assistant_reasoning": assistant_reasoning,
                    "assistant_raw": raw,
                    "assistant_tool_calls": tool_calls_for_log(&tool_calls),
                }),
            );
            if !visual_output.is_empty() {
                // Chat output is model text (no image blobs), so the stored and display forms match.
                append_state_output(state.clone(), &visual_output, &visual_output).await;
                io.flush_output().await;
            }

            // Now that the reply is fully on screen, follow the same wait/race semantics as `speak`:
            // block until the spoken reply finishes playing, but let a losing parallel-race branch
            // interrupt it. Doing this AFTER the commit keeps printing from stalling on TTS.
            if let Some(playback) = tts_playback {
                if await_with_cancel(&token, playback.wait_until_played())
                    .await
                    .is_err()
                {
                    if let Some(writer) = tts_writer.as_ref() {
                        if let Ok(mut guard) = writer.lock() {
                            guard.interrupt();
                        }
                    }
                }
            }

            if exec.edit_pairs_path.is_some() {
                runtime_status.lock().await.last_exchange = Some(LastExchange {
                    generation_args: request_args_for_log,
                    messages: messages.clone(),
                    rejected: assistant_output(&raw, &assistant_reasoning, &tool_calls),
                });
            }
        }
        _ => return Err(anyhow!("Unknown cmd '{cmd}'")),
    }

    Ok(TaskOutcome::None)
    }
    .await;

    // `execute_task` attaches the line tag.
    result
}

fn value_is_non_empty(value: &Value) -> bool {
    match value {
        Value::Null => unreachable!("{}", crate::common::NO_NULL),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Bool(_) | Value::Number(_) => true,
    }
}

#[async_recursion(?Send)]
async fn snapshot_inserts(state: Arc<Mutex<State>>) -> Map<String, Value> {
    let (mut local, parent, read_keys, write_keys) = {
        let st = state.lock().await;
        (
            st.inserts().clone(),
            st.scope_parent.clone(),
            st.scope_read_keys.clone(),
            st.scope_write_keys.clone(),
        )
    };
    let Some(parent) = parent else {
        return local;
    };
    let parent_inserts = snapshot_inserts(parent).await;
    for key in read_keys.iter().chain(write_keys.iter()) {
        if let Some(value) = parent_inserts.get(key) {
            local.insert(key.clone(), value.clone());
        } else {
            local.remove(key);
        }
    }
    local
}

/// Where a command's result goes. Normally that is one insert named on the left of the `=`. A
/// destructuring assignment names several, and the pattern travels with the command itself rather
/// than being applied to a temporary afterwards: the left of an `=` grants write permission, so the
/// command holds those keys and can commit a part of its result the moment it knows it.
#[derive(Clone, Debug)]
enum OutputTarget {
    Name(String),
    Pattern(Value),
}

impl OutputTarget {
    fn from_task(task: &Task) -> Result<Self> {
        match task.get("pattern") {
            Some(pattern) => Ok(Self::Pattern(pattern.clone())),
            None => Ok(Self::Name(as_string(task, "output_name")?)),
        }
    }

    /// The insert bound to `key` of an object result, if the program asked for that part by name.
    /// A command with a part to report while it still runs writes it here.
    fn binding_for(&self, key: &str) -> Option<String> {
        let Self::Pattern(pattern) = self else {
            return None;
        };
        pattern
            .get("__obj__")?
            .get(key)?
            .get("__bind__")?
            .as_str()
            .map(ToString::to_string)
    }

    /// What the log calls this output.
    fn label(&self) -> String {
        match self {
            // A temp the engine made for an expression is no name the author wrote.
            Self::Name(name) if is_generated_insert(name) => String::new(),
            Self::Name(name) => name.clone(),
            Self::Pattern(pattern) => {
                let mut binds = Vec::new();
                crate::analyzer::collect_pattern_binds(pattern, &mut binds);
                binds.join(", ")
            }
        }
    }

    async fn commit(&self, state: Arc<Mutex<State>>, value: Value) -> Result<()> {
        match self {
            Self::Name(name) => set_state_insert(state, name, value).await?,
            Self::Pattern(pattern) => {
                let mut bindings: Vec<(String, Value)> = Vec::new();
                destructure_bind(pattern, &value, &mut bindings)
                    .map_err(|msg| anyhow!("destructuring assignment failed: {msg}"))?;
                for (key, bound) in bindings {
                    set_state_insert(state.clone(), &key, bound).await?;
                }
            }
        }
        Ok(())
    }
}

#[async_recursion(?Send)]
async fn set_state_insert(state: Arc<Mutex<State>>, key: &str, value: Value) -> Result<()> {
    // `+ = cmd(…)` runs the command for its effect and stores nothing. Every command commits its
    // result here, so this covers all of them.
    if key == crate::common::DISCARD {
        return Ok(());
    }
    let parent = {
        let st = state.lock().await;
        if st.scope_write_keys.contains(key) {
            st.scope_parent.clone()
        } else {
            None
        }
    };
    if let Some(parent) = parent {
        set_state_insert(parent, key, value).await?;
        let mut st = state.lock().await;
        st.inserts_mut().remove(key);
        return Ok(());
    }
    // Take the forward before releasing the lock, but commit after: the caller's state is locked
    // there, and holding both would invert the lock order every scope already uses.
    let forward = {
        let mut st = state.lock().await;
        set_interpdata(st.inserts_mut(), key, value.clone());
        match key {
            crate::common::RETURN_KEY => st.result_forward.clone(),
            _ => None,
        }
    };
    if let Some((caller, target)) = forward {
        target.commit(caller, value).await?;
    }
    Ok(())
}

#[async_recursion(?Send)]
async fn delete_state_insert(state: Arc<Mutex<State>>, key: &str) {
    let parent = {
        let st = state.lock().await;
        if st.scope_write_keys.contains(key) {
            st.scope_parent.clone()
        } else {
            None
        }
    };
    if let Some(parent) = parent {
        delete_state_insert(parent, key).await;
        let mut st = state.lock().await;
        st.inserts_mut().remove(key);
    } else {
        let mut st = state.lock().await;
        delete_interpdata(st.inserts_mut(), key);
    }
}

#[async_recursion(?Send)]
async fn set_state_output(state: Arc<Mutex<State>>, text: String, display: String) {
    let parent = {
        let mut st = state.lock().await;
        st.set_output(text.clone());
        st.display_output = display.clone();
        st.scope_parent.clone()
    };
    if let Some(parent) = parent {
        set_state_output(parent, text, display).await;
    }
}

/// Appends to the transcript. `stored` is the placeholder form kept in `output` (save/agent); `display`
/// is the live-terminal form kept in `display_output` (images as escapes). They are equal except for
/// image rendering, and equal outright off a graphics terminal.
#[async_recursion(?Send)]
async fn append_state_output(state: Arc<Mutex<State>>, stored: &str, display: &str) {
    let parent = {
        let mut st = state.lock().await;
        let mut output = st.get_output();
        output.push_str(stored);
        st.set_output(output);
        st.display_output.push_str(display);
        st.scope_parent.clone()
    };
    if let Some(parent) = parent {
        append_state_output(parent, stored, display).await;
    }
}

/// `left < prompt` with a `left` whose kind only shows at run time: a list asks for a choice among
/// its elements, text asks for a line prefilled with it.
async fn resolve_input_task(
    state: Arc<Mutex<State>>,
    mut task: Task,
    exec: &ExecCtx,
    token: &CancellationToken,
    runtime_label: &str,
) -> Result<Task> {
    let raw = task.remove("left").unwrap_or(Value::Null);
    let expanded = expand_function_interpolations(state.clone(), raw, exec.clone(), token.child_token(), runtime_label.to_string()).await?;
    let inserts = snapshot_inserts(state).await;
    let left = recursive_interpolate(&inserts, expanded, &exec.ctx, true)?;
    let prompt = task.remove("prompt").unwrap_or(Value::Null);
    let (cmd, fields) = match left {
        list @ Value::Array(_) => ("user_choice", [("list", list), ("description", prompt)]),
        Value::String(text) => ("user_input", [("default", Value::String(text)), ("prompt", prompt)]),
        other => {
            return Err(anyhow!(
                "the left of '<' is {}, but a list (to choose from) or text (to prefill) belongs there",
                crate::common::with_article(type_name_of(&other))
            ));
        }
    };
    task.insert("cmd".to_string(), Value::String(cmd.to_string()));
    for (key, value) in fields {
        task.insert(key.to_string(), value);
    }
    Ok(task)
}

/// Evaluates the calls in a pattern (`|f()`); what each produces matches literally.
#[async_recursion(?Send)]
async fn expand_pattern_calls(
    state: Arc<Mutex<State>>,
    pattern: Value,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: String,
) -> Result<Value> {
    Ok(match pattern {
        Value::Object(obj) if obj.get("__expr").and_then(Value::as_bool) == Some(true) => {
            let value = expand_function_interpolations(state, Value::Object(obj), exec, token, runtime_label).await?;
            crate::interp::escape_pattern_value(value)
        }
        Value::Object(obj) => {
            let mut out = Map::new();
            for (k, v) in obj {
                let v = expand_pattern_calls(state.clone(), v, exec.clone(), token.child_token(), runtime_label.clone()).await?;
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for v in items {
                out.push(expand_pattern_calls(state.clone(), v, exec.clone(), token.child_token(), runtime_label.clone()).await?);
            }
            Value::Array(out)
        }
        other => other,
    })
}

#[async_recursion(?Send)]
async fn expand_function_interpolations(
    state: Arc<Mutex<State>>,
    value: Value,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: String,
) -> Result<Value> {
    match value {
        Value::String(s) => {
            let expanded = expand_function_interpolations_in_string(
                state,
                &s,
                exec,
                token,
                runtime_label,
            )
            .await?;
            Ok(Value::String(expanded))
        }
        Value::Array(arr) => {
            let mut out = Vec::new();
            for value in arr {
                out.push(
                    expand_function_interpolations(
                        state.clone(),
                        value,
                        exec.clone(),
                        token.child_token(),
                        runtime_label.clone(),
                    )
                    .await?,
                );
            }
            Ok(Value::Array(out))
        }
        Value::Object(mut obj) => {
            // An expression sitting in value position (`( show = {blind} @(…) )`, `print(text =
            // list_join(…))`). It is the same task it would be as a statement, so run it into a
            // temp and hand back what it produced. Its own arguments are expanded and interpolated
            // by that run, exactly as they would be for the statement form.
            if obj.remove("__expr").and_then(|v| v.as_bool()) == Some(true) {
                // A block's `return(…)` writes the key it names; any other command gets a temp.
                let temp = match obj.get("returns").and_then(Value::as_str) {
                    Some(key) => key.to_string(),
                    None => {
                        let temp = format!("{}expr_{}", crate::common::GENERATED_MARK, random::<u64>());
                        obj.insert("output_name".to_string(), Value::String(temp.clone()));
                        temp
                    }
                };
                let label = format!("{runtime_label}/expr");
                if let TaskOutcome::Goto(label) = execute_task(state.clone(), obj, exec, token.child_token(), label).await? {
                    return Err(anyhow!("goto({label}): no label '{label}' in this block"));
                }
                let mut st = state.lock().await;
                // The analyzer proves every embedded expression produces a value; one that did not
                // is an engine bug, reported rather than passed on as nothing.
                let Some(value) = st.inserts().get(&temp).cloned() else {
                    return Err(anyhow!("an expression in value position produced no value"));
                };
                delete_interpdata(st.inserts_mut(), &temp);
                return Ok(value);
            }
            if obj.get("cmd").and_then(Value::as_str).is_some_and(|cmd| {
                matches!(
                    cmd,
                    "proc"
                        | "parallel_wait"
                        | "parallel_race"
                        | "parallel_one_sided"
                        | "declared_proc"
                )
            }) {
                let keys = obj.keys().cloned().collect::<Vec<_>>();
                for key in keys {
                    if key == "tasks" {
                        continue;
                    }
                    if let Some(child) = obj.remove(&key) {
                        let expanded = expand_function_interpolations(
                            state.clone(),
                            child,
                            exec.clone(),
                            token.child_token(),
                            runtime_label.clone(),
                        )
                        .await?;
                        obj.insert(key, expanded);
                    }
                }
                return Ok(Value::Object(obj));
            }
            // A match's cases and a replace's rules: only their patterns are evaluated here. A branch
            // runs, and a rule's value is produced, only if its pattern matches, with the captures
            // bound, so they are evaluated then.
            if matches!(obj.get("cmd").and_then(Value::as_str), Some("match" | "replace")) {
                for key in ["cases", "maps"] {
                    let Some(Value::Array(entries)) = obj.remove(key) else { continue };
                    let mut out = Vec::with_capacity(entries.len());
                    for entry in entries {
                        let Value::Object(mut entry) = entry else {
                            out.push(entry);
                            continue;
                        };
                        if let Some(pattern) = entry.remove("pattern") {
                            let pattern = expand_pattern_calls(
                                state.clone(),
                                pattern,
                                exec.clone(),
                                token.child_token(),
                                runtime_label.clone(),
                            )
                            .await?;
                            entry.insert("pattern".to_string(), pattern);
                        }
                        out.push(Value::Object(entry));
                    }
                    obj.insert(key.to_string(), Value::Array(out));
                }
                let keys: Vec<String> = obj.keys().filter(|k| !matches!(k.as_str(), "cases" | "maps")).cloned().collect();
                for key in keys {
                    if let Some(child) = obj.remove(&key) {
                        let expanded = expand_function_interpolations(
                            state.clone(),
                            child,
                            exec.clone(),
                            token.child_token(),
                            runtime_label.clone(),
                        )
                        .await?;
                        obj.insert(key, expanded);
                    }
                }
                return Ok(Value::Object(obj));
            }

            let entries = obj.into_iter().collect::<Vec<_>>();
            let mut out = Map::new();
            for (key, value) in entries {
                let expanded_key = expand_function_interpolations_in_string(
                    state.clone(),
                    &key,
                    exec.clone(),
                    token.child_token(),
                    runtime_label.clone(),
                )
                .await?;
                let expanded_value = expand_function_interpolations(
                    state.clone(),
                    value,
                    exec.clone(),
                    token.child_token(),
                    runtime_label.clone(),
                )
                .await?;
                out.insert(expanded_key, expanded_value);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other),
    }
}

async fn expand_function_interpolations_in_string(
    state: Arc<Mutex<State>>,
    text: &str,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: String,
) -> Result<String> {
    let ExecCtx { functions, .. } = exec.clone();
    let mut out = String::new();
    let mut cursor = 0;
    while let Some(rel_start) = text[cursor..].find('{') {
        let start = cursor + rel_start;
        out.push_str(&text[cursor..start]);
        let Some((end, inner)) = find_interpolation_call_end(text, start) else {
            out.push('{');
            cursor = start + 1;
            continue;
        };
        let parsed = parse_function_interpolation(inner);
        let Ok((name, args)) = parsed else {
            out.push_str(&text[start..=end]);
            cursor = end + 1;
            continue;
        };
        if !functions.contains_key(&name) {
            out.push_str(&text[start..=end]);
            cursor = end + 1;
            continue;
        }
        let temp_name = format!("{}fn_interp_{}", crate::common::GENERATED_MARK, random::<u64>());
        let mut task = Map::new();
        task.insert(
            "cmd".to_string(),
            Value::String("call_function".to_string()),
        );
        task.insert("line".to_string(), Value::Number(0.into()));
        task.insert("function_name".to_string(), Value::String(name.clone()));
        task.insert("args".to_string(), Value::Object(args));
        task.insert("output_name".to_string(), Value::String(temp_name.clone()));
        execute_function_call(
            state.clone(),
            task,
            exec.clone(),
            token.child_token(),
            format!("{runtime_label}/{name}"),
        )
        .await?;
        let value = {
            let mut st = state.lock().await;
            let value = st
                .inserts()
                .get(&temp_name)
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            delete_interpdata(st.inserts_mut(), &temp_name);
            value
        };
        out.push_str(&render_embedded(&value, inner)?);
        cursor = end + 1;
    }
    out.push_str(&text[cursor..]);
    Ok(out)
}

fn find_interpolation_call_end(text: &str, start: usize) -> Option<(usize, &str)> {
    let mut depth = 0_i64;
    let mut quote = None;
    let mut escaped = false;
    let mut saw_open_paren = false;
    let mut chars = text[start + 1..].char_indices();
    for (offset, ch) in &mut chars {
        let idx = start + 1 + offset;
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '(' => {
                saw_open_paren = true;
                depth += 1;
            }
            ')' => depth -= 1,
            '}' if depth == 0 && saw_open_paren => {
                return Some((idx, &text[start + 1..idx]));
            }
            '}' => return None,
            _ => {}
        }
        if depth < 0 {
            return None;
        }
    }
    None
}

#[async_recursion(?Send)]
async fn execute_proc(
    state: Arc<Mutex<State>>,
    task: Task,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: String,
) -> Result<TaskOutcome> {
    let tasks = as_task_array(&task, "tasks")?;
    let scoped = task.get("scoped").and_then(Value::as_bool).unwrap_or(false);
    let looping = task.get("loop").and_then(Value::as_bool).unwrap_or(false);
    let atom = task.get("atom").and_then(Value::as_bool).unwrap_or(false);
    let read_keys = as_string_array(&task, "read_keys").unwrap_or_default();
    let write_keys = as_string_array(&task, "write_keys").unwrap_or_default();

    if !scoped {
        loop {
            if token.is_cancelled() {
                return Err(anyhow!("cancelled"));
            }
            let sub_index_label = join_label(&runtime_label, "proc");
            let outcome = execute_subtasks(
                &tasks,
                state.clone(),
                exec.clone(),
                token.child_token(),
                runtime_label.clone(),
                &sub_index_label,
            )
            .await?;
            state.lock().await.data.remove(&sub_index_label);
            // A goto the body did not own breaks the loop and unwinds to the enclosing scope.
            if let TaskOutcome::Goto(target) = outcome {
                return Ok(TaskOutcome::Goto(target));
            }
            if !looping {
                break;
            }
        }
        return Ok(TaskOutcome::None);
    }

    loop {
        if token.is_cancelled() {
            return Err(anyhow!("cancelled"));
        }
        let local_state =
            scoped_state_from_parent(state.clone(), &read_keys, &write_keys, !atom).await;
        let sub_index_label = join_label(&runtime_label, "proc");
        // The body's in-progress position must survive a cancel/halt that unwinds out of here so a
        // resume continues mid-body instead of restarting it. That position is not a single cursor:
        // the proc's own `…/proc` cursor plus every cursor of the nested constructs inside the body
        // (`proc`/`match`/`parallel`/…), all of which live under the `order_index/{label}/`
        // subtree. The local state is ephemeral (rebuilt on every entry), so the whole subtree is
        // mirrored through the shared parent state: restore it on entry, persist it on interrupt,
        // and clear it once the body completes. Mirroring only `…/proc` (the old behavior) lost the
        // nested cursors, so a resume re-ran already-finished nested tasks. (Non-scoped procs get
        // this for free — their cursors already live in the shared state.)
        let subtree_prefix = format!("{runtime_label}/");
        // The interrupted body's local *inserts* must survive too, not just its cursors. A resume
        // continues mid-body past sub-tasks that already ran, and those may have written values only
        // this ephemeral scope holds — including the synthetic `{f(...)}` call temps (`__call_…`) a
        // statement's prelude assigns for the statement that follows it. Rebuilding inserts from the
        // parent on re-entry would drop them, so the resumed consumer of `{__call_…}` would see it
        // undefined. So the whole local insert map is stashed alongside the cursor subtree.
        let inserts_stash_label = format!(
            "{}{}",
            crate::common::GENERATED_MARK,
            join_label("scope_inserts", &runtime_label)
        );
        {
            let (cursors, stashed_inserts) = {
                let mut parent = state.lock().await;
                let cursors: Vec<(String, Value)> = parent
                    .data
                    .iter()
                    .filter(|(k, _)| k.starts_with(&subtree_prefix))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let stashed = parent
                    .data
                    .remove(&inserts_stash_label)
                    .and_then(|v| v.as_object().cloned());
                (cursors, stashed)
            };
            let mut local = local_state.lock().await;
            for (k, v) in cursors {
                local.data.insert(k, v);
            }
            // Restore the exact local inserts captured at the interrupt (temps included), replacing
            // the fresh parent-derived seed.
            if let Some(stashed) = stashed_inserts {
                *local.inserts_mut() = stashed;
            }
        }
        let run_result = execute_subtasks(
            &tasks,
            local_state.clone(),
            exec.clone(),
            token.child_token(),
            runtime_label.clone(),
            &sub_index_label,
        )
        .await;
        // Lift the body's cursor subtree back out of the ephemeral local state, and (only if the body
        // was interrupted) snapshot its local inserts so a later resume can restore them.
        let (positions, local_inserts) = {
            let mut local = local_state.lock().await;
            let keys: Vec<String> = local
                .data
                .keys()
                .filter(|k| k.starts_with(&subtree_prefix))
                .cloned()
                .collect();
            let positions: Vec<(String, Value)> = keys
                .into_iter()
                .filter_map(|k| local.data.remove(&k).map(|v| (k, v)))
                .collect();
            let inserts = run_result
                .is_err()
                .then(|| Value::Object(local.inserts().clone()));
            (positions, inserts)
        };
        {
            let mut parent = state.lock().await;
            // Drop the parent's stale copy of this scope's resume data first, regardless of outcome.
            let stale: Vec<String> = parent
                .data
                .keys()
                .filter(|k| k.starts_with(&subtree_prefix))
                .cloned()
                .collect();
            for k in stale {
                parent.data.remove(&k);
            }
            parent.data.remove(&inserts_stash_label);
            // Interrupted (cancel / agent-input halt): remember where every scope in the body was AND
            // the local inserts it held, so the resume continues transparently. Completed an
            // iteration: leave it all cleared so the next one (or a re-entry) starts fresh.
            if run_result.is_err() {
                for (k, v) in positions {
                    parent.data.insert(k, v);
                }
                if let Some(inserts) = local_inserts {
                    parent.data.insert(inserts_stash_label.clone(), inserts);
                }
            }
        }
        let outcome = run_result?;
        if atom {
            commit_scoped_state(state.clone(), local_state, &write_keys).await?;
        }
        if let TaskOutcome::Goto(target) = outcome {
            return Ok(TaskOutcome::Goto(target));
        }
        if !looping {
            break;
        }
    }
    Ok(TaskOutcome::None)
}

#[async_recursion(?Send)]
async fn execute_function_call(
    state: Arc<Mutex<State>>,
    task: Task,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: String,
) -> Result<()> {
    let ExecCtx { functions, ctx, .. } = exec.clone();
    let name = as_string(&task, "function_name")?;
    let target = OutputTarget::from_task(&task)?;
    let def = functions
        .get(&name)
        .cloned()
        .ok_or_else(|| anyhow!("Unknown function '{name}'"))?;
    let args = task
        .get("args")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let parent_inserts = snapshot_inserts(state.clone()).await;
    let mut local_inserts = Map::new();
    for param in &def.params {
        let raw = args
            .get(&param.name)
            .cloned()
            .or_else(|| param.default.clone())
            .ok_or_else(|| anyhow!("Function '{name}' missing argument '{}'", param.name))?;
        let value = resolve_function_arg(raw, &parent_inserts, &ctx)?;
        set_interpdata(&mut local_inserts, &param.name, value);
    }
    for key in args.keys() {
        if !def.params.iter().any(|p| p.name == *key) {
            return Err(anyhow!("Function '{name}' got unknown argument '{key}'"));
        }
    }

    let mut data = Map::new();
    data.insert("inserts".to_string(), Value::Object(local_inserts));
    // Seed the function's transcript from the caller's: `output` (placeholders) for the constructor,
    // then the `display_output` escape mirror separately — `from_data` derives the mirror from
    // `output`, so without this the mirror would start as placeholders and the commit below would
    // write those back, turning every image printed before this call into an `[image: …]` placeholder
    // (visible the moment the menu repaints from the mirror).
    let (parent_output, parent_display) = {
        let st = state.lock().await;
        (st.get_output(), st.get_display_output())
    };
    data.insert("output".to_string(), Value::String(parent_output));
    let mut local = State::from_data(data);
    local.display_output = parent_display;
    // Calling `return` is not a one-time hand-off at the end of the call: it writes to whatever
    // the call was assigned to, every time. A non-atomic function can therefore report progress by
    // calling `return` as it goes, and an atomic one — whose scope releases its return value only when
    // the body finishes — commits once, exactly as before.
    local.result_forward = Some((state.clone(), target.clone()));
    let local_state = Arc::new(Mutex::new(local));
    let result = execute_task(
        local_state.clone(),
        def.body,
        exec,
        token,
        format!("{runtime_label}/{name}"),
    )
    .await;
    result?;

    let local = local_state.lock().await;
    let result_value = local
        .inserts()
        .get(crate::common::RETURN_KEY)
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let output = local.get_output();
    let display = local.get_display_output();
    drop(local);
    set_state_output(state.clone(), output, display).await;
    // The forward has already committed every `result =` the body made; committing the last one
    // again writes the same value. It is also what binds a function that never called `return`.
    target.commit(state, result_value).await
}

async fn scoped_state_from_parent(
    parent: Arc<Mutex<State>>,
    read_keys: &[String],
    write_keys: &[String],
    linked: bool,
) -> Arc<Mutex<State>> {
    let parent_inserts = snapshot_inserts(parent.clone()).await;
    let mut local_inserts = Map::new();
    if !linked {
        for key in read_keys.iter().chain(write_keys.iter()) {
            if let Some(value) = parent_inserts.get(key) {
                local_inserts.insert(key.clone(), value.clone());
            }
        }
    }
    let mut data = Map::new();
    data.insert("inserts".to_string(), Value::Object(local_inserts));
    let (output, display) = {
        let parent_guard = parent.lock().await;
        (parent_guard.get_output(), parent_guard.get_display_output())
    };
    data.insert("output".to_string(), Value::String(output));
    let mut state = if linked {
        State::scoped(
            data,
            parent,
            read_keys.iter().cloned().collect(),
            write_keys.iter().cloned().collect(),
        )
    } else {
        State::from_data(data)
    };
    // Seed the child's live mirror from the parent's (the constructor only saw the placeholder
    // `output`), so a print inside the scope appends to the full image-bearing transcript.
    state.display_output = display;
    Arc::new(Mutex::new(state))
}

async fn commit_scoped_state(
    parent: Arc<Mutex<State>>,
    local: Arc<Mutex<State>>,
    write_keys: &[String],
) -> Result<()> {
    let local = local.lock().await;
    let local_inserts = local.inserts().clone();
    let output = local.get_output();
    let display = local.get_display_output();
    drop(local);

    set_state_output(parent.clone(), output, display).await;
    for key in write_keys {
        let value = local_inserts
            .get(key)
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        set_state_insert(parent.clone(), key, value).await?;
    }
    Ok(())
}

fn resolve_function_arg(
    raw: Value,
    parent_inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Result<Value> {
    // A bare or quoted argument is a literal string; only `{name}` reads an insert.
    // `foo = bar` passes the string "bar"; `foo = {bar}` passes the value under `bar`.
    recursive_interpolate(parent_inserts, raw, ctx, true)
}

async fn execute_subtasks(
    tasks: &[Task],
    state: Arc<Mutex<State>>,
    exec: ExecCtx,
    token: CancellationToken,
    runtime_label: String,
    sub_index_label: &str,
) -> Result<TaskOutcome> {
    let mut sub_index = {
        let st = state.lock().await;
        cursor_index(tasks, st.data.get(sub_index_label))
    };
    while sub_index >= 1 && sub_index <= tasks.len() as i64 {
        if token.is_cancelled() {
            return Err(anyhow!("cancelled"));
        }
        let subtask = tasks
            .get((sub_index - 1) as usize)
            .cloned()
            .ok_or_else(|| anyhow!("Subtask index out of bounds"))?;
        let child_label = join_label(
            &runtime_label,
            &child_segment(tasks, (sub_index - 1) as usize),
        );
        let result = execute_task(
            state.clone(),
            subtask,
            exec.clone(),
            token.child_token(),
            child_label,
        )
        .await?;
        match result {
            TaskOutcome::None => sub_index += 1,
            TaskOutcome::Goto(target) => {
                // A goto resolves in the nearest enclosing list that declares the label. If this
                // list owns it, jump; otherwise hand the goto back to the caller so it keeps
                // unwinding outward (cancelling `|` siblings, waiting for `&` siblings) until the
                // owning scope is reached. The analyzer guarantees some enclosing scope owns it.
                if list_has_label(tasks, &target) {
                    let idx = find_label_index(tasks, &target)?;
                    sub_index = idx as i64 + 2;
                } else {
                    return Ok(TaskOutcome::Goto(target));
                }
            }
        }
        set_cursor(&state, sub_index_label, tasks, sub_index).await;
    }
    Ok(TaskOutcome::None)
}

/// A save slot's fields in reading order: what it is, what the program knows, what it printed,
/// where it is, then the scope cursors. The remainder is sorted so re-saving unchanged state
/// produces identical text.
fn slot_object(data: &Map<String, Value>, label: &str) -> Map<String, Value> {
    let mut slot = Map::new();
    slot.insert("label".to_string(), Value::String(label.to_string()));
    for key in ["inserts", "output", "order_index"] {
        if let Some(value) = data.get(key) {
            slot.insert(key.to_string(), value.clone());
        }
    }
    let mut rest: Vec<&String> = data
        .keys()
        .filter(|k| !slot.contains_key(k.as_str()))
        .collect();
    rest.sort();
    for key in rest {
        slot.insert(key.clone(), data[key].clone());
    }
    crate::save::map_slot_keys(&slot, crate::save::inline_key)
}

/// Removes a scope's own cursor and every cursor beneath it. Matching is by whole path segment: a
/// bare `starts_with` would let `…/proc 1` take `…/proc 10` with it.
async fn clear_order_indices(state: Arc<Mutex<State>>, path: &str) {
    let mut st = state.lock().await;
    let descendants = format!("{path}/");
    let keys: Vec<String> = st
        .data
        .keys()
        .filter(|k| k.as_str() == path || k.starts_with(&descendants))
        .cloned()
        .collect();
    for k in keys {
        st.data.remove(&k);
    }
}

async fn await_with_cancel<T, F>(token: &CancellationToken, fut: F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    tokio::select! {
        res = fut => res,
        _ = token.cancelled() => {
            // Don't touch the UI here: dropping `fut` (a `user_input`/`user_choice`) trips its own
            // drop guard, which cancels exactly that widget. Clearing globally would wrongly tear
            // down a sibling prompt stacked above/below it.
            Err(anyhow!("cancelled"))
        }
    }
}

/// Parses a numeric command argument that may arrive as a JSON number or a numeric string
/// (the engine stores most scalars as strings).
fn num_arg(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Renders a process exit status as a decimal string. A signal-terminated process reports
/// `128 + signo`, matching shell conventions; an unknown status is `-1`.
fn exit_code_string(status: &std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return code.to_string();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return (128 + sig).to_string();
        }
    }
    "-1".to_string()
}

/// Lossily decodes captured output and caps it at `max` bytes (on a char boundary), flagging
/// truncation so a runaway command cannot exhaust memory through an insert.
fn truncate_output(bytes: &[u8], max: usize) -> String {
    let s = String::from_utf8_lossy(bytes);
    if s.len() <= max {
        return s.into_owned();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push_str("\n[shell: output truncated]");
    out
}

/// Runs `command` through the host shell (`sh -c` / `cmd /C`), bounded by `timeout_secs` and
/// `max_output` bytes per stream. Returns an object `(exit_code, stdout, stderr)` of strings so
/// callers handle failure by destructuring/`match` rather than error propagation. There is no
/// sandbox: the command
/// runs with the engine's privileges. Cancellation (menu/abort) and timeout both kill the child
/// (`kill_on_drop`).
async fn run_shell(
    command: &str,
    stdin_data: &str,
    cwd: Option<&str>,
    program_dir: &Path,
    timeout_secs: f64,
    max_output: usize,
    token: &CancellationToken,
) -> Result<Value> {
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let mut cmd = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(command);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    // An empty path here would make `spawn` try to `chdir("")` and fail with ENOENT, so treat an
    // empty `cwd` (or `program_dir`) as the current directory.
    let workdir = cwd
        .filter(|c| !c.is_empty())
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| program_dir.to_path_buf());
    let workdir = if workdir.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        workdir
    };
    cmd.current_dir(&workdir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    // Run the command as the leader of its own process group. An interrupt, menu-open, or timeout
    // then SIGKILLs the whole group — the `sh` wrapper *and* every descendant — so long children
    // like `pip install` die with it instead of being orphaned to init. (`kill_on_drop` above only
    // reaches the direct child.)
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| anyhow!("shell: failed to spawn command: {e}"))?;

    // The leader's PID is the PGID; capture it before `child` is moved into `wait_with_output`.
    #[cfg(unix)]
    let pgid = child.id().map(|id| id as i32);

    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(stdin_data.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let dur = Duration::from_millis((timeout_secs * 1000.0) as u64);
    let outcome = tokio::select! {
        // Interrupt, menu-open, or race-loss: cancel tears down the whole tree, then aborts.
        _ = token.cancelled() => {
            #[cfg(unix)]
            kill_process_group(pgid);
            return Err(anyhow!("cancelled"));
        }
        res = tokio::time::timeout(dur, child.wait_with_output()) => res,
    };

    let result = match outcome {
        Ok(Ok(output)) => (
            exit_code_string(&output.status),
            truncate_output(&output.stdout, max_output),
            truncate_output(&output.stderr, max_output),
        ),
        Ok(Err(e)) => ("127".to_string(), String::new(), format!("shell: {e}")),
        // A timeout tears down the same whole tree, but — unlike a cancel — is a normal result: the
        // program gets a 124 shell object to branch on rather than an aborted task.
        Err(_elapsed) => {
            #[cfg(unix)]
            kill_process_group(pgid);
            (
                "124".to_string(),
                String::new(),
                format!("shell: command timed out after {timeout_secs}s"),
            )
        }
    };
    let mut obj = Map::new();
    obj.insert("exit_code".to_string(), Value::String(result.0));
    obj.insert("stdout".to_string(), Value::String(result.1));
    obj.insert("stderr".to_string(), Value::String(result.2));
    Ok(Value::Object(obj))
}

/// SIGKILLs an entire process group — the shell plus all its descendants. `pgid` is the group
/// leader's PID; `killpg` reaches every member, so children like a `pip install` die with the
/// shell instead of being orphaned to init. Used on cancel (interrupt/menu/race) and on timeout.
#[cfg(unix)]
fn kill_process_group(pgid: Option<i32>) {
    if let Some(pgid) = pgid {
        let _ = nix::sys::signal::killpg(
            nix::unistd::Pid::from_raw(pgid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }
}

/// Loads a resource named by `uri` (a local path, `file://`, or `http(s)://`).
///
/// Text-class resources are read/fetched eagerly and returned as a plain string (brace-escaped
/// so file content is never re-interpolated). Media/binary resources become a lazy blob `Ref`
/// that is never read here — a local blob keeps its absolute path, a remote blob keeps its URL
/// (the model provider fetches it). Only *remote text* triggers a network request.
/// Builds a self-contained blob value: the bytes inline as base64, with `uri` kept only as an
/// origin label. This is `open`'s eager form — using or saving the blob never re-reads the source,
/// so a moved/deleted file (or a dead URL) can no longer make a later `chat`/`print` fail.
fn embedded_blob(uri: &str, mime: Option<String>, bytes: &[u8]) -> Value {
    use base64::Engine;
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    crate::blob::Ref::embedded(uri, mime, data).to_value()
}

/// Fetches a remote URL's raw bytes, or an `Error: …` value on a network/read failure.
/// Wraps freshly-read bytes as the right `Value`, deciding the type from the *content*, not the file
/// name. An explicit `mime=` override wins. Otherwise: content that is valid UTF-8 with no NUL byte
/// is text (returned as a brace-escaped string); anything else is binary, and its concrete type is
/// read from its magic bytes (never the extension), falling back to an opaque blob. This is what
/// stops a mislabeled file — e.g. an HTML page named `foo.png` — from being embedded as a broken
/// image and crashing a later `chat`/`print`.
fn bytes_to_value(uri: &str, mime_override: Option<String>, bytes: Vec<u8>) -> Value {
    if let Some(mime) = mime_override {
        return if crate::blob::classify_mime(&mime) == crate::blob::MimeClass::Text {
            // Decode leniently so a wrong text override cannot crash the program.
            recursive_escape(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
        } else {
            embedded_blob(uri, Some(mime), &bytes)
        };
    }
    // A NUL byte is the classic binary marker even though it is technically valid UTF-8, so exclude
    // it before treating the content as text.
    if !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok() {
        // Safe: just validated as UTF-8.
        return recursive_escape(Value::String(String::from_utf8(bytes).unwrap()));
    }
    let mime = crate::blob::sniff_mime(&bytes).unwrap_or_else(|| "application/octet-stream".into());
    embedded_blob(uri, Some(mime), &bytes)
}

async fn open_resource(
    uri: &str,
    mime_override: Option<String>,
    ctx: &ProgramLoadContext,
) -> Result<Value> {
    // I/O failures below are *expected* runtime conditions (missing file, host down, read error):
    // they resolve to an `Error: …` string the program can branch on, never a crash. Bad arguments
    // (a missing `uri`) are still rejected before we get here.
    if crate::blob::is_remote_uri(uri) {
        // Fetch once and decide the type from the server's Content-Type and the body's magic bytes —
        // never the URL's extension. An explicit `mime=` still wins over both.
        let resp = match reqwest::get(uri).await {
            Ok(resp) => resp,
            Err(e) => return Ok(runtime_failure(format!("failed to fetch '{uri}': {e}"))),
        };
        let header_mime = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_string());
        let declared = mime_override.clone().or(header_mime);
        if declared.as_deref().map(crate::blob::classify_mime)
            == Some(crate::blob::MimeClass::Text)
        {
            return Ok(match resp.text().await {
                Ok(body) => recursive_escape(Value::String(body)),
                Err(e) => runtime_failure(format!("failed to read '{uri}': {e}")),
            });
        }
        return Ok(match resp.bytes().await {
            Ok(bytes) => bytes_to_value(uri, declared, bytes.to_vec()),
            Err(e) => runtime_failure(format!("failed to read '{uri}': {e}")),
        });
    }

    let path_str = uri.strip_prefix("file://").unwrap_or(uri);
    let path = resolve_path(ctx, path_str);
    if !path.exists() {
        return Ok(runtime_failure(format!("file not found: '{}'", path.display())));
    }
    // Read the bytes and let the content decide: a real binary signature makes a blob, valid UTF-8
    // makes a string. The `.png`/`.txt`/… on the name is not trusted for this.
    match fs::read(&path) {
        Ok(bytes) => Ok(bytes_to_value(&path.to_string_lossy(), mime_override, bytes)),
        Err(e) => Ok(runtime_failure(format!("cannot read '{}': {e}", path.display()))),
    }
}

/// Renders a single blob value for display. An image blob becomes an inline kitty graphics
/// escape (sized by its `@`-modifier width) when `graphics` is set and the image is local;
/// otherwise — remote images, non-image blobs, or terminals without graphics support — it falls
/// back to a `[image: …]` / `[file: …]` text placeholder so output is always legible.
/// Renders a blob, returning the display string and the number of blank rows the caller must
/// reserve at the end of the current line for an *inline* image's overhang (0 for a block image,
/// which reserves its own rows, and 0 for placeholders).
/// Fetches the bytes at a URL synchronously from within the async runtime, for rendering a remote
/// image to the terminal — kitty can't fetch a URL itself, so we download and transmit the bytes.
/// Bounded by a timeout; returns `None` on any failure. Only reached on a graphics terminal, which
/// is always inside the (multi-threaded) runtime, so `block_in_place` is safe.
fn fetch_url_bytes(url: &str) -> Option<Vec<u8>> {
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            let fetch = async {
                let resp = reqwest::get(url).await.ok()?;
                Some(resp.bytes().await.ok()?.to_vec())
            };
            tokio::time::timeout(Duration::from_secs(10), fetch)
                .await
                .ok()
                .flatten()
        })
    })
}

/// Renders a blob for display, returning `(display, is_image_grid)`. `is_image_grid` is true only
/// when the blob became a real kitty placeholder grid (which owns whole transcript lines and so must
/// start on its own line); a `[image: …]`/`[file: …]` text placeholder flows inline like any text.
fn render_blob_display(r: &crate::blob::Ref, graphics: bool) -> (String, bool) {
    let is_img = r.class() == crate::blob::MimeClass::Image;
    if graphics && is_img {
        // An eager blob carries its bytes inline; otherwise read a local file / fetch a remote URL.
        let bytes = if let Some(data) = &r.data {
            use base64::Engine;
            base64::engine::general_purpose::STANDARD.decode(data).ok()
        } else if r.is_remote() {
            fetch_url_bytes(&r.uri)
        } else {
            fs::read(&r.uri).ok()
        };
        if let Some(bytes) = bytes {
            if let Ok(esc) = crate::image_render::render_image(&bytes, r.width.as_deref()) {
                return (esc, true);
            }
        }
    }
    let kind = if is_img { "image" } else { "file" };
    (format!("[{kind}: {}]", r.uri), false)
}

/// Find a blob carrying its bytes inline whose origin uri equals `uri`, searching the inserts
/// recursively (blobs can sit inside lists/objects). Lets a re-rendered transcript recover an
/// image whose source file was since deleted, since `open` keeps the bytes in the value.
fn find_embedded_ref(value: &Value, uri: &str) -> Option<crate::blob::Ref> {
    if let Some(r) = crate::blob::Ref::from_value(value) {
        return (r.uri == uri && r.data.is_some()).then_some(r);
    }
    match value {
        Value::Array(items) => items.iter().find_map(|v| find_embedded_ref(v, uri)),
        Value::Object(map) => map.values().find_map(|v| find_embedded_ref(v, uri)),
        _ => None,
    }
}

/// Rebuild the live-display transcript from the stored one. Stored `output` keeps `[image: uri]`
/// placeholders (small + legible for save state); the kitty-escape `display_output` mirror is not
/// serialized, so on load it must be reconstructed: re-render each image placeholder into an inline
/// graphics escape, preferring bytes embedded in the loaded inserts (so a since-deleted source still
/// shows) and otherwise reading the uri. `[file: …]` placeholders and all text pass through. Returns
/// the stored string unchanged when the terminal has no graphics support (placeholders are the
/// canonical form there).
fn rerender_display_output(stored: &str, inserts: &Map<String, Value>, graphics: bool) -> String {
    if !graphics {
        return stored.to_string();
    }
    const TAG: &str = "[image: ";
    let mut out = String::new();
    let mut rest = stored;
    while let Some(pos) = rest.find(TAG) {
        let after = &rest[pos + TAG.len()..];
        let Some(end) = after.find(']') else { break };
        let uri = &after[..end];
        out.push_str(&rest[..pos]);
        let r = inserts
            .values()
            .find_map(|v| find_embedded_ref(v, uri))
            .unwrap_or_else(|| crate::blob::Ref::new(uri, None));
        let (esc, is_grid) = render_blob_display(&r, true);
        // A placeholder grid must start at column 0 (see `parts_display_string`).
        if is_grid && !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&esc);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Renders interpolated display parts to a single string. Text parts are brace-unescaped (as
/// `print` always did); a blob renders via [`render_blob_display`] — an image becomes a placeholder
/// grid on its own lines, everything else flows inline as text. Pass `graphics = false` for the
/// placeholder-only form used for saved output and the agent-mode payload.
fn parts_display_string(parts: &[Value], graphics: bool) -> String {
    let mut out = String::new();
    for part in parts {
        if let Some(r) = crate::blob::Ref::from_value(part) {
            let (esc, is_grid) = render_blob_display(&r, graphics);
            // A placeholder grid owns whole cell rows, so it must begin at column 0 — break the
            // current line first if text precedes it. The grid itself ends with a newline, so the
            // following text resumes below it. A text placeholder just flows inline.
            if is_grid && !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&esc);
        } else if let Some(s) = part.as_str() {
            let text = s
                .replace(&format!("{ESCAPE}{INSERT_START}"), &INSERT_START.to_string())
                .replace(&format!("{ESCAPE}{INSERT_STOP}"), &INSERT_STOP.to_string());
            out.push_str(&text);
        }
    }
    out
}

/// Renders one `user_choice` option value for the selector. A blob is block-level (each option
/// owns its row); anything else stringifies normally.
fn render_choice_option(value: &Value, graphics: bool) -> String {
    if let Some(r) = crate::blob::Ref::from_value(value) {
        return render_blob_display(&r, graphics).0;
    }
    if let Some(parts) = crate::interp::rich_text_parts(value) {
        return parts_display_string(&parts, graphics);
    }
    value_to_string(value)
}

/// Whether the live terminal can render inline images (UI mode on a kitty/ghostty terminal).
fn terminal_graphics(io: &Io) -> bool {
    matches!(io, Io::Ui(_)) && crate::image_render::supports_graphics()
}

/// Interpolates a raw widget prompt/description (left raw by the interpolation pass) into the
/// string the widget shows, rendering embedded image blobs inline on a graphics terminal.
fn render_widget_prompt(
    raw: &str,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    io: &Io,
) -> Result<String> {
    let parts = interpolate_parts(inserts, raw, ctx)?;
    Ok(parts_display_string(&parts, terminal_graphics(io)))
}

/// One stretch of a `speak`: text to synthesize, or an audio blob's decoded PCM. A `speak` plays its
/// segments in the order they were written, so `'Hey! {clip} Ho!'` speaks, plays, then speaks.
enum SpeechSegment {
    Text(String),
    Audio(Vec<i16>),
}

/// Splits an interpolated `speak` text into its spoken runs and audio blobs. Audio is decoded here so
/// a bad clip is reported before anything starts playing.
fn speech_segments(parts: &[Value]) -> Result<Vec<SpeechSegment>> {
    let mut out = Vec::new();
    for part in parts {
        if let Some(r) = crate::blob::Ref::from_value(part) {
            if !r.is_audio() {
                return Err(anyhow!(
                    "speak: '{}' is not audio; only audio can be played in spoken text",
                    r.uri
                ));
            }
            out.push(SpeechSegment::Audio(crate::audio::decode_audio(
                &blob_bytes(&r)?,
                &r.uri,
            )?));
            continue;
        }
        if let Value::String(text) = part {
            let text = unescape_braces(text);
            if !text.trim().is_empty() {
                out.push(SpeechSegment::Text(text));
            }
        }
    }
    Ok(out)
}

/// A blob's bytes: carried inline by an eager `open`, else read or fetched from its uri.
fn blob_bytes(r: &crate::blob::Ref) -> Result<Vec<u8>> {
    if let Some(data) = &r.data {
        use base64::Engine;
        return base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| anyhow!("decoding '{}': {e}", r.uri));
    }
    if r.is_remote() {
        return fetch_url_bytes(&r.uri).ok_or_else(|| anyhow!("fetching '{}' failed", r.uri));
    }
    fs::read(&r.uri).map_err(|e| anyhow!("reading '{}': {e}", r.uri))
}

/// Plays a `speak`'s segments and blocks until they have finished sounding (wait semantics), letting
/// a losing parallel-race branch cancel the wait (race semantics). Segments that are only audio need
/// no speech engine and no reference clip; a spoken run needs both.
/// `voice_speed`: the delivery rate, 1 when absent; speech comes out `1/voice_speed` as long, at
/// unchanged pitch.
fn voice_speed(value: Option<&Value>) -> Result<f32> {
    let Some(value) = value else { return Ok(1.0) };
    let raw = value_to_string(value);
    crate::stretch_speed(&raw).ok_or_else(|| anyhow!("voice_speed must be a positive number, got '{raw}'"))
}

async fn play_speech(
    segments: &[SpeechSegment],
    voice_sample_path: Option<String>,
    voice_transcript_path: Option<String>,
    tts_instruction: String,
    voice_speed: f32,
    token: &CancellationToken,
) -> Result<()> {
    let speaks = segments
        .iter()
        .any(|seg| matches!(seg, SpeechSegment::Text(_)));
    if !speaks {
        let pcm = segments
            .iter()
            .map(|seg| match seg {
                SpeechSegment::Audio(pcm) => pcm.clone(),
                SpeechSegment::Text(_) => Vec::new(),
            })
            .collect();
        let playback = crate::audio::play_segments(pcm)?;
        if await_with_cancel(token, playback.wait_until_played())
            .await
            .is_err()
        {
            playback.interrupt();
        }
        return Ok(());
    }
    let voice_sample_path = voice_sample_path.ok_or_else(|| {
        anyhow!("text needs a voice_sample_path — the reference .wav whose voice is cloned")
    })?;
    let voice_transcript_path = voice_transcript_path.ok_or_else(|| {
        anyhow!("voice_sample_path needs a voice_transcript_path — the clip's exact transcript")
    })?;
    let mut session =
        crate::tts::TtsSession::start(
            voice_sample_path,
            voice_transcript_path,
            tts_instruction,
            voice_speed,
        )?;
    for segment in segments {
        match segment {
            SpeechSegment::Text(text) => session.write(text),
            SpeechSegment::Audio(pcm) => session.write_audio(pcm.clone()),
        }
    }
    session.finish();
    session.close_input();
    let playback = session.playback();
    if await_with_cancel(token, playback.wait_until_played())
        .await
        .is_err()
    {
        session.interrupt();
    }
    Ok(())
}

fn as_string(task: &Task, key: &str) -> Result<String> {
    let cmd = task.get("cmd").and_then(Value::as_str).unwrap_or("this command");
    match task.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(other) => Err(anyhow!(
            "{cmd}: '{key}' needs a string, but got {} ({})",
            crate::common::with_article(type_name_of(other)),
            preview_value(other, PREVIEW_SHORT)
        )),
        None => Err(anyhow!("{cmd}: missing '{key}'")),
    }
}

/// A text field the interpolation pass leaves raw (`print.text`, `user_input.prompt`, …) as the
/// template its command interpolates, with the inserts to interpolate it in. A value that is not a
/// string — what a call or a literal in that position produced — stands for itself, exactly as a
/// `{key}` holding it would.
fn raw_text<'a>(task: &Task, key: &str, inserts: &'a Map<String, Value>) -> Option<(String, Cow<'a, Map<String, Value>>)> {
    match task.get(key)? {
        Value::String(s) => Some((s.clone(), Cow::Borrowed(inserts))),
        value => {
            let name = format!("{}value", crate::common::GENERATED_MARK);
            let mut with_value = inserts.clone();
            with_value.insert(name.clone(), value.clone());
            Some((format!("{{{name}}}"), Cow::Owned(with_value)))
        }
    }
}

fn required_raw_text<'a>(task: &Task, key: &str, inserts: &'a Map<String, Value>) -> Result<(String, Cow<'a, Map<String, Value>>)> {
    raw_text(task, key, inserts).ok_or_else(|| {
        anyhow!("{}: missing '{key}'", task.get("cmd").and_then(Value::as_str).unwrap_or("this command"))
    })
}

fn as_string_or_empty(task: &Task, key: &str) -> String {
    task.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn as_array(task: &Task, key: &str) -> Result<Vec<Value>> {
    let cmd = task.get("cmd").and_then(Value::as_str).unwrap_or("this command");
    match task.get(key) {
        Some(Value::Array(items)) => Ok(items.clone()),
        Some(other) => Err(anyhow!(
            "{cmd}: '{key}' needs a list, but got {} ({})",
            crate::common::with_article(type_name_of(other)),
            preview_value(other, PREVIEW_SHORT)
        )),
        None => Err(anyhow!("{cmd}: missing '{key}'")),
    }
}

fn as_string_array(task: &Task, key: &str) -> Result<Vec<String>> {
    Ok(as_array(task, key)?
        .into_iter()
        .map(|value| {
            value
                .as_str()
                .map(|s| s.to_string())
                .ok_or_else(|| anyhow!("Field '{key}' must be an array of strings"))
        })
        .collect::<Result<Vec<_>>>()?)
}

fn as_task_array(task: &Task, key: &str) -> Result<Vec<Task>> {
    let arr = task
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Field '{key}' must be an array"))?;
    let mut out = Vec::new();
    for v in arr {
        if let Some(obj) = v.as_object() {
            out.push(obj.clone());
        } else {
            return Err(anyhow!("Tasks must be objects"));
        }
    }
    Ok(out)
}

pub fn split_text(
    item: &str,
    between: &str,
    trim_entries: bool,
    discard_empty: bool,
) -> Result<Vec<Value>> {
    if between.is_empty() {
        return Err(anyhow!("text_split.between must not be empty"));
    }
    let mut out = Vec::new();
    for part in item.split(between) {
        let entry = if trim_entries { part.trim() } else { part };
        if discard_empty && entry.is_empty() {
            continue;
        }
        out.push(Value::String(entry.to_string()));
    }
    Ok(out)
}

/// Sets (`Some`) or removes (`None`) the element of `container` at `path`: a list takes an index,
/// counting from 1 or from the end when negative, and removing an element shifts the later ones
/// down; an object takes a key, added when new.
fn set_at_path(
    container: &mut Value,
    path: &[Value],
    value: Option<Value>,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Result<()> {
    let Some((segment, rest)) = path.split_first() else {
        return Err(anyhow!("an indexed assignment needs an index"));
    };
    match container {
        Value::Array(items) => {
            let index = eval_index(segment, inserts, ctx, items.len())?;
            match (rest.is_empty(), value) {
                (true, Some(value)) => items[index] = value,
                (true, None) => {
                    items.remove(index);
                }
                (false, value) => set_at_path(&mut items[index], rest, value, inserts, ctx)?,
            }
        }
        Value::Object(map) if is_plain_object(&Value::Object(map.clone())) => {
            let key = value_to_string(&recursive_interpolate(inserts, segment.clone(), ctx, true)?);
            match (rest.is_empty(), value) {
                (true, Some(value)) => {
                    map.insert(key, value);
                }
                (true, None) => {
                    map.remove(&key).ok_or_else(|| anyhow!("cannot remove key '{key}': the object has no such key"))?;
                }
                (false, value) => {
                    let inner = map.get_mut(&key).ok_or_else(|| anyhow!("the object has no key '{key}'"))?;
                    set_at_path(inner, rest, value, inserts, ctx)?;
                }
            }
        }
        other => {
            return Err(anyhow!(
                "only a list or an object can be indexed, but this is {} ({})",
                crate::common::with_article(type_name_of(other)),
                preview_value(other, PREVIEW_SHORT)
            ));
        }
    }
    Ok(())
}

fn eval_index(
    value: &Value,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    len: usize,
) -> Result<usize> {
    let idx = if let Some(s) = value.as_str() {
        crate::math::eval_math_int(inserts, s, ctx)?
    } else {
        value.as_i64().ok_or_else(|| anyhow!("Index must be int"))?
    };
    if idx > 0 {
        let pos = idx - 1;
        if pos < 0 || pos >= len as i64 {
            return Err(anyhow!(
                "Index out of bounds: index={idx}, len={len} (1-based indexing)"
            ));
        }
        Ok(pos as usize)
    } else if idx < 0 {
        let pos = len as i64 + idx;
        if pos < 0 || pos >= len as i64 {
            return Err(anyhow!(
                "Index out of bounds: index={idx}, len={len} (negative indices count from the end)"
            ));
        }
        Ok(pos as usize)
    } else {
        Err(anyhow!("Index 0 is invalid (1-based indexing)"))
    }
}

fn eval_math_index(
    value: &Value,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Result<i64> {
    if let Some(s) = value.as_str() {
        crate::math::eval_math_int(inserts, s, ctx)
    } else {
        value.as_i64().ok_or_else(|| anyhow!("Index must be int"))
    }
}

struct PreparedMap<'a> {
    pattern: Value,
    value_template: &'a Value,
    /// Per-match function-call tasks (e.g. `{open(uri={3})}`) whose args reference this map's
    /// captures; run before the value template is interpolated, each into a temp the template reads.
    preludes: &'a [Value],
}

impl PreparedMap<'_> {
    fn matches(&self, subject: &Value, captures: &mut Vec<Value>) -> bool {
        structural_match(&self.pattern, subject, captures)
    }
}

/// Interpolates each rule's patterns once (patterns are matched *against* the subject, so they can
/// never see the captures they bind) and holds the value template and its per-match preludes back to
/// be run with the captures in scope. Shared by `@` and `@@`.
fn prepare_maps<'a>(
    maps: &'a [Value],
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    kind: &str,
) -> Result<Vec<PreparedMap<'a>>> {
    maps.iter()
        .map(|map| {
            let obj = map
                .as_object()
                .ok_or_else(|| anyhow!("{kind} entry must be object"))?;
            let pattern = obj
                .get("pattern")
                .ok_or_else(|| anyhow!("{kind} entry missing 'pattern'"))?;
            let value_template = obj
                .get("value")
                .ok_or_else(|| anyhow!("{kind} entry missing 'value'"))?;
            let preludes = obj
                .get("preludes")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let pattern = interpolate_pattern(pattern, inserts, ctx)?;
            Ok(PreparedMap { pattern, value_template, preludes })
        })
        .collect()
}

/// A rule's produced value, checked to hold no expression left unevaluated: the parser lowers every
/// call in a rule value into the rule's per-match preludes, so one still here is an engine bug, and
/// reported as one rather than shown as a program value.
fn evaluated_rule_value(value: Value) -> Result<Value> {
    fn unevaluated(value: &Value) -> Option<&str> {
        match value {
            Value::Object(obj) if crate::analyzer::is_embedded_expr(obj) => {
                Some(obj.get("cmd").and_then(Value::as_str).unwrap_or("expression"))
            }
            Value::Object(obj) => obj.values().find_map(unevaluated),
            Value::Array(items) => items.iter().find_map(unevaluated),
            _ => None,
        }
    }
    match unevaluated(&value) {
        Some(cmd) => Err(anyhow!(
            "internal error: a '{cmd}' call in a rule value was not evaluated; please report this"
        )),
        None => Ok(value),
    }
}

pub async fn apply_replacement_maps(
    item: Value,
    maps: &[Value],
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
    repeat: bool,
    exec: &ExecCtx,
    token: &CancellationToken,
    runtime_label: &str,
) -> Result<Value> {
    // The subject keeps its real type. A pass finds the first rule whose pattern matches the
    // current value (structurally — same rules as `?(...)`), binds its captures, and rewrites the
    // whole value with the interpolated replacement. `@` runs one pass, which must match; `@@`
    // repeats until no rule matches or the value stops changing.
    // Strict throughout: the subject item, the patterns, and the replacement values all require
    // every interpolated key to be assigned (capture groups `{1}`, `{2}`, … are bound below). The
    // analyzer proves this, so a validated program never trips the error here.
    let mut current = match recursive_interpolate(inserts, item, ctx, true) {
        Ok(value) => value,
        Err(error) if any_undefined_pattern(maps) && crate::interp::is_missing_key(&error) => {
            undefined_subject()
        }
        Err(error) => return Err(error),
    };

    // `inserts` is immutable across the whole loop, so each map's pattern interpolates to the same
    // value on every pass — do it once up front rather than re-interpolating per pass. The value
    // template (and its preludes) still run per match because they depend on the captures.
    let prepared = prepare_maps(maps, inserts, ctx, "replacement map")?;

    // Capture groups are injected into a scratch copy of `inserts` reused across passes, instead of
    // cloning the whole insert map on every replacement. We clear the previous pass's `{1}`, `{2}`,
    // … before writing the new ones so a shorter match never sees a stale higher-numbered capture.
    // Enclosing captures are stripped up front: this replace is its own capture scope.
    let mut scratch = inserts.clone();
    scratch.retain(|key, _| !is_capture_key(key));
    let mut prev_captures = 0usize;
    loop {
        let mut next = None;
        for (idx, entry) in prepared.iter().enumerate() {
            let mut captures = Vec::new();
            if entry.matches(&current, &mut captures) {
                for i in captures.len()..prev_captures {
                    scratch.remove(&(i + 1).to_string());
                }
                for (i, capture) in captures.iter().enumerate() {
                    scratch.insert((i + 1).to_string(), capture.clone());
                }
                prev_captures = captures.len();
                let value = if entry.preludes.is_empty() {
                    evaluated_rule_value(recursive_interpolate(&scratch, entry.value_template.clone(), ctx, true)?)?
                } else {
                    // Run the call preludes against the captures, then interpolate the template with
                    // the temps they produced.
                    let with_temps =
                        run_replacement_preludes(entry.preludes, &scratch, exec, token, runtime_label)
                            .await?;
                    evaluated_rule_value(recursive_interpolate(&with_temps, entry.value_template.clone(), ctx, true)?)?
                };
                next = Some((idx, value));
                break;
            }
        }
        let Some((idx, new_current)) = next else {
            if repeat {
                return Ok(current);
            }
            return Err(anyhow!(
                "no '@' rule matched '{}'. Rules: {}",
                preview_value(&current, PREVIEW_LONG),
                match_patterns_preview(maps),
            ));
        };
        let value_changed = new_current != current;
        // A pass that rewrites the value to itself is how `@@` stops, so only changes are logged.
        if value_changed {
            exec.logger.log(
                "replace_step",
                json!({
                    "rule": idx + 1,
                    "before": quoted_preview(&current, PREVIEW_SHORT),
                    "after": quoted_preview(&new_current, PREVIEW_SHORT),
                }),
            );
        }
        current = new_current;
        if !repeat || !value_changed {
            return Ok(current);
        }
    }
}

/// Runs a replacement map's per-match preludes (function-call tasks) in a fresh state seeded with the
/// current captures, and returns its inserts so the value template can read the temps they wrote.
async fn run_replacement_preludes(
    preludes: &[Value],
    scratch: &Map<String, Value>,
    exec: &ExecCtx,
    token: &CancellationToken,
    runtime_label: &str,
) -> Result<Map<String, Value>> {
    let mut data = Map::new();
    data.insert("inserts".to_string(), Value::Object(scratch.clone()));
    let pstate = Arc::new(Mutex::new(State::from_data(data)));
    for (i, prelude) in preludes.iter().enumerate() {
        let task = prelude
            .as_object()
            .cloned()
            .ok_or_else(|| anyhow!("replacement prelude must be a task object"))?;
        let outcome = execute_task(
            pstate.clone(),
            task,
            exec.clone(),
            token.child_token(),
            format!("{runtime_label}/replace[{i}]"),
        )
        .await?;
        if let TaskOutcome::Goto(label) = outcome {
            return Err(anyhow!("goto({label}): no label '{label}' in this block"));
        }
    }
    let inserts = pstate.lock().await.inserts().clone();
    Ok(inserts)
}

/// Whether a value is a structural object — a real `( k = v )` object, not a blob reference or
/// rich text (both of which are represented as reserved-key objects and must match as scalars).
fn is_plain_object(value: &Value) -> bool {
    matches!(value, Value::Object(_))
        && !crate::blob::is_ref(value)
        && !crate::interp::is_rich_text(value)
}

/// Matches a list pattern element by element. A `**` (captured as a list) or `++` matches any run
/// of elements; with several, each takes the shortest run that lets the rest match, so the split is
/// the leftmost one: `[** foo **]` against `[a foo b foo]` captures `[a]` and `[b foo]`.
fn match_list(pats: &[Value], items: &[Value], captures: &mut Vec<Value>) -> bool {
    let Some((pat, rest)) = pats.split_first() else {
        return items.is_empty();
    };
    // `{n}...`: the elements of capture n, each matched literally, in its place.
    if let Some(n) = spread_backref(pat) {
        let Some(Value::Array(elements)) = n.checked_sub(1).and_then(|i| captures.get(i)) else {
            // The analyzer allows only a list `**` bound before this point.
            unreachable!("'{{{n}}}...' in a list pattern names no list capture bound before it");
        };
        let mut expanded: Vec<Value> = elements.iter().cloned().map(crate::interp::escape_pattern_value).collect();
        expanded.extend_from_slice(rest);
        return match_list(&expanded, items, captures);
    }
    let start = captures.len();
    if let Some(capture) = rest_marker(pat) {
        for take in 0..=items.len() {
            if capture {
                captures.push(Value::Array(items[..take].to_vec()));
            }
            if match_list(rest, &items[take..], captures) {
                return true;
            }
            captures.truncate(start);
        }
        return false;
    }
    let Some((item, more)) = items.split_first() else {
        return false;
    };
    if structural_match(pat, item, captures) && match_list(rest, more, captures) {
        return true;
    }
    captures.truncate(start);
    false
}

/// A list element `{n}...` that spreads capture n, as n.
fn spread_backref(pattern: &Value) -> Option<usize> {
    let obj = pattern.as_object().filter(|o| o.len() == 1)?;
    whole_pattern_backref(obj.get(crate::common::SPREAD)?.as_str()?)
}

/// `Some(true)` for a `**` rest, `Some(false)` for `++`.
fn rest_marker(pattern: &Value) -> Option<bool> {
    match pattern.as_str() {
        Some("**") => Some(true),
        Some("++") => Some(false),
        _ => None,
    }
}

/// One entry of an object pattern: a key pattern with its value pattern, the `**`/`++` rest, or a
/// `{n}...` that spreads capture n's entries, each matched literally.
enum ObjectEntry<'a> {
    Key(std::borrow::Cow<'a, str>, std::borrow::Cow<'a, Value>),
    Rest(bool),
    Spread(usize),
}

/// Matches an object pattern's entries, in pattern order, against distinct subject keys. A literal
/// key stands for itself; a wildcard key (`* = defer`) tries each unclaimed subject key its text
/// matches until one whose value matches too, backtracking when a later entry then fails. So
/// `(* = defer **)` finds the `defer` among any keys, whatever their order. Captures come entry by
/// entry: a wildcard key's runs, then its value's; a `**` captures the unclaimed keys as an object
/// at its own place.
fn match_object_entries<'a>(
    entries: &[ObjectEntry<'_>],
    items: &'a Map<String, Value>,
    claimed: &mut Vec<&'a String>,
    captures: &mut Vec<Value>,
    rest_slot: Option<usize>,
    open: bool,
) -> bool {
    let Some((entry, rest)) = entries.split_first() else {
        // Without a `**`/`++`, every subject key must have been claimed.
        if !open && claimed.len() != items.len() {
            return false;
        }
        if let Some(slot) = rest_slot {
            let unclaimed: Map<String, Value> =
                items.iter().filter(|(k, _)| !claimed.contains(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
            captures[slot] = Value::Object(unclaimed);
        }
        return true;
    };
    let start = captures.len();
    let (key, pat) = match entry {
        ObjectEntry::Rest(capture) => {
            // The `**` capture's slot, filled once every other entry has matched. The analyzer
            // keeps any `{n}` from reading it before then.
            let slot = capture.then(|| {
                captures.push(Value::Null);
                start
            });
            if match_object_entries(rest, items, claimed, captures, slot.or(rest_slot), open) {
                return true;
            }
            captures.truncate(start);
            return false;
        }
        ObjectEntry::Spread(n) => {
            let Some(Value::Object(spread)) = n.checked_sub(1).and_then(|i| captures.get(i)) else {
                // The analyzer allows only an object `**` bound before this point.
                unreachable!("'{{{n}}}...' in an object pattern names no object capture bound before it");
            };
            let mut expanded: Vec<ObjectEntry> = spread
                .iter()
                .map(|(k, v)| {
                    ObjectEntry::Key(
                        std::borrow::Cow::Owned(crate::common::escape_pattern_text(k)),
                        std::borrow::Cow::Owned(crate::interp::escape_pattern_value(v.clone())),
                    )
                })
                .collect();
            expanded.extend(rest.iter().map(ObjectEntry::reborrow));
            return match_object_entries(&expanded, items, claimed, captures, rest_slot, open);
        }
        ObjectEntry::Key(key, pat) => (key.as_ref(), pat.as_ref()),
    };
    let wildcard = is_wildcard_key(key);
    let candidates: Vec<&String> = if wildcard {
        items.keys().filter(|k| !claimed.contains(k)).collect()
    } else {
        let literal = crate::common::wildcard_segments(key).0.concat();
        items.get_key_value(literal.as_str()).map(|(k, _)| k).into_iter().filter(|k| !claimed.contains(k)).collect()
    };
    for subject_key in candidates {
        if wildcard {
            let Some(runs) = crate::common::wildcard_captures(key, subject_key) else { continue };
            captures.extend(runs.into_iter().map(Value::String));
        }
        if structural_match(pat, &items[subject_key], captures) {
            claimed.push(subject_key);
            if match_object_entries(rest, items, claimed, captures, rest_slot, open) {
                return true;
            }
            claimed.pop();
        }
        captures.truncate(start);
    }
    false
}

impl ObjectEntry<'_> {
    /// The same entry, borrowing from this one.
    fn reborrow(&self) -> ObjectEntry<'_> {
        match self {
            ObjectEntry::Key(k, v) => ObjectEntry::Key(std::borrow::Cow::Borrowed(k.as_ref()), std::borrow::Cow::Borrowed(v.as_ref())),
            ObjectEntry::Rest(capture) => ObjectEntry::Rest(*capture),
            ObjectEntry::Spread(n) => ObjectEntry::Spread(*n),
        }
    }
}

/// A pattern key with an unescaped `*` or `+`: `(old_* = *)` matches a subject key like `old_name`,
/// and the key's runs come before the value's captures.
pub fn is_wildcard_key(key: &str) -> bool {
    !crate::common::wildcard_segments(key).1.is_empty()
}

/// The transient value a `?`/`@` subject takes when its interpolation resolved to nothing (an
/// undefined key or a missing sub-key). Only the `~` pattern matches it; it never reaches an insert.
pub fn undefined_subject() -> Value {
    let mut obj = Map::new();
    obj.insert("__undef__".to_string(), Value::Bool(true));
    Value::Object(obj)
}

fn is_undefined_subject(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.len() == 1 && o.contains_key("__undef__"))
}

/// Whether a pattern is the `~` undefined-matcher.
pub fn is_undefined_pattern(pattern: &Value) -> bool {
    matches!(pattern, Value::String(s) if s == "~")
}

/// Whether a pattern contains `~` anywhere in its operators.
pub fn pattern_has_undefined(pattern: &Value) -> bool {
    use crate::common::PatternNode;
    match crate::common::pattern_node(pattern) {
        PatternNode::Or(Value::Array(terms)) => terms.iter().any(pattern_has_undefined),
        PatternNode::And(terms) => terms.iter().any(pattern_has_undefined),
        PatternNode::Or(_) => false,
        PatternNode::Not(negated) => pattern_has_undefined(negated),
        PatternNode::Leaf => is_undefined_pattern(pattern),
    }
}

/// Whether any case or rule among `entries` has a `~` pattern — i.e. the construct wants to catch an
/// undefined subject rather than error on it.
fn any_undefined_pattern(entries: &[Value]) -> bool {
    entries.iter().any(|entry| entry.get("pattern").is_some_and(pattern_has_undefined))
}

/// Matches `pattern` against `subject`, appending one capture per `*`/`**` in source order.
/// Captures bound so far are visible to the rest of the pattern, which is what makes a `{n}`
/// backreference in a later list element, object value or `&` operand resolvable; a failed match
/// leaves `captures` as it found it.
pub fn structural_match(pattern: &Value, subject: &Value, captures: &mut Vec<Value>) -> bool {
    let start = captures.len();
    if structural_match_inner(pattern, subject, captures) {
        return true;
    }
    captures.truncate(start);
    false
}

/// A pattern that is nothing but one backreference, as its index: `[* {1}]`'s second element. It is
/// compared structurally, so it can stand for a captured list or object rather than only text.
fn whole_pattern_backref(pattern: &str) -> Option<usize> {
    let mut chars = pattern.chars();
    if chars.next()? != crate::common::BACKREF_MARK {
        return None;
    }
    let digits: String = chars.by_ref().take_while(|c| *c != crate::common::BACKREF_MARK).collect();
    chars.next().is_none().then(|| digits.parse().ok())?
}

/// Substitutes the captures `bound` so far into a pattern's backreferences, and renumbers the rest
/// so they count from this pattern's own `*`s (the string matcher numbers its captures locally).
/// `None` when a referenced capture has no plain-text form, which no text pattern can match.
fn resolve_pattern_backrefs(pattern: &str, bound: &[Value]) -> Option<String> {
    let mark = crate::common::BACKREF_MARK;
    if !pattern.contains(mark) {
        return Some(pattern.to_string());
    }
    let mut out = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != mark {
            out.push(ch);
            continue;
        }
        let digits: String = chars.by_ref().take_while(|c| *c != mark).collect();
        let n: usize = digits.parse().unwrap_or(0);
        match n.checked_sub(1).and_then(|i| bound.get(i)) {
            Some(value) => out.push_str(&crate::common::escape_pattern_text(&pure_text(value)?)),
            None => {
                out.push(mark);
                out.push_str(&(n - bound.len()).to_string());
                out.push(mark);
            }
        }
    }
    Some(out)
}

/// A pattern ready to match: `{n}` becomes a backreference to capture n, other keys interpolate as
/// literals (their `*`, `+` and `~` escaped), and each `|{list}` must have produced a list.
fn interpolate_pattern(pattern: &Value, inserts: &Map<String, Value>, ctx: &ProgramLoadContext) -> Result<Value> {
    fn interpolate(pattern: Value, inserts: &Map<String, Value>, ctx: &ProgramLoadContext) -> Result<Value> {
        Ok(match pattern {
            Value::String(s) => crate::interp::interpolate_pattern_text(inserts, &s, ctx)?,
            Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    match item.as_object().and_then(|o| o.get(crate::common::SPREAD)) {
                        Some(spread) => match interpolate(spread.clone(), inserts, ctx)? {
                            Value::Array(elements) => out.extend(elements),
                            // A capture's `{n}...` is spread while matching (`match_list`).
                            Value::String(s) if whole_pattern_backref(&s).is_some() => {
                                out.push(json!({ crate::common::SPREAD: s }))
                            }
                            other => return Err(spread_error("list", &other, true)),
                        },
                        None => out.push(interpolate(item, inserts, ctx)?),
                    }
                }
                Value::Array(out)
            }
            Value::Object(obj) => {
                let spread = obj.len() == 1 && obj.contains_key(crate::common::PATTERN_OR);
                let mut out = Map::new();
                // A key written in the pattern and one spread in from `{x}...` must not collide.
                let insert = |out: &mut Map<String, Value>, k: String, v: Value| match out.contains_key(&k) {
                    true => Err(anyhow!(
                        "the object pattern names key '{}' twice (once through '{{…}}...')",
                        crate::interp::unescape_braces(&crate::common::wildcard_segments(&k).0.concat())
                    )),
                    false => {
                        out.insert(k, v);
                        Ok(())
                    }
                };
                for (k, v) in obj {
                    if k.starts_with(crate::common::SPREAD) {
                        match interpolate(v, inserts, ctx)? {
                            Value::Object(entries) if is_plain_object(&Value::Object(entries.clone())) => {
                                for (ek, ev) in entries {
                                    insert(&mut out, ek, ev)?;
                                }
                            }
                            // A capture's `{n}...` is spread while matching (`match_object_entries`).
                            Value::String(s) if whole_pattern_backref(&s).is_some() => {
                                out.insert(k, Value::String(s));
                            }
                            other => return Err(spread_error("object", &other, true)),
                        }
                        continue;
                    }
                    let k = value_to_string(&crate::interp::interpolate_pattern_text(inserts, &k, ctx)?);
                    let v = interpolate(v, inserts, ctx)?;
                    if spread && !v.is_array() {
                        return Err(anyhow!(
                            "'|{{...}}' in a pattern spreads a list into alternatives, but got {} ({})",
                            crate::common::with_article(type_name_of(&v)),
                            preview_value(&v, PREVIEW_SHORT)
                        ));
                    }
                    insert(&mut out, k, v)?;
                }
                Value::Object(out)
            }
            other => other,
        })
    }
    interpolate(crate::interp::mark_pattern_backrefs(pattern.clone()), inserts, ctx)
}

/// A `{x}...` in a `kind` ("list" or "object") literal, or in a pattern of that kind, that
/// interpolated to `got`, which is not one.
pub(crate) fn spread_error(kind: &str, got: &Value, in_pattern: bool) -> anyhow::Error {
    anyhow!(
        "'{{…}}...' in {} spreads {}, but got {} ({})",
        crate::common::with_article(&if in_pattern { format!("{kind} pattern") } else { kind.to_string() }),
        crate::common::with_article(kind),
        crate::common::with_article(type_name_of(got)),
        preview_value(got, PREVIEW_SHORT)
    )
}

fn structural_match_inner(pattern: &Value, subject: &Value, captures: &mut Vec<Value>) -> bool {
    use crate::common::PatternNode;
    match crate::common::pattern_node(pattern) {
        // The analyzer keeps `*` out of `|` operands and `!`, so they bind nothing.
        PatternNode::Or(alternatives) => {
            let Value::Array(alternatives) = alternatives else { return false };
            return alternatives.iter().any(|alternative| structural_match(alternative, subject, captures));
        }
        PatternNode::And(terms) => return terms.iter().all(|term| structural_match(term, subject, captures)),
        PatternNode::Not(negated) => {
            let start = captures.len();
            let matched = structural_match(negated, subject, captures);
            captures.truncate(start);
            return !matched;
        }
        PatternNode::Leaf => {}
    }
    // `~` matches only an undefined subject, and an undefined subject matches only `~` — never `*`
    // or any literal. So a failed lookup falls through every ordinary rule to the `~` catch.
    if is_undefined_pattern(pattern) {
        return is_undefined_subject(subject);
    }
    if is_undefined_subject(subject) {
        return false;
    }
    match pattern.as_str() {
        Some("*") => {
            captures.push(subject.clone());
            return true;
        }
        Some("+") => return true,
        Some(text) => {
            if let Some(n) = whole_pattern_backref(text) {
                return n
                    .checked_sub(1)
                    .and_then(|i| captures.get(i))
                    .is_some_and(|bound| bound == subject);
            }
        }
        None => {}
    }
    // An object pattern `( k = p, … )` matches a plain (non-blob, non-rich-text) object subject with
    // exactly its keys, each sub-pattern matching the subject's value at that key; a `**`/`++` entry
    // lets the subject have more keys. (Blobs/rich text are objects too, so they fall through to the
    // scalar matcher.)
    if is_plain_object(pattern) {
        let (Value::Object(pats), Value::Object(items)) = (pattern, subject) else {
            return false;
        };
        if !is_plain_object(subject) {
            return false;
        }
        let rest_key = crate::common::OBJECT_PATTERN_REST;
        let entries: Vec<ObjectEntry> = pats
            .iter()
            .map(|(key, value)| match (key == rest_key, key.starts_with(crate::common::SPREAD)) {
                (true, _) => ObjectEntry::Rest(value.as_str() == Some("**")),
                // Left by `interpolate_pattern` only for a capture's `{n}...`.
                (_, true) => ObjectEntry::Spread(value.as_str().and_then(whole_pattern_backref).unwrap_or(0)),
                _ => ObjectEntry::Key(std::borrow::Cow::Borrowed(key.as_str()), std::borrow::Cow::Borrowed(value)),
            })
            .collect();
        // A quick reject when the key count is fixed; a spread's is known only while matching.
        let spreads = entries.iter().any(|e| matches!(e, ObjectEntry::Spread(_)));
        if !spreads && !pats.contains_key(rest_key) && items.len() != pats.len() {
            return false;
        }
        let open = pats.contains_key(rest_key);
        return match_object_entries(&entries, items, &mut Vec::new(), captures, None, open);
    }
    match (pattern, subject) {
        (Value::Array(pats), Value::Array(items)) => match_list(pats, items, captures),
        (Value::Array(_), _) | (_, Value::Array(_)) => false,
        (pat, subj) => {
            // Fast path: a blob-free pattern against a text-or-blob-bearing subject. The subject's
            // blobs encode as reserved sentinel chars so the whole match runs through the optimized
            // string matcher; captured sentinels decode back to blobs. A pattern literal char is
            // never a sentinel noncharacter, so it can never match a subject's blob — only a
            // wildcard can, and `*` then captures the real blob.
            if let (Some(pat_str), Some((subj_str, subj_blobs))) =
                (pure_text(pat), encode_scalar(subj))
            {
                let Some(pat_str) = resolve_pattern_backrefs(&pat_str, captures) else {
                    return false;
                };
                return match crate::common::wildcard_captures(&pat_str, &subj_str) {
                    Some(runs) => {
                        captures.extend(runs.iter().map(|run| decode_capture(run, &subj_blobs)));
                        true
                    }
                    None => false,
                };
            }
            // Fallback (a pattern that itself carries a blob, or more blobs than sentinels): the
            // atom matcher, which compares blobs by identity rather than by sentinel.
            match (match_atoms(pat), match_atoms(subj)) {
                (Some(pat_atoms), Some(subj_atoms)) => {
                    match crate::common::glob_captures(&pat_atoms, &subj_atoms, &MatchAtom::Ch('*'))
                    {
                        Some(runs) => {
                            captures.extend(runs.iter().map(|run| atoms_to_capture(run)));
                            true
                        }
                        None => false,
                    }
                }
                _ => false,
            }
        }
    }
}

/// The 32 contiguous Unicode noncharacters `U+FDD0..=U+FDEF` — guaranteed never to appear in valid
/// text — reserved as stand-ins for embedded blobs during string matching (see `encode_scalar`).
const SENTINEL_BASE: u32 = 0xFDD0;
const SENTINEL_COUNT: u32 = 32;

fn blob_sentinel(index: usize) -> Option<char> {
    if (index as u32) < SENTINEL_COUNT {
        char::from_u32(SENTINEL_BASE + index as u32)
    } else {
        None
    }
}

fn sentinel_index(c: char) -> Option<usize> {
    let u = c as u32;
    (SENTINEL_BASE..SENTINEL_BASE + SENTINEL_COUNT)
        .contains(&u)
        .then(|| (u - SENTINEL_BASE) as usize)
}

/// The plain-string form of a value that carries no embedded blob (used for the match *pattern*,
/// which must be blob-free to take the fast path). `None` for a blob, rich text, list, or object.
fn pure_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Null => unreachable!("{}", crate::common::NO_NULL),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Encodes a scalar match value into a string plus its embedded blobs, with each blob replaced by a
/// reserved sentinel char. `None` when the value is not a scalar, when it carries more blobs than
/// there are sentinels, or (paranoia) when its text literally contains a sentinel noncharacter —
/// all of which fall back to the identity-comparing atom matcher.
fn encode_scalar(value: &Value) -> Option<(String, Vec<Value>)> {
    // Plain scalar with no embedded blob: use its string straight, with no atom conversion — this
    // is the hot path (`replace` and most `match`). A literal sentinel noncharacter in the text is
    // harmless here: with no blobs, `decode_capture` leaves it as-is.
    if let Some(text) = pure_text(value) {
        return Some((text, Vec::new()));
    }
    let atoms = match_atoms(value)?;
    let mut text = String::new();
    let mut blobs = Vec::new();
    for atom in &atoms {
        match atom {
            MatchAtom::Ch(c) => {
                if sentinel_index(*c).is_some() {
                    return None;
                }
                text.push(*c);
            }
            MatchAtom::Blob(b) => {
                text.push(blob_sentinel(blobs.len())?);
                blobs.push(b.clone());
            }
        }
    }
    Some((text, blobs))
}

/// Rebuilds a captured string into a value, turning any sentinel chars back into their blobs: a lone
/// blob stays a bare blob, text with embedded blobs becomes rich text, and plain text stays a
/// string — mirroring `atoms_to_capture` for the sentinel-encoded fast path.
fn decode_capture(run: &str, blobs: &[Value]) -> Value {
    // No blobs in the subject (the common case): the capture is plain text, skip the sentinel scan.
    if blobs.is_empty() || !run.chars().any(|c| sentinel_index(c).is_some()) {
        return Value::String(run.to_string());
    }
    // A capture that is exactly one blob stays a bare blob (a captured image is usable as an image),
    // matching `atoms_to_capture`.
    let mut only = run.chars();
    if let (Some(c), None) = (only.next(), only.next()) {
        if let Some(blob) = sentinel_index(c).and_then(|i| blobs.get(i)) {
            return blob.clone();
        }
    }
    let mut parts: Vec<Value> = Vec::new();
    let mut buf = String::new();
    for c in run.chars() {
        match sentinel_index(c).and_then(|i| blobs.get(i)) {
            Some(blob) => {
                if !buf.is_empty() {
                    parts.push(Value::String(std::mem::take(&mut buf)));
                }
                parts.push(blob.clone());
            }
            None => buf.push(c),
        }
    }
    if !buf.is_empty() {
        parts.push(Value::String(buf));
    }
    crate::interp::parts_to_value(parts)
}

/// A token for wildcard matching over rich text: a single character of a text run, or a whole blob.
/// Treating a blob as one opaque atom lets `*` capture it — and any text around it — without ever
/// decomposing it into characters, so an image survives a match unchanged.
#[derive(Clone, PartialEq)]
enum MatchAtom {
    Ch(char),
    Blob(Value),
}

/// Decomposes a scalar match value into atoms, or `None` when it has no atomic text form (a bare
/// non-blob object — lists are handled by the array arm). A plain string is its characters; rich
/// text interleaves its runs' characters with one `Blob` atom per embedded blob; a bare blob is a
/// single `Blob` atom; numbers/booleans are their textual characters; null is empty.
fn match_atoms(value: &Value) -> Option<Vec<MatchAtom>> {
    if crate::blob::is_ref(value) {
        return Some(vec![MatchAtom::Blob(value.clone())]);
    }
    if let Some(parts) = crate::interp::rich_text_parts(value) {
        let mut atoms = Vec::new();
        for part in parts {
            if crate::blob::is_ref(&part) {
                atoms.push(MatchAtom::Blob(part));
            } else if let Value::String(s) = part {
                atoms.extend(s.chars().map(MatchAtom::Ch));
            } else {
                // A rich-text part is only ever a string run or a blob.
                return None;
            }
        }
        return Some(atoms);
    }
    match value {
        Value::String(s) => Some(s.chars().map(MatchAtom::Ch).collect()),
        Value::Number(n) => Some(n.to_string().chars().map(MatchAtom::Ch).collect()),
        Value::Bool(b) => Some(b.to_string().chars().map(MatchAtom::Ch).collect()),
        Value::Null => unreachable!("{}", crate::common::NO_NULL),
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Rebuilds a captured atom run into a value. A run that is exactly one blob stays a bare blob (so a
/// captured image is usable as an image); otherwise the characters fold into text runs around any
/// blobs, yielding a plain string when there are none and rich text when there are.
fn atoms_to_capture(atoms: &[MatchAtom]) -> Value {
    if let [MatchAtom::Blob(b)] = atoms {
        return b.clone();
    }
    let mut parts: Vec<Value> = Vec::new();
    let mut buf = String::new();
    for atom in atoms {
        match atom {
            MatchAtom::Ch(c) => buf.push(*c),
            MatchAtom::Blob(b) => {
                if !buf.is_empty() {
                    parts.push(Value::String(std::mem::take(&mut buf)));
                }
                parts.push(b.clone());
            }
        }
    }
    if !buf.is_empty() || parts.is_empty() {
        parts.push(Value::String(buf));
    }
    crate::interp::parts_to_value(parts)
}

fn list_has_label(tasks: &[Task], target: &str) -> bool {
    tasks.iter().any(|t| {
        t.get("cmd").and_then(Value::as_str) == Some("label")
            && t.get("name").and_then(Value::as_str) == Some(target)
    })
}

fn find_label_index(tasks: &[Task], target: &str) -> Result<usize> {
    for (i, t) in tasks.iter().enumerate() {
        if t.get("cmd").and_then(Value::as_str) == Some("label")
            && t.get("name").and_then(Value::as_str) == Some(target)
        {
            return Ok(i);
        }
    }
    Err(anyhow!("Label '{target}' not found"))
}

fn output_tail(text: &str) -> String {
    text.to_string()
}

async fn update_runtime_defaults(
    runtime_status: Arc<Mutex<RuntimeStatus>>,
    completion_args: &Map<String, Value>,
) {
    let model = completion_args
        .get("model")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    let api_url = completion_args
        .get("api_url")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .or_else(|| Some(crate::chat::default_api_url()));
    let mut guard = runtime_status.lock().await;
    guard.current_model = model;
    guard.current_api_url = api_url;
}

async fn update_runtime_current_chat_defaults(
    runtime_status: Arc<Mutex<RuntimeStatus>>,
    model: Option<String>,
    api_url: String,
) {
    let mut guard = runtime_status.lock().await;
    guard.current_model = model;
    guard.current_api_url = Some(api_url);
}

async fn update_last_chat_status(
    runtime_status: Arc<Mutex<RuntimeStatus>>,
    model: Option<String>,
    api_url: String,
    stats: ChatStats,
) {
    let mut guard = runtime_status.lock().await;
    guard.current_model = model.clone();
    guard.current_api_url = Some(api_url.clone());
    guard.last_chat = Some(LastChatStatus {
        model,
        api_url: Some(api_url),
        stats,
        context_limit: None,
    });
}

async fn render_status_text(
    runtime_status: Arc<Mutex<RuntimeStatus>>,
    completion_args: &Map<String, Value>,
) -> String {
    let (current_model, current_api_url, last_chat) = {
        let guard = runtime_status.lock().await;
        (
            guard.current_model.clone(),
            guard.current_api_url.clone(),
            guard.last_chat.clone(),
        )
    };

    let fallback_model = completion_args
        .get("model")
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    let fallback_api_url = completion_args
        .get("api_url")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .or_else(|| Some(crate::chat::default_api_url()));

    let model = current_model.or(fallback_model);
    let api_url = current_api_url.or(fallback_api_url);

    let mut context_limit = last_chat.as_ref().and_then(|status| status.context_limit);
    let stats = last_chat.as_ref().map(|status| status.stats.clone());
    let last_model = last_chat
        .as_ref()
        .and_then(|status| status.model.clone())
        .or_else(|| model.clone());
    let last_api_url = last_chat
        .as_ref()
        .and_then(|status| status.api_url.clone())
        .or_else(|| api_url.clone());

    if context_limit.is_none() {
        context_limit = fetch_context_limit(last_api_url.as_deref(), last_model.as_deref()).await;
        if let Some(limit) = context_limit {
            let mut guard = runtime_status.lock().await;
            if let Some(last_chat) = guard.last_chat.as_mut() {
                last_chat.context_limit = Some(limit);
            }
        }
    }

    let mut lines = Vec::new();
    lines.push("Status".to_string());
    lines.push(format!(
        "Model: {}",
        model.unwrap_or_else(|| "(unknown)".to_string())
    ));
    lines.push(format!(
        "API URL: {}",
        api_url.unwrap_or_else(|| "(unknown)".to_string())
    ));

    match stats {
        Some(stats) => {
            let context_text = match (context_limit, stats.total_tokens) {
                (Some(limit), Some(total)) => format!(
                    "{} / {} tokens remaining",
                    limit.saturating_sub(total),
                    limit
                ),
                (Some(limit), None) => format!("{limit} tokens"),
                (None, _) => "unknown".to_string(),
            };
            lines.push(format!("Context available: {context_text}"));
            lines.push(format!(
                "Last generation tokens: input {}, output {}",
                format_optional_u64(stats.prompt_tokens),
                format_optional_u64(stats.completion_tokens)
            ));
            lines.push(format!(
                "Last generation total tokens: {}",
                format_optional_u64(stats.total_tokens)
            ));
            lines.push(format!(
                "Evaluation speed: {} tok/s",
                format_optional_f64(stats.prompt_tokens_per_second)
            ));
            lines.push(format!(
                "Generation speed: {} tok/s",
                format_optional_f64(stats.generation_tokens_per_second)
            ));
            lines.push(format!(
                "KV-cache reused: {} tokens",
                format_optional_u64(stats.cache_tokens_reused)
            ));
            // Only a server running speculative decoding reports drafts.
            if let (Some(drafted), Some(accepted)) = (stats.draft_tokens, stats.draft_tokens_accepted) {
                let rate = if drafted == 0 { 0.0 } else { accepted as f64 * 100.0 / drafted as f64 };
                lines.push(format!("Draft tokens accepted: {accepted} / {drafted} ({rate:.0}%)"));
            }
        }
        None => {
            lines.push(match context_limit {
                Some(limit) => format!("Context available: {limit} tokens"),
                None => "Context available: unknown".to_string(),
            });
            lines.push("Last generation: none yet".to_string());
        }
    }
    lines.join("\n")
}

async fn fetch_context_limit(api_url: Option<&str>, model: Option<&str>) -> Option<u64> {
    let api_url = api_url?;
    let model = model?;
    let base = normalize_api_base_url(api_url);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(750))
        .build()
        .ok()?;

    // A llama.cpp router loads the named model on request unless told not to; looking up the
    // status must not start a load.
    let slots_url = format!("{base}/slots");
    if let Ok(response) = client
        .get(&slots_url)
        .query(&[("model", model), ("autoload", "false")])
        .send()
        .await
    {
        if response.status().is_success() {
            if let Ok(body) = response.json::<Value>().await {
                if let Some(limit) = body.as_array().and_then(|slots| {
                    slots
                        .iter()
                        .filter_map(|slot| slot.get("n_ctx").and_then(Value::as_u64))
                        .max()
                }) {
                    return Some(limit);
                }
            }
        }
    }

    let models_url = format!("{base}/v1/models");
    let response = client.get(&models_url).send().await.ok()?;
    let body = response.json::<Value>().await.ok()?;
    let models = body.get("data")?.as_array()?;
    // A single-model server lists its one model with the context size it runs at.
    if let [only] = models.as_slice() {
        if let Some(limit) = only.get("meta").and_then(|m| m.get("n_ctx")).and_then(Value::as_u64) {
            return Some(limit);
        }
    }
    let model_entry = models
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(model))?;
    if let Some(limit) = model_entry.get("meta").and_then(|m| m.get("n_ctx")).and_then(Value::as_u64) {
        return Some(limit);
    }
    let args = model_entry
        .get("status")
        .and_then(|status| status.get("args"))
        .and_then(Value::as_array)?;
    let mut values = args.iter();
    while let Some(value) = values.next() {
        if value.as_str() == Some("--ctx-size") {
            return values
                .next()
                .and_then(Value::as_str)
                .and_then(|text| text.parse::<u64>().ok());
        }
    }
    None
}

fn format_optional_u64(value: Option<u64>) -> String {
    value
        .map(|v| v.to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

fn format_optional_f64(value: Option<f64>) -> String {
    value
        .map(|v| format!("{v:.1}"))
        .unwrap_or_else(|| "unknown".to_string())
}

async fn main_menu(
    program: &mut Program,
    state: &Arc<Mutex<State>>,
    completion_args: &mut Map<String, Value>,
    runtime_status: Arc<Mutex<RuntimeStatus>>,
    ui: &UiCommandHandle,
    ctx: &ProgramLoadContext,
    logger: Arc<Logger>,
    edit_pairs_path: Option<&Path>,
) -> Result<MenuAction> {
    let mut status = String::new();
    loop {
        // Offered only once there is a generation to edit, so the menu never lists a dead option.
        let last_exchange = match edit_pairs_path {
            Some(_) => runtime_status.lock().await.last_exchange.clone(),
            None => None,
        };
        let mut options = vec![
            "Save State".to_string(),
            "Load State".to_string(),
            "Reload and Restart".to_string(),
            "Status".to_string(),
            "Quit".to_string(),
        ];
        if last_exchange.is_some() {
            options.push("Edit Last Output (Pairs File)".to_string());
        }
        let choice = match ui
            .select_index(
                options,
                if status.is_empty() {
                    None
                } else {
                    Some(status.clone())
                },
                false,
            )
            .await
        {
            Ok(value) => value,
            Err(e) => {
                if is_cancelled(&e) {
                    return Ok(MenuAction::Close);
                }
                return Err(e);
            }
        };
        match choice {
            0 => {
                let labels = match load_slot_labels(ctx) {
                    Ok(labels) => labels,
                    Err(e) => {
                        status = format!("Could not read save states: {e}");
                        continue;
                    }
                };
                let idx = match ui.select_index(slot_menu_labels(&labels), None, false).await {
                    Ok(value) => value,
                    Err(e) => {
                        if is_cancelled(&e) {
                            return Ok(MenuAction::Close);
                        }
                        return Err(e);
                    }
                };
                let default_label = labels[idx].clone().unwrap_or_default();
                let label = match ui
                    .user_input(
                        "What do you want to call this save state?\n> ".to_string(),
                        default_label,
                        false,
                    )
                    .await
                {
                    Ok(value) => value,
                    Err(e) => {
                        if is_cancelled(&e) {
                            return Ok(MenuAction::Close);
                        }
                        return Err(e);
                    }
                };
                let saved = {
                    let st = state.lock().await;
                    slot_object(&st.data, &label)
                };
                if let Err(e) =
                    crate::save_states::write_slot(&ctx.program_path, idx + 1, &Value::Object(saved))
                {
                    status = format!("Could not save: {e}");
                    continue;
                }
                logger.log(
                    "menu_save",
                    json!({
                        "slot": idx + 1,
                        "label": label.clone(),
                    }),
                );
                status = format!("Saved '{label}' to slot {}.", idx + 1);
                continue;
            }
            1 => {
                let labels = match load_slot_labels(ctx) {
                    Ok(labels) => labels,
                    Err(e) => {
                        status = format!("Could not read save states: {e}");
                        continue;
                    }
                };
                let idx = match ui.select_index(slot_menu_labels(&labels), None, false).await {
                    Ok(value) => value,
                    Err(e) => {
                        if is_cancelled(&e) {
                            return Ok(MenuAction::Close);
                        }
                        return Err(e);
                    }
                };
                if labels[idx].is_none() {
                    status = "Cannot load empty slot.".to_string();
                    continue;
                }
                let loaded = match crate::save_states::read_slot(&ctx.program_path, idx + 1) {
                    Ok(Some(data)) => data,
                    Ok(None) => {
                        status = "Cannot load empty slot.".to_string();
                        continue;
                    }
                    Err(e) => {
                        status = format!("Could not load slot: {e}");
                        continue;
                    }
                };
                let mut st = state.lock().await;
                st.replace_data(loaded);
                // The display mirror isn't serialized, so rebuild it from the loaded transcript:
                // re-render image placeholders to graphics escapes (else they'd stay placeholders
                // after every load). Both the immediate repaint and the menu-close repaint, which
                // reads `display_output`, then show the loaded images as images.
                let stored = st.get_output();
                let display = rerender_display_output(
                    &stored,
                    st.inserts(),
                    crate::image_render::supports_graphics(),
                );
                st.display_output = display.clone();
                ui.set_output(display);
                logger.log(
                    "menu_load",
                    json!({
                        "slot": idx + 1,
                        "label": labels[idx].clone().unwrap_or_default(),
                    }),
                );
                return Ok(MenuAction::Close);
            }
            2 => {
                let mut load_ctx =
                    ProgramLoadContext::new(ctx.program_path.clone(), ctx.inserts_dir.clone())?;
                let new_program = crate::parser::load_program(&mut load_ctx)?;
                crate::analyzer::analyze_program(&new_program, &load_ctx)?;
                let mut st = state.lock().await;
                let args: HashMap<String, Value> = st
                    .inserts()
                    .iter()
                    .filter(|(k, _)| {
                        k.starts_with("ARG") && k[3..].chars().all(|c| c.is_ascii_digit())
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                crate::analyzer::check_program_arguments(&new_program, args.len())?;
                st.replace_data(new_program.default_state.clone());
                for (k, v) in args {
                    st.inserts_mut().insert(k, v);
                }
                program.order = new_program.order;
                program.named_procs = new_program.named_procs;
                program.functions = new_program.functions;
                program.completion_args = new_program.completion_args;
                completion_args.clear();
                completion_args.extend(program.completion_args.clone());
                update_runtime_defaults(runtime_status.clone(), &completion_args).await;
                ui.set_output(st.get_output());
                logger.log("menu_reload", json!({ "result": "reloaded" }));
                status = "Restarted program after reloading.".to_string();
                continue;
            }
            3 => {
                let details = render_status_text(runtime_status.clone(), completion_args).await;
                match ui
                    .select_index(vec!["Back".to_string()], Some(details), false)
                    .await
                {
                    Ok(_) => {}
                    Err(e) if is_cancelled(&e) => {}
                    Err(e) => return Err(e),
                }
                continue;
            }
            4 => {
                logger.log("menu_quit", Value::Null);
                return Ok(MenuAction::Quit);
            }
            5 => {
                let (Some(path), Some(exchange)) = (edit_pairs_path, last_exchange) else {
                    continue;
                };
                match capture_edit_pair(path, ui, &exchange).await {
                    Ok(()) => return Ok(MenuAction::Close),
                    Err(e) if is_cancelled(&e) => return Ok(MenuAction::Close),
                    Err(e) => {
                        status = format!("Could not record the edit: {e}");
                        continue;
                    }
                }
            }
            _ => {}
        }
        return Ok(MenuAction::Close);
    }
}

fn is_cancelled(err: &anyhow::Error) -> bool {
    err.to_string() == "cancelled"
}

/// Reads the label of each save slot straight from the program file (index `i` is slot `i + 1`,
/// `None` when empty), without parsing the slots' stored data.
fn load_slot_labels(ctx: &ProgramLoadContext) -> Result<Vec<Option<String>>> {
    crate::save_states::slot_labels(&ctx.program_path)
}

/// Turns the sparse slot labels into the menu's display strings, naming empty slots.
fn slot_menu_labels(labels: &[Option<String>]) -> Vec<String> {
    labels
        .iter()
        .map(|l| l.clone().unwrap_or_else(|| "(Empty Slot)".to_string()))
        .collect()
}

/// Runs the audio-UI side effects once per process.
#[cfg(feature = "audio")]
static AUDIO_UI_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this run stood up the audio page, i.e. whether anything was sent to it to play.
#[cfg(feature = "audio")]
fn audio_ui_started() -> bool {
    AUDIO_UI_STARTED.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(not(feature = "audio"))]
fn audio_ui_started() -> bool {
    false
}

/// Stand up the browser audio page: enable the server, route TTS logs, bind the port, and reuse the
/// page an earlier run left open or open the browser. Called by every `speak` with something to
/// play and every `chat` with `enable_tts = 'true'`; only the first call does anything. UI only;
/// the call sites are already gated on `Io::Ui`.
#[cfg(feature = "audio")]
fn ensure_audio_ui(ctx: &ProgramLoadContext, logger: &Arc<Logger>) {
    use std::sync::atomic::Ordering;
    if AUDIO_UI_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    audio_web::set_enabled(true);
    #[cfg(feature = "tts")]
    route_tts_logs(logger);
    let title = ctx
        .program_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Program".to_string());
    audio_web::set_page_title(title);
    // Bind the audio server before opening the browser so the page is served immediately rather than
    // failing to connect while the models load. The broadcaster is dropped; the server lives in a
    // static and is reused when the first `speak` streams audio.
    if let Err(e) = audio_web::get_or_start(crate::audio::SAMPLE_RATE, 1) {
        logger.log(
            "tts",
            json!({ "msg": format!("TTS audio: could not start audio server: {e}"), "error": true }),
        );
    }
    let url = format!("http://127.0.0.1:{}", audio_web::config().port);
    let logger = logger.clone();
    // A page an earlier run left open retries at least once a second (what browsers allow a
    // background tab), so it reconnects within the wait; a new window opens only if none does. The
    // wait overlaps loading the speech model, which the first sentence waits for anyway.
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_millis(1200);
        while !audio_web::page_attached() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if audio_web::page_attached() {
            logger.log("tts", json!({ "msg": format!("TTS audio: reusing the open page at {url}") }));
            return;
        }
        let opened = open_in_browser(&url);
        logger.log(
            "tts",
            json!({ "msg": if opened {
                format!("TTS audio: opened browser at {url}")
            } else {
                format!("TTS audio: could not open a browser; page is at {url}")
            } }),
        );
    });
}

/// The audio page, plus the speech model loading in the background.
fn ensure_speech_ui(ctx: &ProgramLoadContext, logger: &Arc<Logger>) {
    ensure_audio_ui(ctx, logger);
    #[cfg(feature = "tts")]
    crate::tts::prewarm();
}

/// All TTS status (info, progress, errors) goes only to the `--log` file; the UI holds the terminal
/// in raw mode, so none of it is printed to the screen.
#[cfg(feature = "tts")]
fn route_tts_logs(logger: &Arc<Logger>) {
    let sink_logger = logger.clone();
    crate::tts::set_log_sink(Box::new(move |msg, level| {
        let is_error = matches!(level, crate::tts::LogLevel::Error);
        let is_warning = matches!(level, crate::tts::LogLevel::Warn);
        sink_logger.log(
            "tts",
            json!({ "msg": msg, "error": is_error, "warning": is_warning }),
        );
    }));
}

/// Without the `audio` feature there is no audio page; `speak` reports that at the point it runs.
#[cfg(not(feature = "audio"))]
fn ensure_audio_ui(_ctx: &ProgramLoadContext, _logger: &Arc<Logger>) {}

/// Best-effort open a URL in the user's browser (non-fatal, detached). Returns whether a launcher
/// was found and started — the caller shows the URL on the terminal only when this is false (e.g.
/// headless/SSH with no launcher on PATH).
#[cfg(feature = "audio")]
fn open_in_browser(url: &str) -> bool {
    for launcher in ["xdg-open", "open", "wslview"] {
        if std::process::Command::new(launcher)
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
        {
            return true;
        }
    }
    false
}

enum MenuAction {
    Close,
    Quit,
}

fn interpolate_messages(
    messages: Value,
    inserts: &Map<String, Value>,
    ctx: &ProgramLoadContext,
) -> Result<Vec<Map<String, Value>>> {
    if let Some(s) = messages.as_str() {
        if let Some(key) = get_simple_insertkey(s) {
            let val = get_interpdata(inserts, &key, ctx, true)?;
            return interpolate_messages(val, inserts, ctx);
        }
    }
    let arr = messages
        .as_array()
        .ok_or_else(|| anyhow!("chat.messages must be array or interpolated array"))?;
    let mut out = Vec::new();
    for (index, msg) in arr.iter().enumerate() {
        let obj = msg
            .as_object()
            .ok_or_else(|| anyhow!("chat message must be an object, got: {msg}"))?;
        // A message is rebuilt from a fixed set of keys, so anything else would be silently dropped
        // on the way to the model — `rule = user` looking like it worked while the turn structure
        // was quietly wrong. Name it instead.
        for key in obj.keys() {
            if !crate::analyzer::CHAT_MESSAGE_KEYS.contains(&key.as_str()) {
                return Err(anyhow!(
                    "chat message {}: unrecognized key '{key}'. Valid keys: {}.",
                    index + 1,
                    crate::analyzer::CHAT_MESSAGE_KEYS.join(", ")
                ));
            }
        }
        // Whose turn a message belongs to cannot be inferred from its text, and guessing 'user'
        // silently rewrites the conversation the program meant to send.
        let role = obj.get("role").and_then(Value::as_str).ok_or_else(|| {
            anyhow!(
                "chat message {} has no 'role'. Every message needs one (system, user, assistant, \
                 or tool).",
                index + 1
            )
        })?;
        let mut m = Map::new();
        m.insert("role".to_string(), Value::String(role.to_string()));
        // Resolve the message content into wire shape: a plain string, or a content-block array
        // when images are present. Content arrives either as a live template string (`chat.messages`
        // is held back from the task's recursive interpolation, so its `{...}` resolve here) or, when
        // a lone `{blob}` was stored into the message earlier, as an already-resolved blob or
        // rich-text value. Each is turned into content blocks. A non-string, non-blob, non-rich-text
        // value (a bare list, an object, a number) cannot be a message body and is an error — it is
        // never silently dropped.
        match obj.get("content") {
            Some(Value::String(s)) => {
                m.insert(
                    "content".to_string(),
                    interpolate_chat_content(s, inserts, ctx)?,
                );
            }
            Some(v) if crate::blob::is_ref(v) => {
                m.insert("content".to_string(), chat_content_from_parts(vec![v.clone()])?);
            }
            Some(v) if crate::interp::is_rich_text(v) => {
                let parts = crate::interp::rich_text_parts(v).unwrap_or_default();
                m.insert("content".to_string(), chat_content_from_parts(parts)?);
            }
            // No content key, or an explicit null: legitimate only for an assistant tool-call turn
            // (handled by the tool_calls fallback below). Anything else falls through to the error.
            None | Some(Value::Null) => {}
            Some(other) => {
                return Err(anyhow!(
                    "chat message content must be text or an image, got: {other}"
                ));
            }
        }
        // An assistant turn's own prior thinking, fed back so a reasoning model can see what it
        // already worked out. Program-side the key is `reasoning`, matching what `chat` returns, so
        // a turn round-trips as `(content = c, reasoning = r) = chat(...)` then
        // `(role = assistant, content = {c}, reasoning = {r})`. On the wire it is
        // `reasoning_content` — the field the chat templates actually read, and the same one the
        // engine parses out of streamed deltas. An empty reasoning is dropped rather than sent as
        // an empty thought, since a non-thinking model yields `""` there.
        if let Some(reasoning) = obj.get("reasoning") {
            let text = match reasoning {
                Value::String(s) => interpolate_chat_content(s, inserts, ctx)?,
                other => recursive_interpolate(inserts, other.clone(), ctx, true)?,
            };
            match text {
                Value::String(s) if !s.trim().is_empty() => {
                    m.insert("reasoning_content".to_string(), Value::String(s));
                }
                Value::String(_) => {}
                other => {
                    return Err(anyhow!(
                        "chat message {}: 'reasoning' must be text, got: {other}",
                        index + 1
                    ));
                }
            }
        }
        // A `role: tool` result message ties its output back to the assistant's call id.
        if let Some(id) = obj.get("tool_call_id") {
            let resolved = recursive_interpolate(inserts, id.clone(), ctx, true)?;
            m.insert(
                "tool_call_id".to_string(),
                crate::interp::recursive_unescape(resolved),
            );
        }
        // An assistant turn that called tools carries them in program shape `[(id, name, arguments)]`;
        // convert to the OpenAI wire shape on the way out.
        if let Some(calls) = obj.get("tool_calls") {
            let resolved = recursive_interpolate(inserts, calls.clone(), ctx, true)?;
            m.insert("tool_calls".to_string(), program_tool_calls_to_wire(&resolved));
        }
        // Every wire message needs a content field. An assistant turn that only calls tools carries
        // no text and uses null; a message with neither content nor tool calls is malformed.
        if !m.contains_key("content") {
            if m.contains_key("tool_calls") {
                m.insert("content".to_string(), Value::Null);
            } else {
                return Err(anyhow!(
                    "chat message (role '{role}') has neither content nor tool_calls"
                ));
            }
        }
        out.push(m);
    }
    Ok(out)
}

/// Converts program-shape tool calls `[(id, name, arguments)]` to the OpenAI wire shape
/// `[{id, type:"function", function:{name, arguments:"<json string>"}}]`. `arguments` is unescaped
/// (the model must see literal braces) and re-serialized to the JSON string the API expects; a
/// string `arguments` (already JSON, or an `Error: …` marker) passes through verbatim.
fn program_tool_calls_to_wire(value: &Value) -> Value {
    let Some(arr) = value.as_array() else {
        return value.clone();
    };
    Value::Array(
        arr.iter()
            .map(|call| {
                let id = crate::interp::recursive_unescape(
                    call.get("id").cloned().unwrap_or(Value::String(String::new())),
                );
                let name = call.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                let arguments = call
                    .get("arguments")
                    .cloned()
                    .unwrap_or(Value::Object(Map::new()));
                let args_str = match crate::interp::recursive_unescape(arguments) {
                    Value::String(s) => s,
                    other => serde_json::to_string(&other).unwrap_or_else(|_| "{}".to_string()),
                };
                json!({
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": args_str }
                })
            })
            .collect(),
    )
}

/// Turns the model's reassembled tool calls into the program-facing list of
/// `(id, name, arguments)` objects. `arguments` is parsed from the model's raw JSON string into an
/// object; a missing/empty payload becomes an empty object, and malformed JSON (or a non-object
/// top level) becomes an `Error: …` string the program can test with `?( 'Error: *' : … )`. The
/// returned value is plain (unescaped) — the caller brace-escapes the whole envelope.
fn tool_calls_to_value(tool_calls: &[crate::chat::ToolCall]) -> Value {
    Value::Array(
        tool_calls
            .iter()
            .map(|call| {
                let arguments = parse_tool_arguments(&call.arguments);
                let mut obj = Map::new();
                obj.insert("id".to_string(), Value::String(call.id.clone()));
                obj.insert("name".to_string(), Value::String(call.name.clone()));
                obj.insert("arguments".to_string(), arguments);
                Value::Object(obj)
            })
            .collect(),
    )
}

fn parse_tool_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        return Value::Object(Map::new());
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) => crate::common::from_json(value),
        Ok(_) => Value::String(format!(
            "{ERROR_PREFIX}tool call arguments were not a JSON object: {raw}"
        )),
        Err(e) => Value::String(format!("{ERROR_PREFIX}invalid tool call arguments JSON: {e}")),
    }
}

/// Bind the leaf keys of a destructuring `pattern` against a produced `value`, collecting
/// `(key, value)` pairs to write. A shape mismatch returns a human-readable description of what
/// the pattern expected versus what the value actually is — surfaced to the program as a runtime
/// error (a shape mismatch is a contract bug, not an expected runtime condition).
fn destructure_bind(
    pattern: &Value,
    value: &Value,
    out: &mut Vec<(String, Value)>,
) -> std::result::Result<(), String> {
    if let Some(name) = pattern.get("__bind__").and_then(Value::as_str) {
        out.push((name.to_string(), value.clone()));
        return Ok(());
    }
    if let Some(elems) = pattern.get("__list__").and_then(Value::as_array) {
        let arr = value.as_array().ok_or_else(|| {
            format!("expected a list `[…]`, but got {}", describe_shape(value))
        })?;
        return destructure_list(elems, arr, out);
    }
    if let Some(fields) = pattern.get("__obj__").and_then(Value::as_object) {
        let obj = value.as_object().ok_or_else(|| {
            format!("expected an object `(…)`, but got {}", describe_shape(value))
        })?;
        let rest = fields.contains_key(crate::common::OBJECT_PATTERN_REST);
        let named: Vec<&String> = fields.keys().filter(|k| *k != crate::common::OBJECT_PATTERN_REST).collect();
        if !rest && obj.len() != named.len() {
            return Err(format!(
                "expected an object with exactly the keys ({}), but got {}; add `++` to allow others",
                named.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(", "),
                describe_shape(value)
            ));
        }
        for (key, subpattern) in fields {
            if key == crate::common::OBJECT_PATTERN_REST {
                continue;
            }
            let field = obj.get(key).ok_or_else(|| {
                format!(
                    "expected an object with key `{key}`, but got {}",
                    describe_shape(value)
                )
            })?;
            destructure_bind(subpattern, field, out)?;
        }
        return Ok(());
    }
    Err(format!("invalid destructuring pattern: {pattern}"))
}

fn destructure_list(
    elems: &[Value],
    arr: &[Value],
    out: &mut Vec<(String, Value)>,
) -> std::result::Result<(), String> {
    match elems.iter().position(|e| e.get("__rest__").is_some()) {
        None => {
            if elems.len() != arr.len() {
                return Err(format!(
                    "expected a list of {} element(s), but got a list of {}",
                    elems.len(),
                    arr.len()
                ));
            }
            for (pat, item) in elems.iter().zip(arr) {
                destructure_bind(pat, item, out)?;
            }
            Ok(())
        }
        Some(rest_at) => {
            let head = &elems[..rest_at];
            let tail = &elems[rest_at + 1..];
            let fixed = head.len() + tail.len();
            if arr.len() < fixed {
                return Err(format!(
                    "expected a list of at least {fixed} element(s) (a `**` spans the rest), but got a list of {}",
                    arr.len()
                ));
            }
            for (pat, item) in head.iter().zip(&arr[..head.len()]) {
                destructure_bind(pat, item, out)?;
            }
            let tail_start = arr.len() - tail.len();
            for (pat, item) in tail.iter().zip(&arr[tail_start..]) {
                destructure_bind(pat, item, out)?;
            }
            Ok(())
        }
    }
}

/// A short human description of a value's shape, for destructuring mismatch errors.
fn describe_shape(value: &Value) -> String {
    match value {
        Value::Null => unreachable!("{}", crate::common::NO_NULL),
        Value::Array(arr) => format!("a list of {}", arr.len()),
        Value::Object(_) if crate::blob::is_ref(value) => "a blob".to_string(),
        Value::Object(_) if crate::interp::is_rich_text(value) => "rich text".to_string(),
        Value::Object(o) => {
            let keys: Vec<&str> = o.keys().map(String::as_str).collect();
            format!("an object with keys ({})", keys.join(", "))
        }
        Value::String(_) | Value::Number(_) | Value::Bool(_) => "a string".to_string(),
    }
}

#[derive(Clone)]
enum Io {
    Ui(UiCommandHandle),
    Agent(Arc<Mutex<AgentIo>>),
}

impl Io {
    async fn write(&self, text: String) {
        match self {
            Io::Ui(ui) => ui.write(text),
            Io::Agent(agent) => {
                agent.lock().await.write(text);
            }
        }
    }
    async fn clear(&self) {
        match self {
            Io::Ui(ui) => ui.clear(),
            Io::Agent(agent) => {
                agent.lock().await.clear();
            }
        }
    }
    /// Mark a streamed generation that was cancelled mid-flight (e.g. it lost a `|` race), so the
    /// transcript shows its output was cut short rather than ending naturally.
    async fn mark_interrupted(&self) {
        if let Io::Agent(agent) = self {
            agent.lock().await.mark_interrupted();
        }
    }
    async fn set_output(&self, text: String) {
        match self {
            Io::Ui(ui) => ui.set_output(text),
            // Agent mode keeps an append-only transcript; the re-anchor is a TUI concern and the
            // committed text already streamed through `write`, so there is nothing to do here.
            Io::Agent(_) => {}
        }
    }
    async fn flush_output(&self) {
        match self {
            Io::Ui(ui) => ui.flush_output(),
            Io::Agent(_) => {}
        }
    }
    async fn user_input(
        &self,
        prompt: String,
        default: String,
        allow_menu_toggle: bool,
    ) -> Result<String> {
        match self {
            Io::Ui(ui) => ui.user_input(prompt, default, allow_menu_toggle).await,
            Io::Agent(agent) => agent.lock().await.user_input(prompt, default),
        }
    }
    async fn user_edit(&self, text: String) -> Result<String> {
        match self {
            Io::Ui(ui) => ui.user_edit(text).await,
            Io::Agent(agent) => agent.lock().await.user_edit(text),
        }
    }
    async fn select_index(
        &self,
        options: Vec<String>,
        description: Option<String>,
        allow_menu_toggle: bool,
    ) -> Result<usize> {
        match self {
            Io::Ui(ui) => {
                ui.select_index(options, description, allow_menu_toggle)
                    .await
            }
            Io::Agent(agent) => agent.lock().await.select_index(options, description),
        }
    }
}

/// Carries an input request out of the executor as a control signal. In agent mode, an input
/// builtin with no queued answer returns `NeedsInput` instead of blocking, and it propagates up
/// like `cancelled`: a `parallel_wait` only surfaces it once its other branches have completed, and
/// a `parallel_race` ignores it unless every branch needs input. So the program halts only when
/// supplying my input is the single thing left to do. `run_program` catches it, serializes the
/// session, and exits; the next invocation resumes from exactly there.
#[derive(Debug, Clone)]
struct InputRequest {
    kind: String,
    prompt: Option<String>,
    choices: Option<Vec<String>>,
    item: Option<String>,
}

impl InputRequest {
    fn to_json(&self) -> Value {
        json!({
            "kind": self.kind,
            "prompt": self.prompt,
            "choices": self.choices,
            "item": self.item,
        })
    }
}

#[derive(Debug)]
struct NeedsInput(InputRequest);

impl std::fmt::Display for NeedsInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "awaiting agent input ({})", self.0.kind)
    }
}

impl std::error::Error for NeedsInput {}

fn needs_input(err: &anyhow::Error) -> Option<&InputRequest> {
    err.downcast_ref::<NeedsInput>().map(|n| &n.0)
}

/// Headless IO for agent mode. It never blocks or polls: it accumulates the entire printed
/// transcript (append-only — `clear()` and interrupted streams leave markers, nothing is erased)
/// and answers at most one input request (the answer this invocation was given). A further request
/// returns `NeedsInput`, which becomes the halt. There is deliberately no "screen"; rendering the
/// terminal is `terminal_capture`'s concern, orthogonal to driving the program.
struct AgentIo {
    transcript: String,
    queued: std::collections::VecDeque<String>,
}

impl AgentIo {
    fn new(transcript_seed: String, answer: Option<String>) -> Self {
        Self {
            transcript: transcript_seed,
            queued: answer.into_iter().collect(),
        }
    }
    fn write(&mut self, text: String) {
        self.transcript.push_str(&text);
    }
    fn clear(&mut self) {
        self.transcript.push_str("\n[clear]\n");
    }
    fn mark_interrupted(&mut self) {
        self.transcript.push_str("\n[interrupted]\n");
    }
    fn transcript(&self) -> &str {
        &self.transcript
    }
    fn user_input(&mut self, prompt: String, default: String) -> Result<String> {
        match self.queued.pop_front() {
            Some(answer) => {
                // Echo prompt + answer into the transcript so the record reads like a real session.
                self.transcript.push_str(&format!("{prompt}{answer}\n"));
                Ok(answer.trim_end_matches('\n').to_string())
            }
            None => Err(NeedsInput(InputRequest {
                kind: "user_input".into(),
                prompt: Some(prompt),
                choices: None,
                // The pre-filled text, so a driver answering this request starts where the terminal
                // user would — the same role `item` plays for `user_edit`.
                item: Some(default).filter(|d| !d.is_empty()),
            })
            .into()),
        }
    }
    fn user_edit(&mut self, item: String) -> Result<String> {
        match self.queued.pop_front() {
            // The supplied answer replaces the edited item wholesale.
            Some(answer) => Ok(answer),
            None => Err(NeedsInput(InputRequest {
                kind: "user_edit".into(),
                prompt: None,
                choices: None,
                item: Some(item),
            })
            .into()),
        }
    }
    fn select_index(&mut self, options: Vec<String>, description: Option<String>) -> Result<usize> {
        match self.queued.pop_front() {
            Some(answer) => {
                let text = answer.trim();
                if let Ok(n) = text.parse::<usize>() {
                    if (1..=options.len()).contains(&n) {
                        return Ok(n - 1);
                    }
                }
                if let Some(idx) = options.iter().position(|o| o == text) {
                    return Ok(idx);
                }
                if options.is_empty() {
                    return Ok(0);
                }
                Err(anyhow!(
                    "agent: '{text}' is not a valid choice (expected 1..{} or an option's text)",
                    options.len()
                ))
            }
            None => Err(NeedsInput(InputRequest {
                kind: "user_choice".into(),
                prompt: description,
                choices: Some(options),
                item: None,
            })
            .into()),
        }
    }
}

/// Agent-mode session state: a single JSON file (the `--session` path). It records which program to
/// resume, the serialized engine state, the accumulated transcript, and the pending request, so a
/// later `--session FILE --input ...` invocation can pick up exactly where this one halted.
fn read_session(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_session(path: &Path, payload: &Value) -> Result<()> {
    // write_json_atomically creates the parent directory as needed.
    write_json_atomically(path, payload)
}

/// The program (and its args) a session is driving, so a `--session FILE` continue/peek call knows
/// what to resume without being told the path again.
pub fn session_program(path: &Path) -> Option<(PathBuf, Vec<String>)> {
    let session = read_session(path)?;
    let program = session.get("program").and_then(Value::as_str)?;
    let args = session
        .get("args")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    Some((PathBuf::from(program), args))
}

/// Discard any existing session file, so starting a program there begins fresh rather than resuming
/// a stale one.
pub fn reset_session(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Print the session's current transcript + pending request without running anything (a peek).
pub fn agent_peek(path: &Path) -> Result<()> {
    match read_session(path) {
        Some(session) => {
            let transcript = session
                .get("transcript")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            print_agent_turn(&transcript, &session);
            Ok(())
        }
        None => Err(anyhow!("no session found at {}", path.display())),
    }
}

/// Print what this invocation produced: the new transcript text, then either the pending input
/// request, a completion notice, or the error.
fn print_agent_turn(delta: &str, session: &Value) {
    use std::io::Write;
    print!("{delta}");
    match session.get("status").and_then(Value::as_str).unwrap_or("") {
        "awaiting_input" => {
            if let Some(req) = session.get("request") {
                print_request(req);
            }
        }
        "done" => println!("\n\n[program finished]"),
        "error" => println!(
            "\n\n[error] {}",
            session.get("error").and_then(Value::as_str).unwrap_or("")
        ),
        _ => {}
    }
    let _ = std::io::stdout().flush();
}

fn print_request(req: &Value) {
    let kind = req.get("kind").and_then(Value::as_str).unwrap_or("input");
    println!("\n\n──── awaiting {kind} (continue with --input) ────");
    if let Some(prompt) = req.get("prompt").and_then(Value::as_str) {
        if !prompt.is_empty() {
            println!("{prompt}");
        }
    }
    if let Some(item) = req.get("item").and_then(Value::as_str) {
        // `item` is the text the request starts from: what `user_edit` opens, or what `user_input`
        // pre-filled. A pre-fill is short enough to show; an edited document is not.
        if req.get("kind").and_then(Value::as_str) == Some("user_input") {
            println!("(pre-filled with {item:?}; your --input replaces it)");
        } else {
            println!("(editing {} chars; your --input replaces it)", item.len());
        }
    }
    if let Some(choices) = req.get("choices").and_then(Value::as_array) {
        for (i, c) in choices.iter().enumerate() {
            if let Some(s) = c.as_str() {
                println!("  {}. {}", i + 1, s);
            }
        }
    }
}

fn write_json_atomically(path: &Path, payload: &Value) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("agent_output");
    let tmp_name = format!(".{stem}.tmp.{}.{}", std::process::id(), random::<u64>());
    let tmp_path = parent.join(tmp_name);
    let encoded = serde_json::to_vec_pretty(payload)?;
    if let Err(err) = fs::write(&tmp_path, encoded) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use tokio::time::{Duration, sleep};

    #[test]
    fn destructure_binds_object_list_and_variadic() {
        // ( exit_code = code, stdout = out ++ ) allows stderr; [ first, ++, last ] spans the middle.
        let pattern = json!({"__obj__": {
            "exit_code": {"__bind__": "code"},
            "stdout": {"__bind__": "out"},
            crate::common::OBJECT_PATTERN_REST: true,
        }});
        let value = json!({"exit_code": "0", "stdout": "hi", "stderr": "x"});
        let mut binds = Vec::new();
        destructure_bind(&pattern, &value, &mut binds).unwrap();
        let exact = json!({"__obj__": {"exit_code": {"__bind__": "code"}}});
        assert!(destructure_bind(&exact, &value, &mut Vec::new()).unwrap_err().contains("add `++`"));
        assert_eq!(binds, vec![("code".into(), json!("0")), ("out".into(), json!("hi"))]);

        let pattern = json!({"__list__": [
            {"__bind__": "first"}, {"__rest__": true}, {"__bind__": "last"},
        ]});
        let mut binds = Vec::new();
        destructure_bind(&pattern, &json!(["a", "b", "c", "d"]), &mut binds).unwrap();
        assert_eq!(binds, vec![("first".into(), json!("a")), ("last".into(), json!("d"))]);
    }

    #[test]
    fn destructure_mismatch_reports_expected_and_actual() {
        let pattern = json!({"__list__": [{"__bind__": "a"}, {"__bind__": "b"}]});
        let err = destructure_bind(&pattern, &json!(["x", "y", "z"]), &mut Vec::new()).unwrap_err();
        assert!(err.contains("list of 2"), "{err}");
        assert!(err.contains("list of 3"), "{err}");

        let pattern = json!({"__obj__": {"missing": {"__bind__": "x"}}});
        let err = destructure_bind(&pattern, &json!({"name": "a"}), &mut Vec::new()).unwrap_err();
        assert!(err.contains("key `missing`"), "{err}");
    }

    #[test]
    fn tool_arguments_parse_to_object_or_error_string() {
        let calls = vec![
            crate::chat::ToolCall {
                id: "c1".into(),
                name: "shell".into(),
                arguments: "{\"command\":\"ls\"}".into(),
            },
            crate::chat::ToolCall {
                id: "c2".into(),
                name: "broken".into(),
                arguments: "{not json".into(),
            },
        ];
        let value = tool_calls_to_value(&calls);
        let arr = value.as_array().unwrap();
        assert_eq!(arr[0]["arguments"], json!({"command": "ls"}));
        let err = arr[1]["arguments"].as_str().unwrap();
        assert!(err.starts_with(ERROR_PREFIX), "{err}");
    }

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            _ => panic!("expected JSON object"),
        }
    }

    #[test]
    fn match_no_match_error_mentions_line_and_patterns() {
        let task = object(json!({
            "cmd": "match",
            "line": 42,
        }));
        let cases = vec![
            json!({"pattern": "yes", "tasks": []}),
            json!({"pattern": "no", "tasks": []}),
        ];

        let err = no_match_error(&task, "maybe", &cases).to_string();

        assert!(err.contains("line 42"));
        assert!(err.contains("match subject resolved to 'maybe'"));
        assert!(err.contains("Branch patterns: yes, no"));
    }

    #[tokio::test]
    async fn match_stringifies_booleans_in_the_subject() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"flag": false}
        })))));
        let task = object(json!({
            "cmd": "match",
            "line": 7,
            "text": "{flag}",
            "cases": [
                {
                    "pattern": "false",
                    "tasks": [{"assign": true, "output_name": "matched", "item": "yes"}]
                }
            ]
        }));

        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("match should stringify the boolean subject");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("matched"), Some(&json!("yes")));
    }

    #[tokio::test]
    async fn match_subject_with_an_undefined_key_errors() {
        // No lenient contexts: an unassigned key in a match subject is a hard error, not "".
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({"inserts": {}})))));
        let task = object(json!({
            "cmd": "match",
            "line": 7,
            "text": "{missing}",
            "cases": [{"pattern": "*", "tasks": []}]
        }));

        let err = run_test_task(state, task, HashMap::new(), HashMap::new())
            .await
            .expect_err("an undefined match subject must error");
        assert!(err.to_string().contains("undefined key 'missing'"));
    }

    #[tokio::test]
    async fn display_output_mirror_diverges_from_stored_through_scopes() {
        // The transcript keeps two forms: `output` (placeholders, for save/agent) and the
        // `display_output` mirror (image escapes, for the live UI repaint on menu open/close). They
        // must stay in lockstep through plain appends and across a scope's inherit + commit, so the
        // menu re-sync (which reads the mirror) never turns a committed image into a placeholder.
        let root = Arc::new(Mutex::new(State::from_default(&object(json!({"inserts": {}})))));
        append_state_output(root.clone(), "[image: a.png]", "<IMGa>").await;
        {
            let st = root.lock().await;
            assert_eq!(st.get_output(), "[image: a.png]");
            assert_eq!(st.get_display_output(), "<IMGa>");
        }

        // A scope inherits the mirror, appends, and commits both forms back to the parent.
        let child = scoped_state_from_parent(root.clone(), &[], &[], false).await;
        assert_eq!(child.lock().await.get_display_output(), "<IMGa>");
        append_state_output(child.clone(), " [image: b.png]", " <IMGb>").await;
        commit_scoped_state(root.clone(), child, &[]).await.unwrap();

        let st = root.lock().await;
        assert_eq!(st.get_output(), "[image: a.png] [image: b.png]");
        assert_eq!(st.get_display_output(), "<IMGa> <IMGb>");
    }

    #[tokio::test]
    async fn goto_unwinds_out_of_a_loop_as_a_propagated_outcome() {
        // A `goto` whose target is not a label of the loop body breaks the (otherwise infinite)
        // loop and surfaces as a `Goto` outcome for the enclosing scope to resolve. If it did not
        // propagate, this test would hang.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({"inserts": {}})))));
        let task = object(json!({
            "cmd": "declared_proc",
            "loop": true,
            "tasks": [
                {"assign": true, "output_name": "ran", "item": "yes"},
                {"cmd": "goto", "name": "done"}
            ]
        }));

        let outcome = run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("loop with goto should run");

        match outcome {
            TaskOutcome::Goto(target) => assert_eq!(target, "done"),
            other => panic!("expected Goto(\"done\"), got {other:?}"),
        }
        // The body ran before the goto fired.
        assert_eq!(state.lock().await.inserts().get("ran"), Some(&json!("yes")));
    }

    fn matches(pattern: Value, subject: Value) -> Option<Vec<Value>> {
        let mut caps = Vec::new();
        structural_match(&pattern, &subject, &mut caps).then_some(caps)
    }

    #[test]
    fn tilde_matches_only_an_undefined_subject() {
        // `~` matches the undefined sentinel and nothing else; a defined subject never matches `~`.
        assert_eq!(matches(json!("~"), undefined_subject()), Some(vec![]));
        assert_eq!(matches(json!("~"), json!("")), None);
        assert_eq!(matches(json!("~"), json!("x")), None);
    }

    #[test]
    fn an_undefined_subject_matches_only_tilde() {
        // Neither `*` nor a literal catches the undefined sentinel — only `~` does, so a failed
        // lookup falls through every ordinary rule.
        assert_eq!(matches(json!("*"), undefined_subject()), None);
        assert_eq!(matches(json!("x"), undefined_subject()), None);
    }

    #[test]
    fn structural_match_captures_blob_through_sentinel_fast_path() {
        // A blob embedded in text is matched by encoding it as a sentinel and running the fast
        // string matcher; the captured `*` must come back as the real blob, never a string.
        let blob = crate::blob::Ref::new("/img/a.png", Some("image/png".to_string())).to_value();
        let subject = crate::interp::parts_to_value(vec![json!("x"), blob.clone(), json!("z")]);

        // A `*` spanning exactly the blob yields a bare blob.
        assert_eq!(matches(json!("x*z"), subject.clone()), Some(vec![blob.clone()]));

        // A `*` spanning the blob plus trailing text yields rich text carrying the blob.
        assert_eq!(
            matches(json!("x*"), subject),
            Some(vec![crate::interp::parts_to_value(vec![blob.clone(), json!("z")])])
        );

        // A literal pattern char can never match the blob (only `*` can).
        assert_eq!(matches(json!("xyz"), crate::interp::parts_to_value(vec![json!("x"), blob, json!("z")])), None);
    }

    #[test]
    fn structural_match_handles_lists_strings_and_captures() {
        // Empty list matches only an empty list.
        assert_eq!(matches(json!([]), json!([])), Some(vec![]));
        assert_eq!(matches(json!([]), json!(["x"])), None);

        // `*` element captures the whole element; fixed element must match.
        assert_eq!(matches(json!(["*", "b"]), json!(["a", "b"])), Some(vec![json!("a")]));
        assert_eq!(matches(json!(["*", "b"]), json!(["a", "c"])), None);

        // A `*` element can capture a list, preserving its type.
        assert_eq!(matches(json!(["*"]), json!([["x"]])), Some(vec![json!(["x"])]));

        // Nested structure matches by shape.
        assert_eq!(matches(json!([[], [[[]]]]), json!([[], [[[]]]])), Some(vec![]));

        // Bare `*` is the universal fallback and captures the subject.
        assert_eq!(matches(json!("*"), json!(["whatever"])), Some(vec![json!(["whatever"])]));

        // String pattern matches a string subject by wildcard; shapes must agree.
        assert_eq!(matches(json!("x*z"), json!("xyz")), Some(vec![json!("y")]));
        assert_eq!(matches(json!(["a"]), json!("a")), None);
        assert_eq!(matches(json!("a"), json!(["a"])), None);
    }

    #[test]
    fn structural_match_variadic_rest() {
        // `**` captures the trailing items as a list: head=`*`, tail=`**`.
        assert_eq!(
            matches(json!(["*", "**"]), json!(["a", "b", "c"])),
            Some(vec![json!("a"), json!(["b", "c"])])
        );
        // It can capture an empty rest.
        assert_eq!(
            matches(json!(["*", "**"]), json!(["a"])),
            Some(vec![json!("a"), json!([])])
        );
        // `**` in the middle: fixed elements bind from both ends.
        assert_eq!(
            matches(json!(["a", "**", "z"]), json!(["a", "m", "n", "z"])),
            Some(vec![json!(["m", "n"])])
        );
        // Too few items for the fixed elements around `**` is no match.
        assert_eq!(matches(json!(["a", "**", "z"]), json!(["a"])), None);
        // A leading `**` captures everything before a fixed tail.
        assert_eq!(
            matches(json!(["**", "z"]), json!(["x", "y", "z"])),
            Some(vec![json!(["x", "y"])])
        );
    }

    #[test]
    fn structural_match_objects_and_nesting() {
        // Object pattern binds each key's sub-pattern; captures come in source (declaration)
        // order, so `(b = *, a = *)` binds b first.
        assert_eq!(
            matches(json!({"b": "*", "a": "*"}), json!({"a": "1", "b": "2"})),
            Some(vec![json!("2"), json!("1")])
        );
        // Exact: an extra subject key is no match, unless the pattern has a `**` entry, which
        // captures nothing.
        assert_eq!(matches(json!({"a": "*"}), json!({"a": "1", "b": "2"})), None);
        assert_eq!(
            matches(
                json!({"a": "*", crate::common::OBJECT_PATTERN_REST: true}),
                json!({"a": "1", "b": "2"})
            ),
            Some(vec![json!("1")])
        );
        // A missing pattern key is no match.
        assert_eq!(matches(json!({"z": "*"}), json!({"a": "1"})), None);
        // A literal value inside an object must match exactly.
        assert_eq!(matches(json!({"a": "x"}), json!({"a": "x"})), Some(vec![]));
        assert_eq!(matches(json!({"a": "x"}), json!({"a": "y"})), None);
        // Object pattern only matches an object subject.
        assert_eq!(matches(json!({"a": "*"}), json!("scalar")), None);
        assert_eq!(matches(json!({"a": "*"}), json!(["a"])), None);
        // Arbitrary nesting: objects inside lists, lists inside objects, with `**`. Captures come
        // in source order, so the object's `name` (written first) binds before `args`.
        assert_eq!(
            matches(
                json!([{"name": "*", "args": ["*", "**"]}, "**"]),
                json!([{"name": "shell", "args": ["ls", "-l", "-a"]}, {"x": "y"}])
            ),
            Some(vec![
                json!("shell"),                // name -> `*`
                json!("ls"),                   // args -> first element `*`
                json!(["-l", "-a"]),           // args -> `**`
                json!([{"x": "y"}]),           // outer `**`
            ])
        );
    }

    #[tokio::test]
    async fn match_binds_list_capture_with_preserved_type() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"foo": [["x"], "b"]}
        })))));
        let task = object(json!({
            "cmd": "match",
            "line": 1,
            "text": "{foo}",
            "cases": [
                {
                    "pattern": ["*", "b"],
                    "tasks": [{"assign": true, "output_name": "got", "item": "{1}"}]
                }
            ]
        }));

        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("list pattern with capture should match");

        let st = state.lock().await;
        // `{1}` captured the first element, a list, and kept its type.
        assert_eq!(st.inserts().get("got"), Some(&json!(["x"])));
        // The capture key does not leak past the branch.
        assert_eq!(st.inserts().get("1"), None);
    }

    #[tokio::test]
    async fn replacement_supports_list_patterns_and_values() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"old": ["x", "y"]}
        })))));
        let task = object(json!({
            "cmd": "replace",
            "line": 1,
            "item": "{old}",
            "output_name": "out",
            "repeat": false,
            "maps": [
                {"pattern": [1, 2, 3], "value": [3, 2, 1]},
                {"pattern": ["*", "*"], "value": ["{2}", "{1}"]}
            ]
        }));

        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("replacement should run");

        // The two-element list matched `[*, *]` and was rebuilt reversed, types intact.
        assert_eq!(state.lock().await.inserts().get("out"), Some(&json!(["y", "x"])));
    }

    #[tokio::test]
    async fn replacement_value_runs_capture_dependent_call() {
        // A function call in a replacement value runs *per match*, with the pattern's captures bound:
        // here `strip(text={1}, chars=H)` reads `{1}` (the whole match) and must produce "i". The call
        // lives in the map's `preludes`, so it sees the capture instead of being hoisted out of scope.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"s": "Hi"}
        })))));
        let task = object(json!({
            "cmd": "replace",
            "line": 1,
            "item": "{s}",
            "output_name": "out",
            "repeat": false,
            "maps": [
                {
                    "pattern": "*",
                    "value": "<{\u{FFFE}call_strip_1}>",
                    "preludes": [
                        {
                            "cmd": "strip",
                            "line": 1,
                            "text": "{1}",
                            "chars": "H",
                            "output_name": "\u{FFFE}call_strip_1"
                        }
                    ]
                }
            ]
        }));

        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("replacement with a per-match call should run");

        assert_eq!(state.lock().await.inserts().get("out"), Some(&json!("<i>")));
    }

    /// Runs `{src} @( … )` over the given subject and returns the flattened result.







    /// Runs a `__replace` over `item` and returns the resulting insert (or the error).
    async fn run_replace(item: Value, maps: Value, repeat: bool) -> Result<Value> {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        let mut task = object(json!({
            "cmd": "replace",
            "line": 1,
            "item": item,
            "output_name": "out",
            "maps": maps,
        }));
        task.insert("repeat".to_string(), json!(repeat));
        run_test_task(state.clone(), task, HashMap::new(), HashMap::new()).await?;
        let st = state.lock().await;
        Ok(st.inserts().get("out").cloned().unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn unbounded_replacement_stops_when_no_rule_matches() {
        // `@@` repeats until the value stops changing, and a value no rule matches is simply done —
        // the subject comes back untouched rather than erroring.
        assert_eq!(
            run_replace(json!("bar"), json!([{"pattern": "nomatch", "value": "xxx"}]), true)
                .await
                .expect("an unmatched subject is left alone"),
            json!("bar")
        );

        // Same once a rewrite has happened: "a" becomes "b", which nothing matches, so it ends there.
        assert_eq!(
            run_replace(json!("a"), json!([{"pattern": "a", "value": "b"}]), true)
                .await
                .expect("the rewrite finishes when nothing matches"),
            json!("b")
        );
    }




    #[test]
    fn build_chat_completion_merges_extra_body() {
        let completion_args = object(json!({
            "model": "test-model",
            "extra_body": {
                "global_only": true,
                "shared": "global"
            }
        }));
        let task = object(json!({
            "cmd": "chat",
            "messages": [],
            "output_name": "out",
            "extra_body": {
                "task_only": "x",
                "shared": "task"
            },
            "temperature": 0.4
        }));

        let merged = build_chat_completion(&task, &completion_args).expect("merge should succeed");
        let extra = merged
            .get("extra_body")
            .and_then(Value::as_object)
            .expect("extra_body should be object");

        assert_eq!(extra.get("global_only"), Some(&json!(true)));
        assert_eq!(extra.get("task_only"), Some(&json!("x")));
        assert_eq!(extra.get("shared"), Some(&json!("task")));
        assert_eq!(merged.get("model"), Some(&json!("test-model")));
        assert_eq!(merged.get("temperature"), Some(&json!(0.4)));
    }

    #[test]
    fn build_chat_completion_keeps_global_extra_body() {
        let completion_args = object(json!({
            "model": "test-model",
            "extra_body": {
                "grammar": "root ::= .*"
            }
        }));
        let task = object(json!({
            "cmd": "chat",
            "messages": [],
            "output_name": "out"
        }));

        let merged = build_chat_completion(&task, &completion_args).expect("merge should succeed");
        let extra = merged
            .get("extra_body")
            .and_then(Value::as_object)
            .expect("extra_body should be object");
        assert_eq!(extra.get("grammar"), Some(&json!("root ::= .*")));
    }

    #[test]
    fn build_chat_completion_deep_merges_nested_extra_body_objects() {
        let completion_args = object(json!({
            "model": "test-model",
            "extra_body": {
                "response_format": {
                    "type": "json_schema",
                    "json_schema": {
                        "name": "schema_a",
                        "strict": true
                    }
                }
            }
        }));
        let task = object(json!({
            "cmd": "chat",
            "messages": [],
            "output_name": "out",
            "extra_body": {
                "response_format": {
                    "json_schema": {
                        "schema": { "type": "object" }
                    }
                }
            }
        }));

        let merged = build_chat_completion(&task, &completion_args).expect("merge should succeed");
        let extra = merged
            .get("extra_body")
            .and_then(Value::as_object)
            .expect("extra_body should be object");
        let response = extra
            .get("response_format")
            .and_then(Value::as_object)
            .expect("response_format should be object");
        let json_schema = response
            .get("json_schema")
            .and_then(Value::as_object)
            .expect("json_schema should be object");

        assert_eq!(response.get("type"), Some(&json!("json_schema")));
        assert_eq!(json_schema.get("name"), Some(&json!("schema_a")));
        assert_eq!(json_schema.get("strict"), Some(&json!(true)));
        assert_eq!(
            json_schema.get("schema"),
            Some(&json!({ "type": "object" }))
        );
    }

    #[test]
    fn build_chat_completion_rejects_invalid_task_extra_body() {
        let completion_args = object(json!({
            "model": "test-model"
        }));
        let task = object(json!({
            "cmd": "chat",
            "messages": [],
            "output_name": "out",
            "extra_body": "bad"
        }));

        let err = build_chat_completion(&task, &completion_args)
            .expect_err("task extra_body must reject non-object values");
        assert!(
            err.to_string()
                .contains("chat.extra_body must be an object")
        );
    }

    #[test]
    fn build_chat_completion_rejects_invalid_global_extra_body() {
        let completion_args = object(json!({
            "model": "test-model",
            "extra_body": "bad"
        }));
        let task = object(json!({
            "cmd": "chat",
            "messages": [],
            "output_name": "out"
        }));

        let err = build_chat_completion(&task, &completion_args)
            .expect_err("completion_args.extra_body must reject non-object values");
        assert!(
            err.to_string()
                .contains("completion_args.extra_body must be an object")
        );
    }

    #[test]
    fn build_chat_completion_ignores_prompt_shorthand_fields() {
        let completion_args = object(json!({
            "model": "test-model"
        }));
        let task = object(json!({
            "cmd": "chat",
            "prompt": "Hello {name}",
            "system": "You are terse.",
            "output_name": "out",
            "temperature": 0.2
        }));

        let merged = build_chat_completion(&task, &completion_args).expect("merge should succeed");
        assert_eq!(merged.get("model"), Some(&json!("test-model")));
        assert_eq!(merged.get("temperature"), Some(&json!(0.2)));
        assert!(!merged.contains_key("prompt"));
        assert!(!merged.contains_key("system"));
    }

    #[test]
    fn build_chat_messages_supports_prompt_shorthand() {
        let task = object(json!({
            "cmd": "chat",
            "system": "You are helping {name}.",
            "prompt": "Say hi to {name}.",
            "output_name": "out"
        }));
        let inserts = object(json!({
            "name": "Ada"
        }));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };

        let messages = build_chat_messages(&task, &inserts, &ctx, &Map::new()).expect("messages should build");
        assert_eq!(
            messages,
            vec![
                object(json!({"role": "system", "content": "You are helping Ada."})),
                object(json!({"role": "user", "content": "Say hi to Ada."})),
            ]
        );
    }

    #[test]
    fn chat_message_with_image_blob_desugars_to_blocks() {
        // A remote image keeps its URL (no file IO), so this exercises the desugar end to end.
        let task = object(json!({
            "cmd": "chat",
            "messages": [{"role": "user", "content": "look {img} ok"}],
            "output_name": "out"
        }));
        let inserts = object(json!({
            "img": {"__ref__": {"uri": "https://example.com/cat.png", "mime": "image/png"}}
        }));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };

        let messages = build_chat_messages(&task, &inserts, &ctx, &Map::new()).expect("messages should build");
        assert_eq!(
            messages,
            vec![object(json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "look "},
                    {"type": "image_url", "image_url": {"url": "https://example.com/cat.png"}},
                    {"type": "text", "text": " ok"}
                ]
            }))]
        );
    }

    #[test]
    fn chat_message_strips_style_keys() {
        // Style keys resolve to ANSI in the text, then are stripped at the chat boundary (the API
        // has no rich text). The model sees clean text.
        let task = object(json!({
            "cmd": "chat",
            "messages": [{"role": "user", "content": "{RED}{BOLD}hi{RESET} there {#FFAA00}friend{RESET}"}],
            "output_name": "out"
        }));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };
        let messages = build_chat_messages(&task, &Map::new(), &ctx, &Map::new())
            .expect("messages should build");
        assert_eq!(
            messages,
            vec![object(json!({"role": "user", "content": "hi there friend"}))]
        );
    }

    #[test]
    fn chat_message_with_a_rich_text_value_splices_its_image() {
        // The image lives inside a stored rich-text value (built earlier by `cap = "...{img}"`),
        // interpolated into the message as `{cap}`. It must splice into image blocks the same way a
        // bare blob does, with the runs merged around the literal message text.
        let task = object(json!({
            "cmd": "chat",
            "messages": [{"role": "user", "content": "intro {cap} end"}],
            "output_name": "out"
        }));
        let inserts = object(json!({
            "cap": {"__text__": [
                "see ",
                {"__ref__": {"uri": "https://example.com/cat.png", "mime": "image/png"}},
                " here"
            ]}
        }));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };

        let messages = build_chat_messages(&task, &inserts, &ctx, &Map::new()).expect("messages should build");
        assert_eq!(
            messages,
            vec![object(json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "intro see "},
                    {"type": "image_url", "image_url": {"url": "https://example.com/cat.png"}},
                    {"type": "text", "text": " here end"}
                ]
            }))]
        );
    }

    #[test]
    fn chat_message_with_a_bare_blob_content_becomes_an_image_block() {
        // The regression: a lone `{opened}` interpolation preserves the raw blob value, so the
        // message's `content` is a blob *object*, not a string. It must still desugar to an image
        // block rather than being dropped (the old code only handled string content).
        let task = object(json!({
            "cmd": "chat",
            "messages": [{
                "role": "tool",
                "tool_call_id": "call_1",
                "content": {"__ref__": {"uri": "https://example.com/cat.png", "mime": "image/png"}}
            }],
            "output_name": "out"
        }));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };

        let messages =
            build_chat_messages(&task, &Map::new(), &ctx, &Map::new()).expect("messages build");
        assert_eq!(
            messages,
            vec![object(json!({
                "role": "tool",
                "tool_call_id": "call_1",
                "content": [
                    {"type": "image_url", "image_url": {"url": "https://example.com/cat.png"}}
                ]
            }))]
        );
    }

    #[test]
    fn chat_message_with_unrepresentable_content_errors() {
        // A bare list (or any non-text, non-image value) cannot be a message body. The engine must
        // reject it loudly rather than silently substituting an empty string.
        let task = object(json!({
            "cmd": "chat",
            "messages": [{"role": "user", "content": ["a", "b"]}],
            "output_name": "out"
        }));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };
        let err = build_chat_messages(&task, &Map::new(), &ctx, &Map::new())
            .expect_err("content that is a bare list must error");
        assert!(err.to_string().contains("content must be text or an image"));
    }

    #[test]
    fn chat_message_without_content_or_tool_calls_errors() {
        let task = object(json!({
            "cmd": "chat",
            "messages": [{"role": "user"}],
            "output_name": "out"
        }));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };
        let err = build_chat_messages(&task, &Map::new(), &ctx, &Map::new())
            .expect_err("a message with neither content nor tool_calls must error");
        assert!(err.to_string().contains("neither content nor tool_calls"));
    }

    #[test]
    fn chat_message_reasoning_goes_out_as_reasoning_content() {
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };
        let inserts = object(json!({"prior": "worked it out"}));
        let build = |messages: Value| {
            let task = object(json!({
                "cmd": "chat", "messages": messages, "output_name": "out"
            }));
            build_chat_messages(&task, &inserts, &ctx, &Map::new())
        };

        // Program-side `reasoning` (what `chat` hands back) becomes wire `reasoning_content`
        // (what the chat templates read), and interpolates like any other message text.
        let out = build(json!([{"role": "assistant", "content": "hi", "reasoning": "{prior}"}]))
            .expect("a message with reasoning should build");
        assert_eq!(
            out,
            vec![object(json!({
                "role": "assistant",
                "content": "hi",
                "reasoning_content": "worked it out",
            }))]
        );

        // A non-thinking model hands back `""`, and replaying that should not send an empty
        // thought — the key is simply absent.
        let out = build(json!([{"role": "assistant", "content": "hi", "reasoning": "  "}]))
            .expect("empty reasoning should build");
        assert_eq!(out, vec![object(json!({"role": "assistant", "content": "hi"}))]);
    }

    #[test]
    fn chat_message_requires_a_role_and_rejects_unknown_keys() {
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };
        let build = |messages: Value| {
            let task = object(json!({
                "cmd": "chat", "messages": messages, "output_name": "out"
            }));
            build_chat_messages(&task, &Map::new(), &ctx, &Map::new())
        };

        // A misspelled key would be dropped on the way to the model, leaving a message whose role
        // was silently invented. Both halves of that are now errors.
        let err = build(json!([{"rule": "user", "content": "hi"}]))
            .expect_err("an unknown message key must error");
        assert!(err.to_string().contains("unrecognized key 'rule'"), "{err}");

        let err = build(json!([{"content": "hi"}, {"role": "user", "content": "ok"}]))
            .expect_err("a message without a role must error");
        assert!(err.to_string().contains("message 1 has no 'role'"), "{err}");

        // The position identifies which message, counting from 1.
        let err = build(json!([{"role": "user", "content": "a"}, {"content": "b"}]))
            .expect_err("a message without a role must error");
        assert!(err.to_string().contains("message 2 has no 'role'"), "{err}");

        // Every key a message legitimately carries still passes.
        build(json!([
            {"role": "assistant", "tool_calls": [{"id": "1", "name": "sh", "arguments": {"c": "ls"}}]},
            {"role": "tool", "tool_call_id": "1", "content": "out"},
            {"role": "user", "content": "hi"},
        ]))
        .expect("a full tool round-trip should build");
    }

    #[test]
    fn chat_message_without_image_stays_a_plain_string() {
        let task = object(json!({
            "cmd": "chat",
            "messages": [{"role": "user", "content": "just text {name}"}],
            "output_name": "out"
        }));
        let inserts = object(json!({"name": "Ada"}));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };
        let messages = build_chat_messages(&task, &inserts, &ctx, &Map::new()).unwrap();
        assert_eq!(
            messages,
            vec![object(json!({"role": "user", "content": "just text Ada"}))]
        );
    }

    #[tokio::test]
    async fn embedded_expressions_evaluate_in_value_position() {
        // Everything that works after an `=` works in an object's value too: a suffix replace, an
        // index, `length`, and a nested call.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"blind": "true", "items": ["a", "b", "c"]}
        })))));
        let task = object(json!({
            "cmd": "print",
            "line": 1,
            "text": {
                "cmd": "list_join",
                "line": 1,
                "__expr": true,
                "list": "{items}",
                "between": "-",
            },
        }));
        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("a call in value position should evaluate");

        // A replace in value position rewrites the subject and leaves the result behind, and the
        // temp it ran through does not linger in the inserts.
        let task = object(json!({
            "assign": true,
            "line": 2,
            "output_name": "out",
            "item": {
                "cmd": "replace",
                "line": 2,
                "__expr": true,
                "item": "{blind}",
                "repeat": false,
                "maps": [
                    {"pattern": "true", "value": "false"},
                    {"pattern": "false", "value": "true"},
                ],
            },
        }));
        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("a replace in value position should evaluate");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("out"), Some(&json!("false")));
        assert!(
            st.inserts().keys().all(|k| !is_generated_insert(k)),
            "the evaluation temp should be cleaned up: {:?}",
            st.inserts().keys().collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn an_error_reports_the_failing_statements_own_line() {
        // A statement nested inside a match branch fails while interpolating its own field. The
        // report must name that statement's line (4), not the enclosing branch/proc line (2) — the
        // interpolation runs before the command dispatch, so it used to escape untagged and let the
        // nearest enclosing task with a line claim it.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"x": "a"}
        })))));
        let task = object(json!({
            "cmd": "match",
            "line": 1,
            "text": "{x}",
            "cases": [{
                "pattern": "a",
                "tasks": [{
                    "cmd": "declared_proc",
                    "line": 2,
                    "tasks": [
                        {"assign": true, "line": 3, "output_name": "p", "item": "ok"},
                        {"assign": true, "line": 4, "output_name": "q", "item": "{nope}"},
                    ],
                }],
            }],
        }));
        let error = run_test_task(state, task, HashMap::new(), HashMap::new())
            .await
            .expect_err("interpolating an undefined key must fail");
        assert!(
            error.to_string().starts_with("line 4:"),
            "expected the failing statement's line, got: {error}"
        );
    }

    #[tokio::test]
    async fn a_block_erases_the_scratch_inserts_it_generated() {
        // Lowering `( a = x ) = ( a = 1 )` parks the right-hand side in `__destructure_1` for the
        // `__destructure` task to read. Once the block is done that name is spent, and a program
        // author must never find it among their own inserts.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        let task = object(json!({
            "cmd": "proc",
            "line": 1,
            "tasks": [
                {"assign": true, "line": 1, "output_name": "\u{FFFE}destructure_1", "item": {"a": "1"}},
                {
                    "cmd": "destructure",
                    "line": 1,
                    "source": "{\u{FFFE}destructure_1}",
                    "pattern": {"__obj__": {"a": {"__bind__": "x"}}},
                },
            ],
        }));
        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("the destructuring should bind");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("x"), Some(&json!("1")));
        assert_eq!(
            st.inserts().keys().collect::<Vec<_>>(),
            vec!["x"],
            "only the program's own insert should remain"
        );
    }

    #[test]
    fn a_log_header_names_the_call_a_temp_stands_for() {
        // The hoisted call's own name is recoverable from the temp, so the header shows it rather
        // than a `__call_…` name that appears nowhere in the source.
        assert_eq!(
            redact_generated_refs("got {\u{FFFE}call_double_2} here"),
            "got {double(…)} here"
        );
        assert_eq!(redact_generated_refs("{\u{FFFE}index_1}-{name}"), "{…}-{name}");
        assert_eq!(redact_generated_refs("{name} plain"), "{name} plain");
    }

    #[test]
    fn generation_args_supply_chat_message_defaults() {
        // A global system prompt plus a per-call prompt: both end up in the conversation.
        let task = object(json!({"cmd": "chat", "prompt": "hi", "output_name": "out"}));
        let defaults = object(json!({"model": "m", "system": "You are terse."}));
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };
        let messages = build_chat_messages(&task, &Map::new(), &ctx, &defaults).unwrap();
        assert_eq!(
            messages,
            vec![
                object(json!({"role": "system", "content": "You are terse."})),
                object(json!({"role": "user", "content": "hi"})),
            ]
        );
    }

    #[test]
    fn a_per_call_message_mode_overrides_inherited_defaults() {
        // The call uses `messages`, so an inherited `prompt`/`system` is dropped wholesale rather
        // than conflicting; and a per-call `prompt`/`system` wins over the global ones.
        let ctx = ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        };
        let defaults = object(json!({"prompt": "global", "system": "global sys"}));

        let with_messages = object(json!({
            "cmd": "chat",
            "messages": [{"role": "user", "content": "explicit"}],
            "output_name": "out"
        }));
        assert_eq!(
            build_chat_messages(&with_messages, &Map::new(), &ctx, &defaults).unwrap(),
            vec![object(json!({"role": "user", "content": "explicit"}))]
        );

        let with_prompt = object(json!({
            "cmd": "chat",
            "prompt": "call prompt",
            "system": "call sys",
            "output_name": "out"
        }));
        assert_eq!(
            build_chat_messages(&with_prompt, &Map::new(), &ctx, &defaults).unwrap(),
            vec![
                object(json!({"role": "system", "content": "call sys"})),
                object(json!({"role": "user", "content": "call prompt"})),
            ]
        );
    }

    #[test]
    fn generation_args_message_keys_do_not_leak_into_request_params() {
        // `system`/`prompt` set globally define the conversation, not request params, so they must
        // not appear as bogus top-level fields in the completion body.
        let task = object(json!({"cmd": "chat", "prompt": "hi", "output_name": "out"}));
        let defaults = object(json!({"model": "m", "system": "sys", "temperature": "1"}));
        let completion = build_chat_completion(&task, &defaults).unwrap();
        assert_eq!(completion.get("model"), Some(&json!("m")));
        assert_eq!(completion.get("temperature"), Some(&json!("1")));
        assert!(!completion.contains_key("system"));
        assert!(!completion.contains_key("prompt"));
    }

    fn sniff_ctx() -> (ProgramLoadContext, PathBuf) {
        let dir = std::env::temp_dir();
        let ctx = ProgramLoadContext {
            program_path: dir.join("p.ie"),
            program_dir: dir.clone(),
            inserts_dir: None,
        };
        (ctx, dir)
    }

    #[tokio::test]
    async fn open_sniffs_extensionless_text_file_as_string() {
        let (ctx, dir) = sniff_ctx();
        let path = dir.join("ie-sniff-text");
        std::fs::write(&path, "plain notes, no extension").unwrap();
        let value = open_resource(path.to_str().unwrap(), None, &ctx)
            .await
            .unwrap();
        assert_eq!(value, json!("plain notes, no extension"));
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn open_keeps_extensionless_binary_as_blob() {
        let (ctx, dir) = sniff_ctx();
        let path = dir.join("ie-sniff-binary");
        std::fs::write(&path, [b'P', b'K', 0u8, 0x03, 0x04]).unwrap(); // NUL -> binary
        let value = open_resource(path.to_str().unwrap(), None, &ctx)
            .await
            .unwrap();
        assert!(crate::blob::is_ref(&value), "expected a blob, got {value:?}");
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn open_treats_mislabeled_image_as_text_by_content() {
        // The reported crash: a file named `.png` whose bytes are actually an HTML page. It has no
        // image signature, so it must open as a string (and be interpolated into the prompt), never
        // be embedded as a broken `image/png` blob.
        let (ctx, dir) = sniff_ctx();
        let path = dir.join("misleading.png");
        let html = "<!DOCTYPE html><html><title>Wikimedia Error</title></html>";
        std::fs::write(&path, html).unwrap();
        let value = open_resource(path.to_str().unwrap(), None, &ctx)
            .await
            .unwrap();
        assert!(
            !crate::blob::is_ref(&value),
            "a mislabeled image must not become a blob, got {value:?}"
        );
        assert_eq!(value, json!(html));
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn open_detects_real_image_without_an_extension() {
        // The flip side: a genuine PNG with no extension is recognized from its magic bytes and
        // labeled image/png — the name is irrelevant in both directions.
        let (ctx, dir) = sniff_ctx();
        let path = dir.join("no-extension-here");
        std::fs::write(&path, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 9, 9]).unwrap();
        let value = open_resource(path.to_str().unwrap(), None, &ctx)
            .await
            .unwrap();
        let r = crate::blob::Ref::from_value(&value).expect("a blob");
        assert_eq!(r.effective_mime().as_deref(), Some("image/png"));
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn open_keeps_invalid_utf8_file_as_blob() {
        // No NUL in the head, but the bytes are not valid UTF-8, so it cannot be a string.
        let (ctx, dir) = sniff_ctx();
        let path = dir.join("ie-sniff-latin1");
        std::fs::write(&path, [b'c', b'a', b'f', 0xe9]).unwrap();
        let value = open_resource(path.to_str().unwrap(), None, &ctx)
            .await
            .unwrap();
        assert!(crate::blob::is_ref(&value), "expected a blob, got {value:?}");
        std::fs::remove_file(&path).ok();
    }

    #[tokio::test]
    async fn open_missing_file_returns_error_string_not_crash() {
        // An expected runtime failure (missing file) resolves to an `Error: …` string the program
        // can branch on with `{x} ?( 'Error: *' : … )`, rather than aborting the program.
        let (ctx, dir) = sniff_ctx();
        let path = dir.join("ie-definitely-absent.jpg");
        std::fs::remove_file(&path).ok();
        let value = open_resource(path.to_str().unwrap(), None, &ctx)
            .await
            .expect("missing file must not be a hard error");
        let text = value.as_str().expect("error result is a string");
        assert!(text.starts_with(ERROR_PREFIX), "got: {text}");
        assert!(text.contains("file not found"), "got: {text}");
    }

    #[tokio::test]
    async fn open_embeds_bytes_so_a_deleted_source_still_works() {
        // open eagerly reads the bytes into the blob (base64). Deleting the source afterwards must
        // not break using it — the lazy form used to crash a later `chat`/`print` here.
        let (ctx, dir) = sniff_ctx();
        let path = dir.join("ie-eager.png");
        // A real PNG signature, so content sniffing (not the extension) recognizes it as an image.
        std::fs::write(&path, [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4]).unwrap();
        let value = open_resource(path.to_str().unwrap(), None, &ctx).await.unwrap();
        let r = crate::blob::Ref::from_value(&value).expect("a blob");
        assert!(r.data.is_some(), "open should embed the bytes eagerly");

        std::fs::remove_file(&path).unwrap();
        let url = image_ref_to_url(&r).expect("an embedded image needs no file to build a data URL");
        assert!(url.starts_with("data:image/png;base64,"), "got: {url}");

        // The bytes ride along in the save format and survive a round-trip.
        let ie = crate::save::format_ie_value(&value, 0);
        let parsed = crate::parser::parse_insert_value(&ie).expect("re-parse saved blob");
        assert_eq!(crate::blob::Ref::from_value(&parsed).unwrap().data, r.data);
    }

    #[test]
    fn format_chat_transcript_includes_reasoning_section() {
        let transcript = format_chat_transcript(
            &json!([
                {"role": "user", "content": "Hi"}
            ]),
            Some(&json!({"model": "test-model"})),
            Some(&json!("Thinking step by step")),
            Some(&json!("Visible answer")),
            None,
        );

        assert!(transcript.contains("ASSISTANT_REASONING\nThinking step by step"));
        assert!(transcript.contains("ASSISTANT\nVisible answer"));
    }

    #[test]
    fn format_chat_transcript_renders_image_content_blocks() {
        // Regression: a user message carrying images is a content-block array, not a string, so it
        // used to log with a blank body. It must render its text and an [image: …] placeholder.
        let transcript = format_chat_transcript(
            &json!([
                {"role": "user", "content": [
                    {"type": "text", "text": "what is this?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo"}},
                    {"type": "image_url", "image_url": {"url": "https://example.com/cat.jpg"}}
                ]}
            ]),
            None,
            None,
            None,
            None,
        );
        assert!(transcript.contains("USER\nwhat is this?"));
        assert!(transcript.contains("[image: data:image/png …]"));
        assert!(transcript.contains("[image: https://example.com/cat.jpg]"));
        assert!(!transcript.contains("USER\n\n")); // body is not blank
    }

    #[test]
    fn format_chat_transcript_renders_tool_calls_and_results() {
        // An assistant turn that emits a tool call (no prose content), plus a prior tool result
        // and a replayed assistant tool-call message in the conversation, all render readably.
        let transcript = format_chat_transcript(
            &json!([
                {"role": "user", "content": "list files"},
                {"role": "assistant", "content": "",
                 "tool_calls": [{"id": "prev_1", "type": "function",
                                 "function": {"name": "shell", "arguments": "{\"command\":\"pwd\"}"}}]},
                {"role": "tool", "tool_call_id": "prev_1", "content": "/home/user"}
            ]),
            None,
            Some(&json!("I should list the files.")),
            Some(&json!("")),
            Some(&json!([{"id": "call_1", "name": "shell", "arguments": "{\"command\":\"ls\"}"}])),
        );

        // Replayed assistant request and the tool result that answered it. Each call renders as an
        // interpolation-language object, with arguments parsed back into an object.
        assert!(transcript.contains("name = shell"));
        assert!(transcript.contains("id = prev_1"));
        assert!(transcript.contains("command = pwd"));
        assert!(transcript.contains("TOOL [answering prev_1]\n/home/user"));
        // The model's emitted call this turn, and no empty ASSISTANT block for the prose-less turn.
        assert!(transcript.contains("ASSISTANT_TOOL_CALLS\n["));
        assert!(transcript.contains("id = call_1"));
        assert!(transcript.contains("command = ls"));
        assert!(!transcript.contains("ASSISTANT\n\n"));
    }

    #[test]
    fn format_pretty_event_renders_multiline_chat_errors_as_block() {
        let fields = object(json!({
            "output_name": "output",
            "error": "Chat request failed before receiving a response: POST http://localhost:8010/v1/chat/completions\nerror: connection refused\nkind: connect, request",
            "request_args": {"model": "test-model"},
            "messages": [{"role": "user", "content": "Hello"}]
        }));

        let rendered = format_pretty_event("chat_error", &fields, "2026-05-17T00:00:00.000Z")
            .expect("chat_error should render");

        assert!(rendered.contains("[2026-05-17T00:00:00.000Z] Chat error: output."));
        assert!(rendered.contains("  Chat request failed before receiving a response: POST http://localhost:8010/v1/chat/completions"));
        assert!(rendered.contains("  error: connection refused"));
        assert!(
            rendered.contains("----------------------------MESSAGES--------------------------")
        );
    }

    #[test]
    fn format_pretty_event_renders_chat_retry_with_model_output() {
        // Regression: a `chat_retry` used to be dropped (no formatter arm), so the user saw the
        // "(Expected N outputs…)" message with nothing in the log about what the model produced.
        let fields = object(json!({
            "output_name": "answer",
            "reason": "expected 1 outputs, got 0",
            "parsed_outputs": [],
            "assistant_raw": "here is my whole reply with no delimiter",
            "assistant_reasoning": "the user wants X so I will…",
            "request_args": {"model": "test-model"},
            "messages": [{"role": "user", "content": "Hello"}]
        }));

        let rendered = format_pretty_event("chat_retry", &fields, "2026-05-17T00:00:00.000Z")
            .expect("chat_retry should render (not be dropped)");

        assert!(rendered.contains("Chat retry: answer (expected 1 outputs, got 0)"));
        assert!(rendered.contains("ASSISTANT_REASONING\nthe user wants X so I will…"));
        assert!(rendered.contains("ASSISTANT\nhere is my whole reply with no delimiter"));

        let empty = object(json!({
            "output_name": "answer",
            "reason": "expected 1 outputs, got 0",
            "finish_reason": "stop",
            "assistant_raw": "",
            "messages": [{"role": "user", "content": "Hello"}]
        }));
        let rendered = format_pretty_event("chat_retry", &empty, "2026-05-17T00:00:00.000Z").expect("render");
        assert!(rendered.contains("(expected 1 outputs, got 0, finish_reason stop)"), "{rendered}");
        assert!(rendered.contains("ASSISTANT\n(empty: the model sent no content)"), "{rendered}");
    }

    #[test]
    fn split_text_supports_trimming_and_empty_discard() {
        let split = split_text(" one \n---\n\n---\n two ", "\n---\n", true, true)
            .expect("split should succeed");

        assert_eq!(split, vec![json!("one"), json!("two")]);
    }

    #[test]
    fn split_text_rejects_empty_delimiter() {
        let err = split_text("abc", "", false, false).expect_err("empty delimiter should fail");

        assert!(err.to_string().contains("text_split.between"));
    }

    #[test]
    fn style_thinking_text_keeps_gray_until_finished() {
        let mut state = ThinkingDisplayState::default();

        let first = style_thinking_text(&mut state, "Thinking", true);
        let second = style_thinking_text(&mut state, " more", true);
        let reset = finish_thinking_text(&mut state, true);

        assert_eq!(first, format!("{ANSI_GRAY}Thinking"));
        assert_eq!(second, " more");
        assert_eq!(reset, ANSI_RESET);
    }

    #[tokio::test]
    async fn scoped_proc_commits_only_declared_outputs() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"foo": "one"}
        })))));
        let task = object(json!({
            "cmd": "declared_proc",
            "scoped": true,
            "atom": true,
            "loop": false,
            "read_keys": ["foo"],
            "write_keys": ["bar"],
            "tasks": [
                {"assign": true, "output_name": "tmp", "item": "local"},
                {"assign": true, "output_name": "bar", "item": "{foo}-{tmp}"}
            ]
        }));

        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("scoped proc should run");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("bar"), Some(&json!("one-local")));
        assert!(!st.inserts().contains_key("tmp"));
    }

    #[tokio::test]
    async fn match_branch_reruns_on_loop_reentry() {
        // Regression: a match branch left its progress counter behind, so the second
        // time the same match ran (e.g. a later loop iteration, which reuses the
        // runtime label) execute_subtasks resumed past the branch end and silently
        // skipped the body. Running the same match-bearing proc twice must apply the
        // branch both times.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"acc": ""}
        })))));
        let task = object(json!({
            "cmd": "declared_proc",
            "scoped": false,
            "atom": false,
            "loop": false,
            "tasks": [
                {
                    "cmd": "match",
                    "text": "go",
                    "cases": [
                        {
                            "pattern": "*",
                            "tasks": [
                                {"assign": true, "output_name": "acc", "item": "{acc}x"}
                            ]
                        }
                    ]
                }
            ]
        }));

        run_test_task(state.clone(), task.clone(), HashMap::new(), HashMap::new())
            .await
            .expect("first run");
        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("second run");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("acc"), Some(&json!("xx")));
    }

    #[tokio::test]
    async fn named_proc_call_executes_definition() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"input": "hello"}
        })))));
        let body = object(json!({
            "cmd": "declared_proc",
            "scoped": true,
            "atom": true,
            "loop": false,
            "read_keys": ["input"],
            "write_keys": ["out"],
            "tasks": [
                {"assign": true, "output_name": "out", "item": "{input}"}
            ]
        }));
        let mut procs = HashMap::new();
        procs.insert(
            "copy_value".to_string(),
            NamedProc {
                inputs: vec!["input".to_string()],
                outputs: vec!["out".to_string()],
                body,
                atom: true,
                line: 1,
            },
        );
        let task = object(json!({
            "cmd": "call_proc",
            "proc_name": "copy_value",
            "inputs": ["input"],
            "outputs": ["out"]
        }));

        run_test_task(state.clone(), task, procs, HashMap::new())
            .await
            .expect("named proc should run");

        assert_eq!(
            state.lock().await.inserts().get("out"),
            Some(&json!("hello"))
        );
    }

    #[tokio::test]
    async fn every_result_assignment_reaches_the_callers_target() {
        // A function's local state forwards its return value to whatever the call was assigned to,
        // so a non-atomic body — which writes it through at each `return` — updates the caller each time
        // rather than handing over one value at the end. An atomic body reaches this path once,
        // when its scope commits.
        let caller = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        let mut local = State::from_data(object(json!({"inserts": {}})));
        local.result_forward = Some((caller.clone(), OutputTarget::Name("out".to_string())));
        let local = Arc::new(Mutex::new(local));

        let mut seen = Vec::new();
        for step in ["first", "second", "third"] {
            set_state_insert(local.clone(), crate::common::RETURN_KEY, json!(step))
                .await
                .expect("assigning result should commit");
            seen.push(caller.lock().await.inserts().get("out").cloned());
        }
        assert_eq!(
            seen,
            vec![Some(json!("first")), Some(json!("second")), Some(json!("third"))],
            "the caller saw each assignment as it happened"
        );

        // Only the return value carries; the function's own scratch keys stay local.
        set_state_insert(local.clone(), "scratch", json!("x"))
            .await
            .expect("a local key should not need a target");
        assert_eq!(caller.lock().await.inserts().get("scratch"), None);
    }

    #[tokio::test]
    async fn function_call_uses_argument_values_and_writes_output() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"source": "hello"}
        })))));
        let body = object(json!({
            "cmd": "declared_proc",
            "scoped": true,
            "atom": true,
            "loop": false,
            "read_keys": ["value"],
            "write_keys": ["\u{FFFE}return"],
            "tasks": [
                {"assign": true, "output_name": "\u{FFFE}return", "item": "{value}"}
            ]
        }));
        let mut functions = HashMap::new();
        functions.insert(
            "echo".to_string(),
            FunctionDef {
                params: vec![crate::model::FunctionParam {
                    name: "value".to_string(),
                    default: None,
                }],
                body,
                atom: true,
                line: 1,
            },
        );
        // A bare argument is a literal string: `value = source` passes "source"; it is
        // never looked up as the insert `source` (which holds "hello").
        let literal_call = object(json!({
            "cmd": "call_function",
            "function_name": "echo",
            "args": {"value": "source"},
            "output_name": "out"
        }));
        run_test_task(state.clone(), literal_call, HashMap::new(), functions.clone())
            .await
            .expect("function should run");
        assert_eq!(
            state.lock().await.inserts().get("out"),
            Some(&json!("source"))
        );

        // Only `{source}` interpolates the insert, so the function then receives "hello".
        let interpolated_call = object(json!({
            "cmd": "call_function",
            "function_name": "echo",
            "args": {"value": "{source}"},
            "output_name": "out"
        }));
        run_test_task(state.clone(), interpolated_call, HashMap::new(), functions)
            .await
            .expect("function should run");
        assert_eq!(
            state.lock().await.inserts().get("out"),
            Some(&json!("hello"))
        );
    }

    #[tokio::test]
    async fn function_call_preserves_callers_display_mirror() {
        // Regression: an image printed before a function call became an `[image: …]` placeholder the
        // moment the menu repainted. The function's local state seeded `output` from the caller's
        // placeholder transcript but not the `display_output` escape mirror, so on commit it wrote
        // the placeholder form back over the caller's mirror. The mirror (images as escapes) must
        // survive a function call unchanged.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        {
            let mut st = state.lock().await;
            st.set_output("[image: a.png]".to_string()); // legible placeholder form (save/agent)
            st.display_output = "<IMGa>".to_string(); // live mirror (real escapes)
        }
        let body = object(json!({
            "cmd": "declared_proc",
            "scoped": true,
            "atom": true,
            "loop": false,
            "read_keys": [],
            "write_keys": ["\u{FFFE}return"],
            "tasks": [
                {"assign": true, "output_name": "\u{FFFE}return", "item": "ok"}
            ]
        }));
        let mut functions = HashMap::new();
        functions.insert(
            "noop".to_string(),
            FunctionDef { params: vec![], body, atom: true, line: 1 },
        );
        let call = object(json!({
            "cmd": "call_function",
            "function_name": "noop",
            "args": {},
            "output_name": "out"
        }));
        run_test_task(state.clone(), call, HashMap::new(), functions)
            .await
            .expect("function should run");

        let st = state.lock().await;
        assert_eq!(st.get_display_output(), "<IMGa>", "function clobbered the display mirror");
        assert_eq!(st.get_output(), "[image: a.png]");
    }

    #[tokio::test]
    async fn function_interpolation_in_task_strings_is_expanded() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {"source": "hello"}
        })))));
        let body = object(json!({
            "cmd": "declared_proc",
            "scoped": true,
            "atom": true,
            "loop": false,
            "read_keys": ["value"],
            "write_keys": ["\u{FFFE}return"],
            "tasks": [
                {"assign": true, "output_name": "\u{FFFE}return", "item": "{value}!"}
            ]
        }));
        let mut functions = HashMap::new();
        functions.insert(
            "shout".to_string(),
            FunctionDef {
                params: vec![crate::model::FunctionParam {
                    name: "value".to_string(),
                    default: None,
                }],
                body,
                atom: true,
                line: 1,
            },
        );
        // The function call embedded in the string is expanded in place. `value = source`
        // is a literal (the `source` insert holding "hello" is not consulted), so `shout`
        // receives "source" and returns "source!".
        let task = object(json!({
            "assign": true,
            "output_name": "out",
            "item": "Result: {shout(value = source)}"
        }));

        run_test_task(state.clone(), task, HashMap::new(), functions)
            .await
            .expect("function interpolation should run");

        assert_eq!(
            state.lock().await.inserts().get("out"),
            Some(&json!("Result: source!"))
        );
    }

    #[tokio::test]
    async fn non_atom_scoped_proc_writes_are_visible_to_parallel_siblings() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        let task = object(json!({
            "cmd": "parallel_race",
            "tasks": [
                {
                    "cmd": "declared_proc",
                    "scoped": true,
                    "atom": false,
                    "loop": false,
                    "read_keys": [],
                    "write_keys": ["ready"],
                    "tasks": [
                        {"assign": true, "output_name": "ready", "item": "yes"},
                        {"cmd": "sleep", "seconds": 60}
                    ]
                },
                {
                    "cmd": "proc",
                    "tasks": [
                        {"cmd": "await_insert", "name": "ready"},
                        {"assign": true, "output_name": "seen", "item": "yes"}
                    ]
                }
            ]
        }));

        tokio::time::timeout(
            Duration::from_millis(500),
            run_test_task(state.clone(), task, HashMap::new(), HashMap::new()),
        )
        .await
        .expect("parallel sibling should observe scoped write before proc finishes")
        .expect("task should run");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("ready"), Some(&json!("yes")));
        assert_eq!(st.inserts().get("seen"), Some(&json!("yes")));
    }

    #[tokio::test]
    async fn await_empty_blocks_until_key_is_cleared() {
        // `flag` starts non-empty; one branch clears it to "" after a short delay, the other waits
        // for that with await_empty, then records that it proceeded. The inverse of await_insert.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": { "flag": "set" }
        })))));
        let task = object(json!({
            "cmd": "parallel_wait",
            "tasks": [
                {
                    "cmd": "proc",
                    "tasks": [
                        {"cmd": "sleep", "seconds": 0.05},
                        {"assign": true, "output_name": "flag", "item": ""}
                    ]
                },
                {
                    "cmd": "proc",
                    "tasks": [
                        {"cmd": "await_empty", "name": "flag"},
                        {"assign": true, "output_name": "proceeded", "item": "yes"}
                    ]
                }
            ]
        }));

        tokio::time::timeout(
            Duration::from_millis(500),
            run_test_task(state.clone(), task, HashMap::new(), HashMap::new()),
        )
        .await
        .expect("await_empty should return once the sibling clears the key")
        .expect("task should run");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("flag"), Some(&json!("")));
        assert_eq!(st.inserts().get("proceeded"), Some(&json!("yes")));
    }

    #[tokio::test]
    async fn await_empty_returns_immediately_when_key_is_undefined() {
        // An undefined key is already empty, so await_empty falls straight through.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        let task = object(json!({
            "cmd": "proc",
            "tasks": [
                {"cmd": "await_empty", "name": "missing"},
                {"assign": true, "output_name": "proceeded", "item": "yes"}
            ]
        }));

        tokio::time::timeout(
            Duration::from_millis(500),
            run_test_task(state.clone(), task, HashMap::new(), HashMap::new()),
        )
        .await
        .expect("await_empty on an undefined key should not block")
        .expect("task should run");

        assert_eq!(
            state.lock().await.inserts().get("proceeded"),
            Some(&json!("yes"))
        );
    }

    #[tokio::test]
    async fn non_atom_scoped_proc_reads_parallel_sibling_writes() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        let task = object(json!({
            "cmd": "parallel_wait",
            "tasks": [
                {
                    "cmd": "declared_proc",
                    "scoped": true,
                    "atom": false,
                    "loop": false,
                    "read_keys": ["signal"],
                    "write_keys": ["observed"],
                    "tasks": [
                        {"cmd": "await_insert", "name": "signal"},
                        {"assign": true, "output_name": "observed", "item": "{signal}"}
                    ]
                },
                {
                    "cmd": "proc",
                    "tasks": [
                        {"cmd": "sleep", "seconds": 0.05},
                        {"assign": true, "output_name": "signal", "item": "go"}
                    ]
                }
            ]
        }));

        tokio::time::timeout(
            Duration::from_millis(500),
            run_test_task(state.clone(), task, HashMap::new(), HashMap::new()),
        )
        .await
        .expect("scoped proc should observe sibling write through read key")
        .expect("task should run");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("signal"), Some(&json!("go")));
        assert_eq!(st.inserts().get("observed"), Some(&json!("go")));
    }

    #[tokio::test]
    async fn atom_scoped_proc_hides_writes_until_completion() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        let task = object(json!({
            "cmd": "parallel_race",
            "tasks": [
                {
                    "cmd": "declared_proc",
                    "scoped": true,
                    "atom": true,
                    "loop": false,
                    "read_keys": [],
                    "write_keys": ["ready"],
                    "tasks": [
                        {"assign": true, "output_name": "ready", "item": "yes"},
                        {"cmd": "sleep", "seconds": 0.2}
                    ]
                },
                {
                    "cmd": "proc",
                    "tasks": [
                        {"cmd": "await_insert", "name": "ready"},
                        {"assign": true, "output_name": "seen", "item": "yes"}
                    ]
                }
            ]
        }));

        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("task should run");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("ready"), Some(&json!("yes")));
        assert!(!st.inserts().contains_key("seen"));
    }

    #[test]
    fn slice_indices_returns_empty_when_end_precedes_start() {
        assert_eq!(crate::interp::slice_indices(1, -2, 1).expect("slice"), None);
        assert_eq!(crate::interp::slice_indices(1, -3, 2).expect("slice"), None);
    }

    /// Loads, validates and runs `source`, returning its inserts.
    async fn run_source(source: &str) -> Result<Map<String, Value>> {
        let path = std::env::temp_dir().join(format!(
            "interpolation-engine-runtime-src-{}-{}.ie",
            std::process::id(),
            random::<u64>()
        ));
        fs::write(&path, source)?;
        let mut ctx = ProgramLoadContext::new(path, None)?;
        let program = crate::parser::load_program(&mut ctx)?;
        crate::analyzer::analyze_program(&program, &ctx)?;
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({"inserts": {}})))));
        let task = object(json!({"cmd": "proc", "tasks": program.order}));
        run_test_task(state.clone(), task, program.named_procs, program.functions).await?;
        let inserts = state.lock().await.inserts().clone();
        Ok(inserts)
    }

    async fn run_source_ok(source: &str) -> Map<String, Value> {
        run_source(source).await.unwrap_or_else(|e| panic!("{source}\n  failed: {e:#}"))
    }

    #[tokio::test]
    async fn boolean_patterns_number_captures_across_the_whole_expression() {
        let out = run_source_ok(
            r#"
            define fizz(i) {
                [{i} #({i} % 3) #({i} % 5)] ?(
                    [+ 0 0]: return(FizzBuzz)
                    [+ 0 +]: return(Fizz)
                    [+ + 0]: return(Buzz)
                    [* + +]: return({1})
                )
            }
            a = fizz(i = 15)
            b = fizz(i = 9)
            c = fizz(i = 10)
            d = fizz(i = 7)
            'yellow : blue :: dark : light' ?('* : * :: * : *' & '* :: *') six = '{1},{2},{3},{4},{5},{6}'
            [1 0] ?(* & [* *] & !([1 +] & [+ 1])) pair = '{2}{3}'
            [1 1] ?(* & [* *] & !([1 +] & [+ 1])) both = yes
            "#,
        )
        .await;
        assert_eq!(out["a"], json!("FizzBuzz"));
        assert_eq!(out["b"], json!("Fizz"));
        assert_eq!(out["c"], json!("Buzz"));
        assert_eq!(out["d"], json!("7"));
        assert_eq!(out["six"], json!("yellow,blue,dark,light,yellow : blue,dark : light"));
        assert_eq!(out["pair"], json!("10"));
        assert!(!out.contains_key("both"), "a single case that does not match does nothing");
    }

    #[tokio::test]
    async fn return_sets_the_value_of_its_block() {
        let out = run_source_ok(
            r#"
            define double(x) {
                return(#({x} * 2))
            }
            define kind(n) {
                {n} ?(
                    0: return(zero)
                    +: { print(text = '') return(other) }
                )
            }
            a = { print(text = '') return(hello) }
            w = 'a bar'
            b = { return({w} @ *bar : {1}baz) }
            c = double(x = 4)
            d = kind(n = 0)
            e = kind(n = 3)
            f = { return(1) return(2) }
            g = { return(x) } & { return(x) }
            result = plain
            define suffix(bar) {
                bar = '{bar}_baz'
                return({bar})
            }
            h = suffix(bar = a)
            define pick(x) {
                return({x} @(
                    a: { y = alpha return({y}) }
                    *: { return({1}{1}) }
                ))
            }
            i = pick(x = a)
            j = pick(x = b)
            k = [{ return(one) } two]
            l = return(1)
            m = suffix(bar = return(2))
            n = "<{return(3)}>"
            "#,
        )
        .await;
        for (key, want) in [("a", "hello"), ("b", "a baz"), ("c", "8"), ("d", "zero"), ("e", "other"), ("f", "2"), ("g", "x"), ("result", "plain"), ("h", "a_baz"), ("i", "alpha"), ("j", "bb"), ("l", "1"), ("m", "2_baz"), ("n", "<3>")] {
            assert_eq!(out[key], json!(want), "{key}");
        }
        assert_eq!(out["k"], json!(["one", "two"]));
        for (source, error) in [
            ("foo = { { return(1) } }", "this block's value is not used"),
            ("x = 1\na b = (x) { return(1) }", "a scoped proc sets the keys it names"),
            ("y = 1\nx = { {y} ?(a) return(1) }", "not every path through this block"),
        ] {
            let err = run_source(source).await.expect_err(source);
            assert!(format!("{err:#}").contains(error), "{source}: {err:#}");
        }
    }

    #[tokio::test]
    async fn a_spread_splices_a_list_or_object_into_a_pattern() {
        let out = run_source_ok(
            r#"
            define mk() { return([(type = bird name = tweety age = 2) (type = dog)]) }
            l = mk()
            o = (type = bird name = tweety)
            q = (age = 2)
            star = (type = 'b*')
            xs = [a b]
            {l} ?([({o}... ++) ++]) superset = yes
            {l} ?([({o}... {q}...) ++]) both = yes
            {l} ?([({o}... age = *) ++]) age = {1}
            {l} ?([({star}... ++) ++]) wild = yes
            [a b c] ?([{xs}... ++]) prefix = yes
            [x a b] ?([+ {xs}...]) suffix = yes
            [a b c] ?([{xs}...]) exact = yes
            "#,
        )
        .await;
        for key in ["superset", "both", "prefix", "suffix"] {
            assert_eq!(out[key], json!("yes"), "{key}");
        }
        assert_eq!(out["age"], json!("2"));
        assert!(!out.contains_key("wild") && !out.contains_key("exact"));
        let err = run_source("o = (a = 1)\nx = (a = 1)\n{x} ?(({o}... a = 1)) y = 1").await.expect_err("duplicate key");
        assert!(format!("{err:#}").contains("names key 'a' twice"), "{err:#}");
    }

    #[tokio::test]
    async fn a_spread_splices_a_list_or_object_into_a_value() {
        let out = run_source_ok(
            r#"
            define find(existing, person) {
                return(())
                {existing} ?([++ ({person}... **) ++]) return(({person}... {1}...))
            }
            define pair() { return([a b]) }
            people = [(name = a age = 1) (name = b age = 2)]
            found = find(existing = {people}, person = (name = b))
            xs = [1 2]
            list = [0 {xs}... 3 {pair()}...]
            nested = [[{xs}...]]
            o = (name = b)
            merged = (age = 9 {o}... name = c)
            rule = {o} @( (name = * **): ({2}... name = new seen = {1}) )
            "#,
        )
        .await;
        assert_eq!(out["found"], json!({"name": "b", "age": "2"}));
        assert_eq!(out["list"], json!(["0", "1", "2", "3", "a", "b"]));
        assert_eq!(out["nested"], json!([["1", "2"]]));
        assert_eq!(out["merged"], json!({"age": "9", "name": "c"}));
        assert_eq!(out["rule"], json!({"name": "new", "seen": "b"}));
        for (source, error) in [
            ("x = hi\ny = [{x}...]", "'{x}...' spreads a list into a list, but it is a string"),
            ("x = [1]\ny = ({x}...)", "'{x}...' spreads an object into an object, but it is a list"),
            ("define f() { return(hi) }\nx = f()\ny = [{x}...]", "in a list spreads a list, but got a string"),
        ] {
            let err = run_source(source).await.expect_err(source);
            assert!(format!("{err:#}").contains(error), "{source}: {err:#}");
        }
    }

    #[tokio::test]
    async fn a_pattern_spreads_a_bound_rest_capture() {
        let out = run_source_ok(
            r#"
            define realize(person, existing, except) {
                return([{existing} {except}] @(
                    [[++ ({person}... **) ++] *] & ![+ [++ ({person}... {1}...) ++]]: ({person}... {1}...)
                    *: none
                ))
            }
            people = [(name = Ada role = hero) (name = Bob role = npc)]
            found = realize(person = (name = Bob) existing = {people} except = [])
            excluded = realize(person = (name = Bob) existing = {people} except = [(name = Bob role = npc)])
            r = no
            s = no
            t = no
            u = no
            [[a b] a b] ?([[**] {1}...]) r = yes
            [[a b] a c] ?([[**] {1}...]) s = yes
            (a = 1 b = 2) ?((a = * **) & (a = 1 {2}...)) t = yes
            (a = 1 b = 2 c = 3) ?((a = 1 **) & ({1}... ++)) u = yes
            "#,
        )
        .await;
        assert_eq!(out["found"], json!({"name": "Bob", "role": "npc"}));
        assert_eq!(out["excluded"], json!("none"));
        for (key, want) in [("r", "yes"), ("s", "no"), ("t", "yes"), ("u", "yes")] {
            assert_eq!(out[key], json!(want), "{key}");
        }
        for (source, error) in [
            ("r = 1\n(k = x a = b) ?((** k = 'x{1}')) r = 2", "refers to the '**' of an object it is inside"),
            ("r = 1\n[[a] b] ?([* {1}...]) r = 2", "that capture is a '*', which holds any value"),
            ("r = 1\n[(a = 1) [x]] ?([(**) {1}...]) r = 2", "that capture is an object '**'"),
        ] {
            let err = run_source(source).await.expect_err(source);
            assert!(format!("{err:#}").contains(error), "{source}: {err:#}");
        }
    }

    #[tokio::test]
    async fn replacement_applies_once_or_until_stable() {
        let out = run_source_ok(
            r#"
            foo = 'a bar b'
            foo = {foo} @ *bar* : {1}baz{2}
            once = 'aaaa'
            once =@ *aa* : {1}a{2}
            stable = 'aaaa'
            stable =@@ *aa* : {1}a{2}
            untouched = x
            untouched =@ y : z
            d = (divisor = 0 x = 1)
            d =@ (** divisor = 0) : (error = 'Division by Zero.')
            rest = (a = 1 b = 2)
            {rest} ?((a = * **)) others = {2}
            "#,
        )
        .await;
        assert_eq!(out["foo"], json!("a baz b"));
        assert_eq!(out["once"], json!("aaa"));
        assert_eq!(out["stable"], json!("a"));
        assert_eq!(out["untouched"], json!("x"));
        assert_eq!(out["d"], json!({"error": "Division by Zero."}));
        assert_eq!(out["others"], json!({"b": "2"}));
    }

    #[tokio::test]
    async fn a_multi_rule_replacement_must_match() {
        let err = run_source("x = q\nx =@( a: b  c: d )").await.expect_err("no rule matches q");
        assert!(format!("{err:#}").contains("no '@' rule matched 'q'"), "{err:#}");
    }

    #[tokio::test]
    async fn indexed_assignment_sets_and_removes_elements() {
        let out = run_source_ok(
            r#"
            l = [a b c]
            l[-1] = ~
            l[1] = z
            o = (a = (b = 1))
            o[a][b] = 2
            o[a][c] = 3
            o[a][b] = ~
            p = (favorite_color = red)
            {p} ?(!(nail_color = + ++) & (favorite_color = * ++)) p[nail_color] = {1}
            "#,
        )
        .await;
        assert_eq!(out["l"], json!(["z", "b"]));
        assert_eq!(out["o"], json!({"a": {"c": "3"}}));
        assert_eq!(out["p"], json!({"favorite_color": "red", "nail_color": "red"}));
        let err = run_source("l = [a]\nl[2] = b").await.expect_err("out of range");
        assert!(format!("{err:#}").contains("Index out of bounds"), "{err:#}");
    }

    #[tokio::test]
    async fn interpolated_text_matches_literally_in_a_pattern() {
        let out = run_source_ok(
            r#"
            star = 'a*b'
            'axxb' ?({star}) wild = yes
            'a*b' ?({star}) literal = yes
            'a*b' ?('a\*b') escaped = yes
            q = 'he said \'hi\' \{not\} a\\b'
            {q} ?('*\{not\}*') braces = yes
            "#,
        )
        .await;
        assert!(!out.contains_key("wild"));
        assert_eq!(out["literal"], json!("yes"));
        assert_eq!(out["escaped"], json!("yes"));
        assert_eq!(out["braces"], json!("yes"));
        let q = crate::interp::unescape_braces(out["q"].as_str().unwrap());
        assert_eq!(q, "he said 'hi' {not} a\\b");
    }

    async fn run_test_task(
        state: Arc<Mutex<State>>,
        task: Task,
        named_procs: HashMap<String, NamedProc>,
        functions: HashMap<String, FunctionDef>,
    ) -> Result<TaskOutcome> {
        let temp = std::env::temp_dir().join(format!(
            "interpolation-engine-runtime-test-{}-{}",
            std::process::id(),
            random::<u64>()
        ));
        fs::create_dir_all(&temp).expect("create temp dir");
        let io = Io::Agent(Arc::new(Mutex::new(AgentIo::new(String::new(), None))));
        let ctx = Arc::new(ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        });
        let exec = ExecCtx {
            completion_args: Arc::new(Map::new()),
            named_procs: Arc::new(named_procs),
            functions: Arc::new(functions),
            ctx,
            io,
            logger: Arc::new(Logger::new(&None).expect("logger")),
            runtime_status: Arc::new(Mutex::new(RuntimeStatus::default())),
            active: Arc::new(StdMutex::new(BTreeMap::new())),
            edit_pairs_path: None,
        };
        execute_task(state, task, exec, CancellationToken::new(), "proc 1".to_string()).await
    }

    #[tokio::test]
    async fn one_sided_race_racer_cancels_waiter() {
        // `|&`: the racer (index 0) finishes first and must cancel the slow waiter, so the waiter's
        // write never lands and the whole construct returns promptly.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({"inserts": {}})))));
        let task = object(json!({
            "cmd": "parallel_one_sided",
            "racer": 0,
            "tasks": [
                {"cmd": "proc", "tasks": [
                    {"cmd": "sleep", "seconds": 0.05},
                    {"assign": true, "output_name": "racer_done", "item": "yes"}
                ]},
                {"cmd": "proc", "tasks": [
                    {"cmd": "sleep", "seconds": 5},
                    {"assign": true, "output_name": "waiter_done", "item": "yes"}
                ]}
            ]
        }));

        tokio::time::timeout(
            Duration::from_millis(500),
            run_test_task(state.clone(), task, HashMap::new(), HashMap::new()),
        )
        .await
        .expect("racer should win and cancel the waiter well within the timeout")
        .expect("task should run");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("racer_done"), Some(&json!("yes")));
        assert_eq!(st.inserts().get("waiter_done"), None);
    }

    #[tokio::test]
    async fn one_sided_race_waits_for_racer_after_waiter_finishes() {
        // The waiter finishes first but cannot end the construct: we keep waiting for the racer, so
        // both writes are present afterward.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({"inserts": {}})))));
        let task = object(json!({
            "cmd": "parallel_one_sided",
            "racer": 0,
            "tasks": [
                {"cmd": "proc", "tasks": [
                    {"cmd": "sleep", "seconds": 0.1},
                    {"assign": true, "output_name": "racer_done", "item": "yes"}
                ]},
                {"assign": true, "output_name": "waiter_done", "item": "yes"}
            ]
        }));

        tokio::time::timeout(
            Duration::from_millis(500),
            run_test_task(state.clone(), task, HashMap::new(), HashMap::new()),
        )
        .await
        .expect("construct should complete once the racer finishes")
        .expect("task should run");

        let st = state.lock().await;
        assert_eq!(st.inserts().get("racer_done"), Some(&json!("yes")));
        assert_eq!(st.inserts().get("waiter_done"), Some(&json!("yes")));
    }

    #[tokio::test]
    async fn one_sided_race_branch_fault_aborts_immediately() {
        // A critical fault in either branch must crash the construct at once, even when the other
        // branch is parked forever (here the racer waits on a key that is never set). Without the
        // abort this would hang until the timeout.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({"inserts": {}})))));
        let task = object(json!({
            "cmd": "parallel_one_sided",
            "racer": 0,
            "tasks": [
                {"cmd": "await_insert", "name": "never_set"},
                {"cmd": "this_is_not_a_command"}
            ]
        }));

        let result = tokio::time::timeout(
            Duration::from_millis(500),
            run_test_task(state.clone(), task, HashMap::new(), HashMap::new()),
        )
        .await
        .expect("a branch fault must abort instead of blocking on the parked sibling");
        assert!(result.is_err(), "the faulting branch should surface its error");
    }

    #[test]
    fn a_cursor_names_the_nth_statement_of_its_kind() {
        let tasks: Vec<Task> = vec![
            object(json!({"cmd": "print", "line": 1})),
            object(json!({"cmd": "user_input", "line": 2})),
            object(json!({"cmd": "print", "line": 3})),
            object(json!({"cmd": "user_input", "line": 4})),
        ];
        assert_eq!(child_segment(&tasks, 3), "user_input 2");
        assert_eq!(
            cursor_index(&tasks, Some(&Value::String("user_input 2".into()))),
            4
        );
        // Statements of other kinds may come and go: the same cursor still names the same
        // `user_input`, which is the whole point of counting by kind.
        let edited: Vec<Task> = vec![
            object(json!({"cmd": "print", "line": 1})),
            object(json!({"cmd": "print", "line": 2})),
            object(json!({"cmd": "user_input", "line": 3})),
            object(json!({"cmd": "sleep", "line": 4})),
            object(json!({"cmd": "user_input", "line": 5})),
        ];
        assert_eq!(
            cursor_index(&edited, Some(&Value::String("user_input 2".into()))),
            5
        );
    }

    #[test]
    fn a_cursor_that_names_nothing_here_starts_at_the_top() {
        let tasks: Vec<Task> = vec![object(json!({"cmd": "print", "line": 1}))];
        // Absent (the scope has not started), the empty entry a parallel branch is given, a kind
        // the scope no longer has, and a cursor from a program this one shares nothing with: all
        // of them begin at the first statement.
        assert_eq!(cursor_index(&tasks, None), 1);
        assert_eq!(cursor_index(&tasks, Some(&Value::String(String::new()))), 1);
        assert_eq!(
            cursor_index(&tasks, Some(&Value::String("user_input 2".into()))),
            1
        );
        assert_eq!(cursor_index(&tasks, Some(&Value::String("print 9".into()))), 1);
    }

    #[test]
    fn a_cursor_survives_the_ie_round_trip() {
        // A save state is spliced into the `.ie` file and reparsed on the next run, so a cursor has
        // to resume from the text form the parser hands back.
        let reloaded =
            crate::parser::parse_insert_value("(order_index = 'user_input 2', inserts = ())")
                .expect("parse reloaded save slot");
        let data = reloaded.as_object().cloned().expect("slot is an object");
        let state = State::from_default(&data);
        let tasks: Vec<Task> = vec![
            object(json!({"cmd": "user_input", "line": 1})),
            object(json!({"cmd": "user_input", "line": 2})),
        ];
        assert_eq!(
            cursor_index(&tasks, state.data.get("order_index")),
            2,
            "restart must resume at the saved cursor, not restart from the top"
        );
    }

    #[tokio::test]
    async fn parallel_race_preserves_child_progress_on_cancellation() {
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        let task = object(json!({
            "cmd": "parallel_race",
            "tasks": [
                {
                    "cmd": "proc",
                    "tasks": [
                        {"assign": true, "item": "done", "output_name": "a"},
                        {"cmd": "sleep", "seconds": 60}
                    ]
                },
                {
                    "cmd": "proc",
                    "tasks": [
                        {"cmd": "sleep", "seconds": 60}
                    ]
                }
            ]
        }));
        let temp = std::env::temp_dir().join(format!(
            "interpolation-engine-parallel-race-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&temp).expect("create temp dir");
        let io = Io::Agent(Arc::new(Mutex::new(AgentIo::new(String::new(), None))));
        let ctx = Arc::new(ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        });
        let token = CancellationToken::new();

        let exec = ExecCtx {
            completion_args: Arc::new(Map::new()),
            named_procs: Arc::new(HashMap::new()),
            functions: Arc::new(HashMap::new()),
            ctx,
            io,
            logger: Arc::new(Logger::new(&None).expect("logger")),
            runtime_status: Arc::new(Mutex::new(RuntimeStatus::default())),
            active: Arc::new(StdMutex::new(BTreeMap::new())),
            edit_pairs_path: None,
        };
        let task_fut =
            execute_task(state.clone(), task, exec, token.child_token(), "parallel_race 1".to_string());
        let mut task_fut = Box::pin(task_fut);
        tokio::select! {
            _ = sleep(Duration::from_millis(50)) => {}
            res = &mut task_fut => panic!("task finished before cancellation: {res:?}"),
        }
        token.cancel();

        let err = task_fut.await.expect_err("task should be cancelled");
        assert!(is_cancelled(&err));

        let st = state.lock().await;
        assert!(
            st.data
                .keys()
                .any(|k| k.starts_with("parallel_race 1/branch ")),
            "cancelled parallel_race should preserve child order indices for resume"
        );
    }

    #[tokio::test]
    async fn parallel_wait_does_not_rerun_finished_branch_on_resume() {
        // A fast branch finishes while a slow sibling is still running; the construct is then
        // cancelled (exactly what a menu interrupt — or a save that is later loaded — does) and
        // re-entered. The finished branch must NOT execute a second time. `list_append` is a
        // non-idempotent witness: re-running the finished branch would append "ran" twice.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": { "log": [] }
        })))));
        let make_task = || {
            object(json!({
                "cmd": "parallel_wait",
                "tasks": [
                    {
                        "cmd": "proc",
                        "tasks": [
                            {"cmd": "list_append", "list": "{log}", "item": "ran", "output_name": "log"}
                        ]
                    },
                    {
                        "cmd": "proc",
                        "tasks": [
                            {"cmd": "sleep", "seconds": 60}
                        ]
                    }
                ]
            }))
        };
        let temp = std::env::temp_dir().join(format!(
            "interpolation-engine-parallel-wait-test-{}",
            std::process::id()
        ));
        fs::create_dir_all(&temp).expect("create temp dir");
        let io = Io::Agent(Arc::new(Mutex::new(AgentIo::new(String::new(), None))));
        let ctx = Arc::new(ProgramLoadContext {
            program_path: PathBuf::from("/tmp/test.ie"),
            program_dir: PathBuf::from("/tmp"),
            inserts_dir: None,
        });
        let run_once = |token: CancellationToken| {
            let exec = ExecCtx {
                completion_args: Arc::new(Map::new()),
                named_procs: Arc::new(HashMap::new()),
                functions: Arc::new(HashMap::new()),
                ctx: ctx.clone(),
                io: io.clone(),
                logger: Arc::new(Logger::new(&None).expect("logger")),
                runtime_status: Arc::new(Mutex::new(RuntimeStatus::default())),
                active: Arc::new(StdMutex::new(BTreeMap::new())),
                edit_pairs_path: None,
            };
            execute_task(state.clone(), make_task(), exec, token, "parallel_race 1".to_string())
        };
        let read_log = || async {
            state
                .lock()
                .await
                .inserts()
                .get("log")
                .and_then(Value::as_array)
                .cloned()
                .expect("log insert")
        };

        // First run: the fast branch completes, the slow branch blocks, then we cancel.
        let token = CancellationToken::new();
        let mut fut = Box::pin(run_once(token.child_token()));
        tokio::select! {
            _ = sleep(Duration::from_millis(50)) => {}
            res = &mut fut => panic!("parallel_wait finished before cancellation: {res:?}"),
        }
        token.cancel();
        assert!(is_cancelled(&fut.await.expect_err("should be cancelled")));
        assert_eq!(read_log().await.len(), 1, "fast branch should run exactly once");

        // Resume: re-enter the same construct. The finished branch must be skipped, so its
        // side effect does not happen again.
        let token2 = CancellationToken::new();
        let mut fut2 = Box::pin(run_once(token2.child_token()));
        tokio::select! {
            _ = sleep(Duration::from_millis(50)) => {}
            res = &mut fut2 => panic!("parallel_wait finished before cancellation: {res:?}"),
        }
        token2.cancel();
        assert!(is_cancelled(&fut2.await.expect_err("should be cancelled")));
        let log = read_log().await;
        assert_eq!(
            log.len(),
            1,
            "finished branch was re-run on resume; log = {log:?}"
        );
    }

    #[tokio::test]
    async fn scoped_proc_resumes_nested_cursor_instead_of_rerunning() {
        // Regression: a scoped proc mirrored only its own `…/proc` cursor between the parent and its
        // ephemeral local state, dropping the cursors of the nested constructs in its body. On resume
        // (menu interrupt / save reload) the nested proc restarted from the top and re-ran its
        // already-finished first task. Here we reproduce the *resumed* state deterministically — the
        // witness `list_append` has already run (log = ["ran"]) and the interrupt persisted the
        // the proc's cursor in the parent (it points past list_append) — then run the proc to
        // completion. A correct resume restores that nested cursor and skips list_append, so the log
        // stays length 1; the old behavior re-runs it and the log grows to length 2.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": { "log": ["ran"] }
        })))));
        // As left by the interrupted run: the body's first statement (a block) advanced past its
        // `list_append`, so the block's cursor names the statement after it — the first `assign`
        // among its children, since a segment counts same-kind siblings, not positions.
        state.lock().await.data.insert(
            "proc 1/proc 1".to_string(),
            Value::String("assign 1".to_string()),
        );

        let task = object(json!({
            "cmd": "declared_proc",
            "scoped": true,
            "atom": false,
            "loop": false,
            "read_keys": ["log"],
            "write_keys": ["log", "second_ran"],
            "tasks": [
                {
                    "cmd": "proc",
                    "tasks": [
                        {"cmd": "list_append", "list": "{log}", "item": "ran", "output_name": "log"},
                        {"assign": true, "output_name": "second_ran", "item": "yes"}
                    ]
                }
            ]
        }));

        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("proc should run to completion");

        let st = state.lock().await;
        assert_eq!(
            st.inserts().get("log").and_then(Value::as_array).map(|l| l.len()),
            Some(1),
            "finished nested task was re-run on resume"
        );
        // The resume still continued the body: the second task ran.
        assert_eq!(st.inserts().get("second_ran"), Some(&json!("yes")));
        // A completed proc clears its whole cursor subtree.
        assert!(
            !st.data.keys().any(|k| k.starts_with("proc 1/")),
            "completed proc must clear its cursor subtree"
        );
    }

    #[tokio::test]
    async fn scoped_proc_resume_restores_local_inserts_including_call_temps() {
        // Regression: a `{f(...)}` interpolation lowers to a prelude that assigns a synthetic
        // `__call_…` temp, then the consuming statement reads `{__call_…}`. Inside a scoped proc that
        // temp lives only in the ephemeral local scope. When the menu interrupts the body between the
        // prelude and the consumer, the resume restored the cursor (skipping the finished prelude) but
        // rebuilt inserts from the parent — dropping the temp — so the consumer hit "Interpolation of
        // undefined key '__call_…'". The interrupt must stash the local inserts and the resume restore
        // them. Reproduced by pre-seeding the exact interrupted state, then running to completion.
        let state = Arc::new(Mutex::new(State::from_default(&object(json!({
            "inserts": {}
        })))));
        {
            let mut st = state.lock().await;
            // The inner proc had advanced past its first task (the prelude)…
            st.data.insert(
                "proc 1/proc 1".to_string(),
                Value::String("assign 2".to_string()),
            );
            // …and the interrupt stashed the scope's local inserts, including the call temp.
            st.data.insert(
                "\u{FFFE}scope_inserts/proc 1".to_string(),
                json!({ "\u{FFFE}call_concat_1": "computed" }),
            );
        }
        let task = object(json!({
            "cmd": "declared_proc",
            "scoped": true,
            "atom": false,
            "loop": false,
            "read_keys": [],
            "write_keys": ["result"],
            "tasks": [
                {
                    "cmd": "proc",
                    "tasks": [
                        // The prelude — already finished, must NOT re-run (would overwrite the temp).
                        {"assign": true, "output_name": "\u{FFFE}call_concat_1", "item": "SHOULD_NOT_RUN"},
                        // The consumer — reads the temp the prelude produced.
                        {"assign": true, "output_name": "result", "item": "{\u{FFFE}call_concat_1}"}
                    ]
                }
            ]
        }));

        run_test_task(state.clone(), task, HashMap::new(), HashMap::new())
            .await
            .expect("resumed proc should find the restored call temp, not error");

        let st = state.lock().await;
        assert_eq!(
            st.inserts().get("result"),
            Some(&json!("computed")),
            "consumer must read the temp restored from the interrupt stash"
        );
        // The scope's resume data is cleared once the body completes.
        assert!(!st.data.contains_key("\u{FFFE}scope_inserts/proc 1"));
    }

    #[test]
    fn rerender_restores_images_from_loaded_transcript() {
        // A save state keeps `[image: uri]` placeholders; on load the display mirror is rebuilt by
        // re-rendering them to graphics escapes, recovering bytes embedded in the inserts so a
        // since-deleted source still shows. `[file: …]` and text pass through untouched.
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([255, 0, 0])))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode png");
        use base64::Engine;
        let data = base64::engine::general_purpose::STANDARD.encode(&png);
        let pic = crate::blob::Ref::embedded("img.png", Some("image/png".to_string()), data)
            .to_value();
        let inserts = object(json!({ "pic": pic }));

        let stored = "before [image: img.png] after\n[file: doc.pdf] end";
        let rendered = rerender_display_output(stored, &inserts, true);
        assert!(
            !rendered.contains("[image: img.png]"),
            "image placeholder should be re-rendered, got: {rendered:?}"
        );
        assert!(rendered.contains('\u{1b}'), "should contain a graphics escape");
        assert!(
            rendered.contains("[file: doc.pdf]"),
            "non-image placeholder must be left as-is"
        );
        assert!(rendered.starts_with("before ") && rendered.contains("after"));
        // No graphics support: the stored placeholder form is canonical, returned verbatim.
        assert_eq!(rerender_display_output(stored, &inserts, false), stored);
    }

    #[tokio::test]
    async fn render_status_text_includes_last_chat_metrics() {
        let runtime_status = Arc::new(Mutex::new(RuntimeStatus {
            current_model: Some("fake-model".to_string()),
            current_api_url: Some("http://127.0.0.1:1".to_string()),
            last_chat: Some(LastChatStatus {
                model: Some("fake-model".to_string()),
                api_url: Some("http://127.0.0.1:1".to_string()),
                stats: ChatStats {
                    cache_tokens_reused: Some(7),
                    prompt_tokens: Some(15),
                    completion_tokens: Some(2),
                    total_tokens: Some(17),
                    prompt_tokens_per_second: Some(50.0),
                    generation_tokens_per_second: Some(25.0),
                    draft_tokens: None,
                    draft_tokens_accepted: None,
                },
                context_limit: Some(128),
            }),
            last_exchange: None,
        }));

        let rendered = render_status_text(runtime_status, &Map::new()).await;

        assert!(rendered.contains("Model: fake-model"));
        assert!(rendered.contains("Context available: 111 / 128 tokens remaining"));
        assert!(rendered.contains("Last generation tokens: input 15, output 2"));
        assert!(rendered.contains("Evaluation speed: 50.0 tok/s"));
        assert!(rendered.contains("Generation speed: 25.0 tok/s"));
        assert!(rendered.contains("KV-cache reused: 7 tokens"));
        assert!(!rendered.contains("Other useful status I would consider"));
    }
}
