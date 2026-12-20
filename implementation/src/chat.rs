use crate::filter::{InvertedFilter, OutputFilter};
use anyhow::{Result, anyhow};
use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde_json::{Map, Value, json};
use std::error::Error as StdError;

/// The keys that define a chat's conversation rather than its request parameters. They become the
/// `messages` array, not top-level request fields, so they are excluded when building params.
pub const CHAT_MESSAGE_KEYS: &[&str] = &["messages", "prompt", "system"];

/// Merges global `generation_args` defaults beneath a per-call `chat` task. `generation_args` is
/// not special: it simply sets `chat` arguments globally, and a `chat(...)` call overrides them per
/// key. So that the two share one argument set — anything valid in one is valid in the other — this
/// merge is the heart of both validation and execution.
///
/// A per-call *message mode* takes precedence wholesale: if the call gives `messages`, the inherited
/// `prompt`/`system` are dropped (a `messages` conversation is self-contained); if it gives
/// `prompt`, an inherited `messages` is dropped. A global `system` still applies under a per-call
/// `prompt`. The task wins on every remaining key.
pub fn effective_chat_args(
    task: &Map<String, Value>,
    defaults: &Map<String, Value>,
) -> Map<String, Value> {
    let mut eff = defaults.clone();
    if task.contains_key("messages") {
        eff.remove("prompt");
        eff.remove("system");
    } else if task.contains_key("prompt") {
        eff.remove("messages");
    }
    for (k, v) in task {
        eff.insert(k.clone(), v.clone());
    }
    eff
}

/// The `generation_args` a `speak` takes: its voice settings, shared with a voiced `chat`.
pub const SPEAK_GENERATION_ARGS: [&str; 4] =
    ["voice_sample_path", "voice_transcript_path", "tts_instruction", "voice_speed"];

/// The `generation_args` entries a `speak` call falls back on: its voice settings that the call
/// does not set itself.
pub fn speak_defaults(task: &Map<String, Value>, defaults: &Map<String, Value>) -> Map<String, Value> {
    defaults
        .iter()
        .filter(|(key, _)| SPEAK_GENERATION_ARGS.contains(&key.as_str()) && !task.contains_key(*key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// `n_outputs = -1`: take every delimited section the model emits instead of a fixed count.
pub const UNLIMITED_OUTPUTS: i64 = -1;

/// How many delimited sections to capture, or `None` when the count is unlimited.
pub fn output_limit(n_outputs: i64) -> Option<usize> {
    (n_outputs != UNLIMITED_OUTPUTS).then(|| n_outputs.max(0) as usize)
}

/// Whether `content` comes back as a list. One output is a plain string; asking for several, or for
/// however many the model produces, is a list even when it turns out to hold one item.
pub fn is_multi_output(n_outputs: i64) -> bool {
    n_outputs > 1 || n_outputs == UNLIMITED_OUTPUTS
}

/// Rejects an `n_outputs` that names no sensible number of outputs.
pub fn check_n_outputs(n_outputs: i64, start_str: &str) -> Result<()> {
    if n_outputs < 1 && n_outputs != UNLIMITED_OUTPUTS {
        return Err(anyhow!(
            "n_outputs must be 1 or more, or -1 for as many as the model emits, got {n_outputs}"
        ));
    }
    if n_outputs != 1 && start_str.is_empty() {
        return Err(anyhow!(
            "n_outputs = {n_outputs} needs start_str and stop_str: outputs are counted by those \
             delimiters, and without them the whole reply is one output"
        ));
    }
    Ok(())
}

#[derive(Debug)]
pub struct ChatArgs {
    pub messages: Vec<Map<String, Value>>,
    pub completion_args: Map<String, Value>,
    pub start_str: String,
    pub stop_str: String,
    pub hide_start_str: String,
    pub hide_stop_str: String,
    pub n_outputs: i64,
    pub show: bool,
    pub choices_list: Option<Vec<String>>,
    pub extra_body: Map<String, Value>,
    pub api_url: String,
    pub api_key: String,
    /// Reports the number of finished outputs as they finish, so a caller can publish progress
    /// while the reply is still streaming. Sends the final total once the stream ends.
    pub outputs_done: Option<tokio::sync::mpsc::UnboundedSender<usize>>,
}

pub struct ChatResult {
    pub outputs: Vec<String>,
    pub visual_output: String,
    pub raw: String,
    pub stats: ChatStats,
    /// Native function/tool calls the model emitted this turn, assembled from the streamed
    /// `delta.tool_calls` fragments. `arguments` is the raw JSON string the model produced; the
    /// runtime parses it into an object (or an `Error: …` string) when building the chat envelope.
    pub tool_calls: Vec<ToolCall>,
    /// Why the server ended the completion (`stop`, `length`, `tool_calls`, …), as last reported.
    pub finish_reason: Option<String>,
}

/// One native tool call, reassembled across stream chunks (id/name arrive once, `arguments`
/// streams in fragments concatenated in order).
#[derive(Debug, Default, Clone)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Folds a chunk's `choices[0].delta.tool_calls` into the per-index accumulator. The model streams
/// each call under a stable `index`; `id`/`function.name` arrive once and `function.arguments` in
/// pieces, so we extend by index and append argument fragments.
fn accumulate_tool_calls(chunk: &Value, acc: &mut Vec<ToolCall>) {
    let Some(calls) = chunk
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("delta"))
        .and_then(|d| d.get("tool_calls"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for call in calls {
        let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        while acc.len() <= index {
            acc.push(ToolCall::default());
        }
        let slot = &mut acc[index];
        if let Some(id) = call.get("id").and_then(Value::as_str) {
            if !id.is_empty() {
                slot.id = id.to_string();
            }
        }
        if let Some(function) = call.get("function") {
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                slot.name.push_str(name);
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                slot.arguments.push_str(arguments);
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatStats {
    pub cache_tokens_reused: Option<u64>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub prompt_tokens_per_second: Option<f64>,
    pub generation_tokens_per_second: Option<f64>,
    /// Speculative decoding: tokens drafted, and how many of them the model accepted.
    pub draft_tokens: Option<u64>,
    pub draft_tokens_accepted: Option<u64>,
}

pub struct ChatStreamCallbacks<'a> {
    pub on_raw_text: Option<&'a mut dyn FnMut(&str) -> Result<()>>,
    pub on_visual_text: Option<&'a mut dyn FnMut(&str) -> Result<()>>,
    pub on_reasoning_text: Option<&'a mut dyn FnMut(&str) -> Result<()>>,
}

impl<'a> Default for ChatStreamCallbacks<'a> {
    fn default() -> Self {
        Self {
            on_raw_text: None,
            on_visual_text: None,
            on_reasoning_text: None,
        }
    }
}

struct ChatChunkDelta<'a> {
    content: &'a str,
    reasoning_content: &'a str,
    finish_reason: Option<&'a str>,
}

pub(crate) fn build_chat_request_body(args: &ChatArgs) -> Map<String, Value> {
    let mut request = args.completion_args.clone();
    request.insert(
        "messages".to_string(),
        Value::Array(args.messages.iter().cloned().map(Value::Object).collect()),
    );
    request.insert("stream".to_string(), Value::Bool(true));

    if !args.extra_body.is_empty() {
        for (k, v) in args.extra_body.iter() {
            request.insert(k.clone(), v.clone());
        }
    }

    if request.contains_key("max_completion_tokens") {
        if let Some(v) = request.remove("max_completion_tokens") {
            request.insert("max_tokens".to_string(), v);
        }
    }

    coerce_request_scalars(&mut request);

    if let Some(choices) = &args.choices_list {
        let schema = json!({
            "type": "object",
            "properties": { "choice": { "enum": choices } },
            "required": ["choice"],
            "additionalProperties": false
        });
        let prompt = format!(
            "Respond only with a valid JSON object conforming to this schema: {}. Do not add any additional text.",
            schema
        );
        let mut msgs = args.messages.clone();
        msgs.push(map_message("user", &prompt));
        request.insert(
            "messages".to_string(),
            Value::Array(msgs.into_iter().map(Value::Object).collect()),
        );
        request.insert(
            "response_format".to_string(),
            json!({"type":"json_schema","json_schema":schema}),
        );
    }

    request
}

/// Keys whose values must stay strings (or already-structured JSON) on the wire, even when
/// the text looks numeric — e.g. a model name, a numeric `stop` token, or a user id.
const NON_NUMERIC_REQUEST_KEYS: &[&str] = &[
    "model",
    "messages",
    "response_format",
    "stop",
    "user",
    "tools",
    "tool_choice",
];

/// Since every value reaches us as a string now, convert the numeric/boolean-looking ones
/// back to real JSON so the OpenAI-style API receives `temperature: 1`, not `"1"`. This
/// reproduces what the parser used to do, but at the request boundary instead of globally.
fn coerce_request_scalars(request: &mut Map<String, Value>) {
    for (key, value) in request.iter_mut() {
        if NON_NUMERIC_REQUEST_KEYS.contains(&key.as_str()) {
            continue;
        }
        let taken = std::mem::replace(value, Value::Null);
        *value = coerce_scalar_value(taken);
    }
}

fn coerce_scalar_value(value: Value) -> Value {
    match value {
        Value::String(s) => coerce_scalar_string(&s),
        Value::Array(arr) => Value::Array(arr.into_iter().map(coerce_scalar_value).collect()),
        Value::Object(obj) => Value::Object(
            obj.into_iter()
                .map(|(k, v)| (k, coerce_scalar_value(v)))
                .collect(),
        ),
        other => other,
    }
}

fn coerce_scalar_string(s: &str) -> Value {
    match s {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    if let Ok(n) = s.parse::<i64>() {
        return Value::Number(n.into());
    }
    if is_decimal(s) {
        if let Ok(f) = s.parse::<f64>() {
            if let Some(n) = serde_json::Number::from_f64(f) {
                return Value::Number(n);
            }
        }
    }
    Value::String(s.to_string())
}

/// A plain decimal like `0.7` or `-1.5` — deliberately not scientific notation, `inf`, or
/// `nan`, which `f64::parse` would otherwise accept.
fn is_decimal(s: &str) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    let mut saw_dot = false;
    let mut saw_digit = false;
    for ch in body.chars() {
        match ch {
            '0'..='9' => saw_digit = true,
            '.' if !saw_dot => saw_dot = true,
            _ => return false,
        }
    }
    saw_digit && saw_dot
}

pub(crate) fn normalize_api_base_url(api_url: &str) -> String {
    let base = api_url.trim_end_matches('/');
    if let Some(stripped) = base.strip_suffix("/v1/chat/completions") {
        stripped.to_string()
    } else if let Some(stripped) = base.strip_suffix("/chat/completions") {
        stripped.to_string()
    } else if let Some(stripped) = base.strip_suffix("/v1") {
        stripped.to_string()
    } else {
        base.to_string()
    }
}

pub async fn run_chat(
    args: ChatArgs,
    mut callbacks: ChatStreamCallbacks<'_>,
) -> Result<ChatResult> {
    if (!args.start_str.is_empty()) ^ (!args.stop_str.is_empty()) {
        return Err(anyhow!(
            "You can either set both start_str and stop_str or none."
        ));
    }
    check_n_outputs(args.n_outputs, &args.start_str)?;
    if args.choices_list.is_some() {
        if !args.start_str.is_empty() {
            return Err(anyhow!("Filtering is not supported when using choices."));
        }
        if args.n_outputs != 1 {
            return Err(anyhow!(
                "Multiple outputs not supported when using choices."
            ));
        }
    }

    let request = build_chat_request_body(&args);

    let url = normalize_api_url(&args.api_url);
    let client = reqwest::Client::new();
    let res = client
        .post(&url)
        .bearer_auth(&args.api_key)
        .json(&request)
        .send()
        .await
        .map_err(|err| anyhow!(format_transport_error("POST", &url, &err)))?;

    if !res.status().is_success() {
        let status = res.status();
        let headers = res.headers().clone();
        let body = match res.bytes().await {
            Ok(body) => body,
            Err(err) => {
                return Err(anyhow!(format_http_error(
                    "POST",
                    &url,
                    status,
                    &headers,
                    None,
                    Some(&err),
                )));
            }
        };
        return Err(anyhow!(format_http_error(
            "POST",
            &url,
            status,
            &headers,
            Some(body.as_ref()),
            None,
        )));
    }

    let mut output_filter = OutputFilter::new(
        &args.start_str,
        &args.stop_str,
        output_limit(args.n_outputs),
        is_multi_output(args.n_outputs),
    );
    let mut hide_filter = InvertedFilter::new(&args.hide_start_str, &args.hide_stop_str);
    let mut raw = String::new();
    let mut visual_output = String::new();
    let mut ran_out_of_context = false;
    let mut stats = ChatStats::default();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut finish_reason: Option<String> = None;

    let mut outputs_done_sent = 0usize;
    let mut stream = res.bytes_stream().eventsource();
    while let Some(event) = stream.next().await {
        let event = event.map_err(|err| anyhow!(format_stream_error("POST", &url, &err)))?;
        if event.data == "[DONE]" {
            break;
        }
        let chunk: Value = serde_json::from_str(&event.data)
            .map_err(|e| anyhow!("the model server sent an event that is not JSON ({e}): {}", event.data))?;
        // A server that fails mid-stream sends `{"error": …}` in place of a chunk.
        if let Some(error) = chunk.get("error") {
            return Err(anyhow!("the model server reported an error mid-stream: {error}"));
        }
        update_chat_stats(&mut stats, &chunk);
        accumulate_tool_calls(&chunk, &mut tool_calls);
        let delta = extract_chunk_delta(&chunk);
        if delta.finish_reason == Some("length") {
            ran_out_of_context = true;
        }
        if let Some(reason) = delta.finish_reason {
            finish_reason = Some(reason.to_string());
        }
        // Reasoning traces stay out of raw/output extraction. Only normal content is
        // appended to `raw` and filtered into task outputs.
        if !delta.reasoning_content.is_empty() {
            process_reasoning_delta(delta.reasoning_content, &mut callbacks)?;
        }
        if !delta.content.is_empty() {
            process_chat_delta(
                delta.content,
                &mut output_filter,
                &mut hide_filter,
                args.show,
                &mut raw,
                &mut visual_output,
                &mut callbacks,
            )?;
            // Report each output the moment its `stop_str` lands, so a progress reader sees it
            // while the rest is still generating.
            if let Some(sender) = &args.outputs_done {
                let done = output_filter.completed();
                if done > outputs_done_sent {
                    outputs_done_sent = done;
                    let _ = sender.send(done);
                }
            }
        }
    }

    if ran_out_of_context {
        return Err(anyhow!("Generation exceeded context length."));
    }

    if let Some(_) = args.choices_list {
        let parsed: Value = serde_json::from_str(&raw)?;
        let choice = parsed
            .get("choice")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("Choice schema response missing 'choice'"))?;
        return Ok(ChatResult {
            outputs: vec![choice.to_string()],
            visual_output,
            raw,
            stats,
            tool_calls,
            finish_reason,
        });
    }

    let outputs: Vec<String> = output_filter
        .outputs()
        .into_iter()
        .map(|o| o.trim().to_string())
        .collect();
    // The stream is over, so the last output is finished too — including the undelimited case,
    // where the whole completion is one output that only ends here.
    if let Some(sender) = &args.outputs_done {
        if outputs.len() > outputs_done_sent {
            let _ = sender.send(outputs.len());
        }
    }
    // Drop fully-empty accumulator slots (an index that only ever carried whitespace), keeping
    // calls that actually named a function.
    tool_calls.retain(|c| !c.name.is_empty());
    Ok(ChatResult {
        outputs,
        visual_output,
        raw,
        stats,
        tool_calls,
        finish_reason,
    })
}

fn extract_chunk_delta(chunk: &Value) -> ChatChunkDelta<'_> {
    let choice = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());
    let delta = choice.and_then(|v| v.get("delta"));
    ChatChunkDelta {
        content: delta
            .and_then(|v| v.get("content"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        reasoning_content: delta
            .and_then(|v| v.get("reasoning_content"))
            .and_then(Value::as_str)
            .unwrap_or(""),
        finish_reason: choice
            .and_then(|v| v.get("finish_reason"))
            .and_then(Value::as_str),
    }
}

fn process_chat_delta(
    delta: &str,
    output_filter: &mut OutputFilter,
    hide_filter: &mut InvertedFilter,
    show: bool,
    raw: &mut String,
    visual_output: &mut String,
    callbacks: &mut ChatStreamCallbacks<'_>,
) -> Result<()> {
    raw.push_str(delta);
    if let Some(cb) = callbacks.on_raw_text.as_mut() {
        cb(delta)?;
    }

    let fragment = output_filter.update(delta);
    let visual_fragment = hide_filter.update(&fragment);
    if !visual_fragment.is_empty() {
        // The callback fires regardless of `show`: it drives both terminal display and TTS, and
        // `show = false` means "don't print this", not "don't speak it". The consumer decides what
        // to do with the text; only the recorded `visual_output` (what was actually displayed) is
        // gated here.
        if let Some(cb) = callbacks.on_visual_text.as_mut() {
            cb(&visual_fragment)?;
        }
        if show {
            visual_output.push_str(&visual_fragment);
        }
    }

    Ok(())
}

fn process_reasoning_delta(delta: &str, callbacks: &mut ChatStreamCallbacks<'_>) -> Result<()> {
    if let Some(cb) = callbacks.on_reasoning_text.as_mut() {
        cb(delta)?;
    }
    Ok(())
}

/// The endpoint when no `api_url` is given: `OPENAI_BASE_URL` if set, else a local server.
pub(crate) fn default_api_url() -> String {
    std::env::var("OPENAI_BASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| "http://0.0.0.0:8080".to_string())
}

/// The key when no `api_key` is given: `OPENAI_API_KEY` if set, else a placeholder that local
/// servers ignore.
pub(crate) fn default_api_key() -> String {
    std::env::var("OPENAI_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .unwrap_or_else(|| "unused".to_string())
}

fn normalize_api_url(api_url: &str) -> String {
    let base = normalize_api_base_url(api_url);
    if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

fn update_chat_stats(stats: &mut ChatStats, chunk: &Value) {
    if let Some(usage) = chunk.get("usage").and_then(Value::as_object) {
        if let Some(tokens) = get_u64(usage, "prompt_tokens") {
            stats.prompt_tokens = Some(tokens);
        }
        if let Some(tokens) = get_u64(usage, "completion_tokens") {
            stats.completion_tokens = Some(tokens);
        }
        if let Some(tokens) = get_u64(usage, "total_tokens") {
            stats.total_tokens = Some(tokens);
        }
    }

    if let Some(timings) = chunk.get("timings").and_then(Value::as_object) {
        if let Some(tokens) = get_u64(timings, "cache_n") {
            stats.cache_tokens_reused = Some(tokens);
        }
        if stats.prompt_tokens.is_none() {
            if let (Some(cache_tokens), Some(prompt_tokens)) =
                (get_u64(timings, "cache_n"), get_u64(timings, "prompt_n"))
            {
                stats.prompt_tokens = Some(cache_tokens.saturating_add(prompt_tokens));
            }
        }
        if stats.completion_tokens.is_none() {
            if let Some(tokens) = get_u64(timings, "predicted_n") {
                stats.completion_tokens = Some(tokens);
            }
        }
        if stats.total_tokens.is_none() {
            if let (Some(prompt_tokens), Some(completion_tokens)) =
                (stats.prompt_tokens, stats.completion_tokens)
            {
                stats.total_tokens = Some(prompt_tokens.saturating_add(completion_tokens));
            }
        }
        if let Some(speed) = get_f64(timings, "prompt_per_second") {
            stats.prompt_tokens_per_second = Some(speed);
        }
        if let Some(speed) = get_f64(timings, "predicted_per_second") {
            stats.generation_tokens_per_second = Some(speed);
        }
        if let Some(tokens) = get_u64(timings, "draft_n") {
            stats.draft_tokens = Some(tokens);
        }
        if let Some(tokens) = get_u64(timings, "draft_n_accepted") {
            stats.draft_tokens_accepted = Some(tokens);
        }
    }
}

fn get_u64(map: &Map<String, Value>, key: &str) -> Option<u64> {
    map.get(key).and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
    })
}

fn get_f64(map: &Map<String, Value>, key: &str) -> Option<f64> {
    map.get(key).and_then(Value::as_f64)
}

fn map_message(role: &str, content: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("role".to_string(), Value::String(role.to_string()));
    m.insert("content".to_string(), Value::String(content.to_string()));
    m
}

fn format_http_error(
    method: &str,
    url: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: Option<&[u8]>,
    body_error: Option<&reqwest::Error>,
) -> String {
    let body_text = body
        .map(|body| String::from_utf8_lossy(body).trim().to_string())
        .unwrap_or_default();
    let mut lines = vec![
        format!("Chat request failed: {method} {url}"),
        format!("status: {status}"),
    ];

    if let Some(content_type) = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        if !content_type.is_empty() {
            lines.push(format!("content-type: {content_type}"));
        }
    }
    if let Some(request_id) = headers.get("x-request-id").and_then(|v| v.to_str().ok()) {
        if !request_id.is_empty() {
            lines.push(format!("request-id: {request_id}"));
        }
    }
    if let Some(retry_after) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
    {
        if !retry_after.is_empty() {
            lines.push(format!("retry-after: {retry_after}"));
        }
    }
    if let Some(err) = body_error {
        lines.push(format!("response-body-read-error: {err}"));
        lines.extend(format_error_sources(err));
    }
    if let Some(detail) = extract_error_detail_from_json(&body_text) {
        if !detail.is_empty() {
            lines.push(format!("error: {}", truncate_middle(&detail, 1500)));
        }
    }
    if !body_text.is_empty() {
        lines.push(format!("body: {}", truncate_middle(&body_text, 3000)));
    }

    lines.join("\n")
}

fn format_transport_error(method: &str, url: &str, err: &reqwest::Error) -> String {
    let mut lines = vec![
        format!("Chat request failed before receiving a response: {method} {url}"),
        format!("error: {err}"),
    ];
    let kind = reqwest_error_kind(err);
    if !kind.is_empty() {
        lines.push(format!("kind: {}", kind.join(", ")));
    }
    if let Some(status) = err.status() {
        lines.push(format!("status: {status}"));
    }
    lines.extend(format_error_sources(err));
    lines.join("\n")
}

fn format_stream_error<E>(
    method: &str,
    url: &str,
    err: &eventsource_stream::EventStreamError<E>,
) -> String
where
    E: StdError + Send + Sync + 'static,
{
    let mut lines = vec![
        format!("Chat response stream failed: {method} {url}"),
        format!("error: {err}"),
    ];
    lines.extend(format_error_sources(err));
    lines.join("\n")
}

fn reqwest_error_kind(err: &reqwest::Error) -> Vec<&'static str> {
    let mut kinds = Vec::new();
    if err.is_connect() {
        kinds.push("connect");
    }
    if err.is_timeout() {
        kinds.push("timeout");
    }
    if err.is_request() {
        kinds.push("request");
    }
    if err.is_body() {
        kinds.push("body");
    }
    if err.is_decode() {
        kinds.push("decode");
    }
    if err.is_redirect() {
        kinds.push("redirect");
    }
    kinds
}

fn format_error_sources(err: &dyn StdError) -> Vec<String> {
    let mut lines = Vec::new();
    let mut index = 0;
    let mut current = err.source();
    while let Some(source) = current {
        lines.push(format!("source[{index}]: {source}"));
        current = source.source();
        index += 1;
    }
    lines
}

fn extract_error_detail_from_json(body_text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body_text).ok()?;

    if let Some(error) = value.get("error") {
        if let Some(text) = extract_error_text(error) {
            return Some(text);
        }
    }
    if let Some(message) = value.get("message") {
        if let Some(text) = extract_error_text(message) {
            return Some(text);
        }
    }
    if let Some(detail) = value.get("detail") {
        if let Some(text) = extract_error_text(detail) {
            return Some(text);
        }
    }
    None
}

fn extract_error_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(extract_error_text).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("; "))
            }
        }
        Value::Object(map) => {
            let mut parts = Vec::new();
            if let Some(v) = map.get("message").and_then(extract_error_text) {
                parts.push(v);
            }
            if let Some(v) = map.get("detail").and_then(extract_error_text) {
                parts.push(v);
            }
            if let Some(v) = map.get("details").and_then(extract_error_text) {
                parts.push(v);
            }
            if let Some(v) = map.get("type").and_then(Value::as_str) {
                parts.push(format!("type={v}"));
            }
            if let Some(v) = map.get("code") {
                match v {
                    Value::String(s) => parts.push(format!("code={s}")),
                    Value::Number(n) => parts.push(format!("code={n}")),
                    _ => {}
                }
            }
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("; "))
            }
        }
        _ => None,
    }
}

fn truncate_middle(text: &str, max_len: usize) -> String {
    let len = text.chars().count();
    if len <= max_len {
        return text.to_string();
    }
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accumulate_tool_calls_reassembles_fragmented_stream() {
        let mut acc = Vec::new();
        // id + name + first argument fragment arrive together...
        accumulate_tool_calls(
            &json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "call_1", "function": {"name": "shell", "arguments": "{\"cmd"}}
            ]}}]}),
            &mut acc,
        );
        // ...the rest of the arguments stream in a later chunk under the same index.
        accumulate_tool_calls(
            &json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "\":\"ls\"}"}}
            ]}}]}),
            &mut acc,
        );
        assert_eq!(acc.len(), 1);
        assert_eq!(acc[0].id, "call_1");
        assert_eq!(acc[0].name, "shell");
        assert_eq!(acc[0].arguments, "{\"cmd\":\"ls\"}");
    }

    #[test]
    fn request_scalars_coerce_back_to_json_types() {
        let mut request: Map<String, Value> = serde_json::from_value(json!({
            "model": "gpt-4",
            "temperature": "0.7",
            "seed": "42",
            "stream": "true",
            "stop": "3",
            "chat_template_kwargs": {"enable_thinking": "false", "grammar": "root ::= x"}
        }))
        .unwrap();

        coerce_request_scalars(&mut request);

        // Numeric/boolean-looking values become real JSON for the API...
        assert_eq!(request["temperature"], json!(0.7));
        assert_eq!(request["seed"], json!(42));
        assert_eq!(request["stream"], json!(true));
        // ...including inside nested extra_body objects.
        assert_eq!(request["chat_template_kwargs"]["enable_thinking"], json!(false));
        assert_eq!(request["chat_template_kwargs"]["grammar"], json!("root ::= x"));
        // String-valued keys are left alone even when they look numeric.
        assert_eq!(request["model"], json!("gpt-4"));
        assert_eq!(request["stop"], json!("3"));
    }

    #[test]
    fn n_outputs_must_name_a_number_of_outputs() {
        // Unlimited and any positive count are fine; anything else names nothing.
        check_n_outputs(1, "").expect("the default needs no delimiters");
        check_n_outputs(3, "<s>").expect("a count with delimiters is fine");
        check_n_outputs(UNLIMITED_OUTPUTS, "<s>").expect("unlimited with delimiters is fine");

        let err = check_n_outputs(0, "<s>").expect_err("zero outputs is not a request");
        assert!(err.to_string().contains("must be 1 or more"), "{err}");
        let err = check_n_outputs(-2, "<s>").expect_err("-2 means nothing");
        assert!(err.to_string().contains("must be 1 or more"), "{err}");
        // Counting outputs takes delimiters to count between, so asking for several without them
        // would retry forever against a reply that can only ever be one output.
        let err = check_n_outputs(3, "").expect_err("a count needs delimiters");
        assert!(err.to_string().contains("needs start_str"), "{err}");
    }

    #[test]
    fn output_limit_and_shape_follow_n_outputs() {
        assert_eq!(output_limit(1), Some(1));
        assert_eq!(output_limit(4), Some(4));
        assert_eq!(output_limit(UNLIMITED_OUTPUTS), None);
        assert!(!is_multi_output(1));
        assert!(is_multi_output(2));
        // Unlimited returns a list even if the model happens to emit one output.
        assert!(is_multi_output(UNLIMITED_OUTPUTS));
    }

    #[test]
    fn process_chat_delta_tracks_raw_even_when_not_displayed() {
        let mut output_filter = OutputFilter::new("", "", Some(1), false);
        let mut hide_filter = InvertedFilter::new("", "");
        let mut raw = String::new();
        let mut visual_output = String::new();
        let mut raw_seen = String::new();
        let mut visual_seen = String::new();

        let mut on_raw = |text: &str| -> Result<()> {
            raw_seen.push_str(text);
            Ok(())
        };
        let mut on_visual = |text: &str| -> Result<()> {
            visual_seen.push_str(text);
            Ok(())
        };
        let mut callbacks = ChatStreamCallbacks {
            on_raw_text: Some(&mut on_raw),
            on_visual_text: Some(&mut on_visual),
            on_reasoning_text: None,
        };

        process_chat_delta(
            "partial text",
            &mut output_filter,
            &mut hide_filter,
            false,
            &mut raw,
            &mut visual_output,
            &mut callbacks,
        )
        .expect("delta processing should succeed");

        assert_eq!(raw, "partial text");
        assert_eq!(raw_seen, "partial text");
        // `show = false` keeps the text out of the recorded display output, but the visual callback
        // still sees it — that is the stream TTS speaks from.
        assert!(visual_output.is_empty());
        assert_eq!(visual_seen, "partial text");
    }

    #[test]
    fn process_chat_delta_separates_raw_from_visual_filtered_output() {
        let mut output_filter = OutputFilter::new("<output>", "</output>", Some(1), false);
        let mut hide_filter = InvertedFilter::new("", "");
        let mut raw = String::new();
        let mut visual_output = String::new();
        let mut raw_seen = String::new();
        let mut visual_seen = String::new();

        let mut on_raw = |text: &str| -> Result<()> {
            raw_seen.push_str(text);
            Ok(())
        };
        let mut on_visual = |text: &str| -> Result<()> {
            visual_seen.push_str(text);
            Ok(())
        };
        let mut callbacks = ChatStreamCallbacks {
            on_raw_text: Some(&mut on_raw),
            on_visual_text: Some(&mut on_visual),
            on_reasoning_text: None,
        };

        process_chat_delta(
            "<out",
            &mut output_filter,
            &mut hide_filter,
            true,
            &mut raw,
            &mut visual_output,
            &mut callbacks,
        )
        .expect("first delta should succeed");
        process_chat_delta(
            "put>hello",
            &mut output_filter,
            &mut hide_filter,
            true,
            &mut raw,
            &mut visual_output,
            &mut callbacks,
        )
        .expect("second delta should succeed");

        assert_eq!(raw, "<output>hello");
        assert_eq!(raw_seen, "<output>hello");
        assert_eq!(visual_output, "hello");
        assert_eq!(visual_seen, "hello");
    }

    #[test]
    fn extract_chunk_delta_keeps_reasoning_separate_from_content() {
        let chunk = json!({
            "choices": [{
                "finish_reason": null,
                "delta": {
                    "reasoning_content": "Thinking",
                    "content": null
                }
            }]
        });

        let delta = extract_chunk_delta(&chunk);
        assert_eq!(delta.reasoning_content, "Thinking");
        assert_eq!(delta.content, "");
        assert_eq!(delta.finish_reason, None);
    }

    #[test]
    fn process_reasoning_delta_only_calls_reasoning_callback() {
        let mut seen = String::new();
        let mut on_reasoning = |text: &str| -> Result<()> {
            seen.push_str(text);
            Ok(())
        };
        let mut callbacks = ChatStreamCallbacks {
            on_raw_text: None,
            on_visual_text: None,
            on_reasoning_text: Some(&mut on_reasoning),
        };

        process_reasoning_delta("Thinking", &mut callbacks)
            .expect("reasoning delta processing should succeed");

        assert_eq!(seen, "Thinking");
    }

    #[test]
    fn update_chat_stats_derives_usage_from_timings() {
        let mut stats = ChatStats::default();
        let chunk = json!({
            "timings": {
                "cache_n": 28,
                "prompt_n": 1,
                "predicted_n": 188,
                "prompt_per_second": 7.7,
                "predicted_per_second": 8.8,
                "draft_n": 40,
                "draft_n_accepted": 30
            }
        });

        update_chat_stats(&mut stats, &chunk);
        assert_eq!((stats.draft_tokens, stats.draft_tokens_accepted), (Some(40), Some(30)));

        assert_eq!(stats.prompt_tokens, Some(29));
        assert_eq!(stats.completion_tokens, Some(188));
        assert_eq!(stats.total_tokens, Some(217));
        assert_eq!(stats.prompt_tokens_per_second, Some(7.7));
        assert_eq!(stats.generation_tokens_per_second, Some(8.8));
    }

    #[test]
    fn normalize_api_base_url_strips_completion_suffixes() {
        assert_eq!(
            normalize_api_base_url("http://127.0.0.1:8080/v1/chat/completions"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_api_base_url("http://127.0.0.1:8080/v1"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            normalize_api_base_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
    }

    #[test]
    fn format_http_error_includes_url_status_and_body() {
        let headers = reqwest::header::HeaderMap::from_iter([(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        )]);
        let body = br#"{"error":{"message":"bad prompt","type":"invalid_request_error","code":"bad_prompt"}}"#;

        let formatted = format_http_error(
            "POST",
            "http://localhost:8010/v1/chat/completions",
            reqwest::StatusCode::BAD_REQUEST,
            &headers,
            Some(body),
            None,
        );

        assert!(
            formatted
                .contains("Chat request failed: POST http://localhost:8010/v1/chat/completions")
        );
        assert!(formatted.contains("status: 400 Bad Request"));
        assert!(formatted.contains("content-type: application/json"));
        assert!(
            formatted.contains("error: bad prompt; type=invalid_request_error; code=bad_prompt")
        );
        assert!(formatted.contains(r#"body: {"error":{"message":"bad prompt","type":"invalid_request_error","code":"bad_prompt"}}"#));
    }
}
