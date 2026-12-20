use crate::model::ProgramLoadContext;
use crate::parser::parse_insert_value;
use anyhow::{Context, Result, anyhow};
use chrono::Local;
use serde_json::{Map, Value};
use std::fs;

pub const INSERT_START: char = '{';
pub const INSERT_STOP: char = '}';
pub use crate::common::ESCAPE;

/// An interpolation that resolved to nothing: an unassigned key, an absent object key, or an
/// out-of-range list index. These are the failures a `~` pattern in `?`/`@` catches; every
/// other interpolation error (a list placed in text, a malformed index) is a real bug and stays a
/// hard error. Its `Display` is the full user-facing message, so an uncaught one reads unchanged.
#[derive(Debug)]
pub struct MissingKey(pub String);

impl std::fmt::Display for MissingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MissingKey {}

fn missing_key(message: String) -> anyhow::Error {
    anyhow::Error::new(MissingKey(message))
}

/// Whether `error` is a [`MissingKey`] — a lookup that resolved to nothing, which a `~` pattern catches.
pub fn is_missing_key(error: &anyhow::Error) -> bool {
    error.downcast_ref::<MissingKey>().is_some()
}

/// Reserved object key tagging a *rich text* value: a string that carries embedded blobs, held as
/// an ordered list of parts (each a `Value::String` text run or a blob `Ref`). Produced when a blob
/// is interpolated into surrounding text (`"Look at this {img}"`); plain text with no blob stays a
/// `Value::String`. Like the blob `__ref__` form, it is a single-key object so it can never be
/// confused with a list or a task. A display (`print`) or `chat` command expands it; pure-text
/// contexts reject it, just as they reject a bare blob.
pub const TEXT_KEY: &str = "__text__";

/// The parts of a rich-text value, or `None` if `value` is not one.
pub fn rich_text_parts(value: &Value) -> Option<Vec<Value>> {
    let obj = value.as_object()?;
    if obj.len() != 1 {
        return None;
    }
    obj.get(TEXT_KEY)
        .and_then(Value::as_array)
        .map(|a| a.to_vec())
}

pub fn is_rich_text(value: &Value) -> bool {
    rich_text_parts(value).is_some()
}

/// Folds a parts list into a stored value: a single text run stays a plain string (the common,
/// blob-free case), so only text that actually carries a blob becomes the tagged rich-text form.
pub fn parts_to_value(parts: Vec<Value>) -> Value {
    if parts.iter().any(crate::blob::is_ref) {
        let mut inner = Map::new();
        inner.insert(TEXT_KEY.to_string(), Value::Array(parts));
        Value::Object(inner)
    } else {
        // No blobs: the builder already merged every run into one buffer, so there is at most one
        // string part (or none, for the empty string).
        match parts.into_iter().next() {
            Some(Value::String(s)) => Value::String(s),
            _ => Value::String(String::new()),
        }
    }
}

/// Folds a sequence of values into one text value, merging adjacent text and keeping blobs as
/// embedded parts. The result is a plain string when nothing carries a blob, and rich text when
/// something does — so building text out of images (e.g. `list_join` over a list of images) yields
/// an embeddable rich-text value instead of flattening the images away. Non-blob, non-text values
/// (numbers, nested lists) fold in via their ordinary string form.
pub fn join_values(values: Vec<Value>) -> Value {
    let mut parts: Vec<Value> = Vec::new();
    let mut buf = String::new();
    for v in values {
        fold_value_into_parts(v, &mut buf, &mut parts);
    }
    if !buf.is_empty() {
        parts.push(Value::String(buf));
    }
    parts_to_value(parts)
}

/// Appends one value to a parts stream being built by [`join_values`]: a blob becomes its own part
/// (after flushing pending text), rich text is flattened in, and anything else stringifies into the
/// running text buffer.
fn fold_value_into_parts(value: Value, buf: &mut String, parts: &mut Vec<Value>) {
    if crate::blob::is_ref(&value) {
        if !buf.is_empty() {
            parts.push(Value::String(std::mem::take(buf)));
        }
        parts.push(value);
    } else if let Some(segments) = rich_text_parts(&value) {
        for segment in segments {
            fold_value_into_parts(segment, buf, parts);
        }
    } else {
        buf.push_str(&value_to_string(&value));
    }
}

/// Returns the index of the `}` that closes the `{` at `open`, or `None` when there is
/// no match. Escape-aware (an `ESCAPE`d brace is literal) and nesting-aware.
pub fn matching_close(chars: &[char], open: usize) -> Option<usize> {
    debug_assert_eq!(chars.get(open), Some(&INSERT_START));
    let mut depth = 0usize;
    let mut i = open;
    while i < chars.len() {
        let c = chars[i];
        if c == ESCAPE && matches!(chars.get(i + 1), Some(&n) if n == INSERT_START || n == INSERT_STOP)
        {
            i += 2;
            continue;
        }
        match c {
            INSERT_START => depth += 1,
            INSERT_STOP => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// If `content` is exactly one balanced interpolation (`{...}`) with nothing outside it,
/// returns the inner key expression. Escape-aware, so an escaped `{x}` is not a simple key.
pub fn get_simple_insertkey(content: &str) -> Option<String> {
    let chars: Vec<char> = content.chars().collect();
    if chars.first()? != &INSERT_START {
        return None;
    }
    let close = matching_close(&chars, 0)?;
    if close != chars.len() - 1 {
        return None;
    }
    Some(chars[1..close].iter().collect())
}

pub fn interpolate_inserts(
    inserts: &Map<String, Value>,
    content: &str,
    ctx: &ProgramLoadContext,
    strict: bool,
) -> Result<Value> {
    // A string that is exactly one interpolation resolves to the raw (typed) value of its
    // key, so `x = {list}` keeps the array instead of stringifying it. The key expression
    // itself may contain nested interpolations, which are resolved inside-out.
    if let Some(key_expr) = get_simple_insertkey(content) {
        let key = interpolate_to_string(inserts, &key_expr, ctx, strict)?;
        return resolve_key_value(inserts, &key, ctx, strict);
    }
    // Surrounding text: an embedded blob makes this a rich-text value; otherwise it folds back to a
    // plain string. The analyzer decides whether a rich-text result is allowed where it is stored.
    Ok(parts_to_value(interpolate_to_parts(
        inserts, content, ctx, strict, false,
    )?))
}

/// Interpolates `content` for use in a pattern: what each `{…}` produces matches literally, its
/// `*`, `+` and `~` escaped (`common::escape_pattern_text`), in object keys and list elements too.
pub fn interpolate_pattern_text(inserts: &Map<String, Value>, content: &str, ctx: &ProgramLoadContext) -> Result<Value> {
    if let Some(key_expr) = get_simple_insertkey(content) {
        let key = interpolate_to_string(inserts, &key_expr, ctx, true)?;
        return Ok(escape_pattern_value(resolve_key_value(inserts, &key, ctx, true)?));
    }
    Ok(parts_to_value(interpolate_to_parts(inserts, content, ctx, true, true)?))
}

pub fn escape_pattern_value(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(crate::common::escape_pattern_text(&s)),
        Value::Array(items) => Value::Array(items.into_iter().map(escape_pattern_value).collect()),
        Value::Object(obj) if !crate::blob::is_ref(&Value::Object(obj.clone())) => Value::Object(
            obj.into_iter()
                .map(|(k, v)| (crate::common::escape_pattern_text(&k), escape_pattern_value(v)))
                .collect(),
        ),
        other => other,
    }
}

/// Resolves every `{...}` in `content` to a string. Escaped braces are kept
/// verbatim and never trigger interpolation; they are only removed by `unescape` or when
/// text is rendered to the user/LLM. An unescaped `{` with no matching `}` is an error; a
/// lone `}` is emitted literally.
fn interpolate_to_string(
    inserts: &Map<String, Value>,
    content: &str,
    ctx: &ProgramLoadContext,
    strict: bool,
) -> Result<String> {
    let chars: Vec<char> = content.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == ESCAPE && matches!(chars.get(i + 1), Some(&n) if n == INSERT_START || n == INSERT_STOP)
        {
            out.push(ESCAPE);
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == INSERT_START {
            let close = matching_close(&chars, i).ok_or_else(|| {
                anyhow!("Interpolation error: unmatched '{{' in: {content}")
            })?;
            let key_expr: String = chars[i + 1..close].iter().collect();
            let key = interpolate_to_string(inserts, &key_expr, ctx, strict)?;
            let value = get_interpdata(inserts, &key, ctx, strict)?;
            out.push_str(&render_embedded(&value, &key)?);
            i = close + 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
    Ok(out)
}

/// Like [`interpolate_to_string`], but blob references survive instead of erroring: the result
/// is a list of *parts*, each either a `Value::String` (a text run) or a blob `Ref` value. This
/// is what powers the inline image sugar — `"Check out{image}"` becomes `["Check out", <blob>]`.
/// A run with no blobs yields a single string part, so callers can keep the plain-string path.
/// Lists are still rejected (a list in text is never valid); only blobs split the string.
pub fn interpolate_parts(
    inserts: &Map<String, Value>,
    content: &str,
    ctx: &ProgramLoadContext,
) -> Result<Vec<Value>> {
    // `interpolate_parts` only ever feeds `print`/`chat`, which are strict contexts.
    interpolate_to_parts(inserts, content, ctx, true, false)
}

/// Resolves every `{...}` in `content`, keeping embedded blobs as separate parts instead of
/// stringifying them. The result is a list whose entries are each a `Value::String` text run or a
/// blob `Ref`. A blob splits the surrounding text; a rich-text value is spliced in (its own runs
/// and blobs merged into the stream); a list is still rejected (lists never embed). A run with no
/// blobs collapses to a single string part, so callers can keep the plain-string fast path.
/// With `literal`, interpolated text is escaped for a pattern (see [`interpolate_pattern_text`]).
fn interpolate_to_parts(
    inserts: &Map<String, Value>,
    content: &str,
    ctx: &ProgramLoadContext,
    strict: bool,
    literal: bool,
) -> Result<Vec<Value>> {
    let chars: Vec<char> = content.chars().collect();
    let mut parts: Vec<Value> = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == ESCAPE && matches!(chars.get(i + 1), Some(&n) if n == INSERT_START || n == INSERT_STOP)
        {
            buf.push(ESCAPE);
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == INSERT_START {
            let close = matching_close(&chars, i)
                .ok_or_else(|| anyhow!("Interpolation error: unmatched '{{' in: {content}"))?;
            let key_expr: String = chars[i + 1..close].iter().collect();
            let key = interpolate_to_string(inserts, &key_expr, ctx, strict)?;
            // `{img@50%}` resolves to the blob with its display width set (see resolve_key_value).
            let value = resolve_key_value(inserts, &key, ctx, strict)?;
            push_into_parts(value, &key, &mut buf, &mut parts, literal)?;
            i = close + 1;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    if !buf.is_empty() || parts.is_empty() {
        parts.push(Value::String(buf));
    }
    Ok(parts)
}

/// Appends a resolved interpolation value to a parts stream. A blob is pushed as its own part
/// (flushing the pending text run first); a rich-text value is flattened into the stream; a list
/// is an error; anything else stringifies into the running text buffer.
fn push_into_parts(
    value: Value,
    key: &str,
    buf: &mut String,
    parts: &mut Vec<Value>,
    literal: bool,
) -> Result<()> {
    if crate::blob::is_ref(&value) {
        if !buf.is_empty() {
            parts.push(Value::String(std::mem::take(buf)));
        }
        parts.push(value);
    } else if let Some(segments) = rich_text_parts(&value) {
        for segment in segments {
            push_into_parts(segment, key, buf, parts, literal)?;
        }
    } else if literal {
        buf.push_str(&crate::common::escape_pattern_text(&render_embedded(&value, key)?));
    } else {
        buf.push_str(&render_embedded(&value, key)?);
    }
    Ok(())
}

/// Resolves a key that may carry a blob size modifier (`img@50%`). When the text before the last
/// `@` resolves to a blob, the suffix becomes that blob's display width; otherwise the whole key
/// is looked up unchanged, so `@` stays an ordinary key character for non-blobs. Shared by the
/// whole-string `{key}` path and the parts path, so `{img@50%}` sizes an image anywhere it is
/// interpolated as a value (including inside a `user_choice` option list).
pub fn resolve_key_value(
    inserts: &Map<String, Value>,
    key: &str,
    ctx: &ProgramLoadContext,
    strict: bool,
) -> Result<Value> {
    if let Some((base, width)) = key.rsplit_once('@') {
        if !base.is_empty() && !width.is_empty() {
            // The base lookup is a probe: if it is not a blob, `@` is an ordinary key character
            // and the whole key is looked up below. Probe leniently so a non-blob `a@b` key does
            // not error here before that fallback.
            let base_val = get_interpdata(inserts, base, ctx, false)?;
            if let Some(mut r) = crate::blob::Ref::from_value(&base_val) {
                r.width = Some(width.to_string());
                return Ok(r.to_value());
            }
        }
    }
    get_interpdata(inserts, key, ctx, strict)
}

/// Splits an interpolation key into its base insert key and an index path. `reply[content]` ->
/// `("reply", ["content"])`; `calls[2][name]` -> `("calls", ["2", "name"])`. A key with no bracket
/// suffix — or a malformed one — yields the whole key and an empty path, so it is looked up
/// literally (preserving behaviour for any key that happens to contain a bracket). A segment is an
/// object key, or an integer (1-based, negative from the end) that indexes a list.
pub fn parse_indexed_key(key: &str) -> (&str, Vec<&str>) {
    let Some(open) = key.find('[') else {
        return (key, Vec::new());
    };
    if open == 0 {
        return (key, Vec::new());
    }
    let base = &key[..open];
    let mut segments = Vec::new();
    let mut rest = &key[open..];
    while !rest.is_empty() {
        if !rest.starts_with('[') {
            return (key, Vec::new());
        }
        let Some(close) = rest.find(']') else {
            return (key, Vec::new());
        };
        let segment = &rest[1..close];
        if segment.is_empty() || segment.contains('[') {
            return (key, Vec::new());
        }
        segments.push(segment);
        rest = &rest[close + 1..];
    }
    (base, segments)
}

/// The base insert key of a possibly-indexed key, for the analyzer's definedness and capture-group
/// checks — which care about the key being read, not the path walked into its value.
pub fn index_base(key: &str) -> &str {
    parse_indexed_key(key).0
}

/// Walks one index segment into a resolved value: an object by key, or a list by 1-based integer
/// index (negative counts from the end). Anything else — or an out-of-range/missing segment — is a
/// runtime interpolation error naming the offending key.
fn index_value(value: Value, segment: &str, full_key: &str) -> Result<Value> {
    match value {
        Value::Object(map) => map.get(segment).cloned().ok_or_else(|| {
            missing_key(format!(
                "Interpolation error: '{{{full_key}}}' indexes object key '{segment}', which is \
                 not present."
            ))
        }),
        Value::Array(arr) => {
            // `[from:to]` is a slice (the interpolation shorthand for `list_slice`): 1-based,
            // inclusive on both ends, with negatives counting from the end (`-1` is the last
            // element). Matches the `name[from:to]` expression form and the `list_slice` builtin.
            if let Some((from_str, to_str)) = segment.split_once(':') {
                let bound = |s: &str| -> Result<i64> {
                    s.trim().parse::<i64>().map_err(|_| {
                        anyhow!(
                            "Interpolation error: '{{{full_key}}}' slices a list with '[{segment}]', \
                             but the slice bounds must be integers (e.g. '[2:-1]')."
                        )
                    })
                };
                let from = bound(from_str)?;
                let to = bound(to_str)?;
                if to == 0 {
                    return Ok(Value::Array(Vec::new()));
                }
                return Ok(match slice_indices(from, to, arr.len())? {
                    Some((start, end)) => Value::Array(arr[start..=end].to_vec()),
                    None => Value::Array(Vec::new()),
                });
            }
            let idx: i64 = segment.parse().map_err(|_| {
                anyhow!(
                    "Interpolation error: '{{{full_key}}}' indexes a list with '[{segment}]', but \
                     a list index must be an integer."
                )
            })?;
            let pos = list_index_pos(idx, arr.len()).ok_or_else(|| {
                missing_key(format!(
                    "Interpolation error: '{{{full_key}}}' index [{segment}] is out of bounds for \
                     a list of length {}.",
                    arr.len()
                ))
            })?;
            Ok(arr[pos].clone())
        }
        _ => Err(anyhow!(
            "Interpolation error: '{{{full_key}}}' indexes with '[{segment}]', but the value is \
             neither a list nor an object."
        )),
    }
}

/// Resolves a 1-based index (negative counts from the end) into a 0-based position, or `None` if it
/// falls outside `[1, len]` / `[-len, -1]`. Mirrors the `list_index` command's convention.
fn list_index_pos(idx: i64, len: usize) -> Option<usize> {
    let pos = if idx > 0 {
        idx - 1
    } else if idx < 0 {
        len as i64 + idx
    } else {
        return None;
    };
    (pos >= 0 && pos < len as i64).then_some(pos as usize)
}

/// Resolves a `from:to` slice (1-based, inclusive both ends, negatives from the end) into 0-based
/// `(start, end)` bounds, or `None` for an empty result (`end` before `start`). A 0 lower bound or
/// out-of-range bound is an error. Shared by the `list_slice` command and the `{name[from:to]}`
/// interpolation shorthand so the two cannot diverge.
pub fn slice_indices(from: i64, to: i64, len: usize) -> Result<Option<(usize, usize)>> {
    let len_i = len as i64;
    let start = if from > 0 { from - 1 } else { len_i + from };
    let end = if to > 0 { to - 1 } else { len_i + to };
    if from == 0 {
        return Err(anyhow!(
            "Lower slice index cannot be 0 (1-based): from={from}, to={to}, len={len}"
        ));
    }
    if len == 0 {
        return Ok(None);
    }
    if start < 0 || start >= len_i || end >= len_i {
        return Err(anyhow!(
            "Slice indices out of bounds: from={from}, to={to}, len={len}, resolved_start={start}, resolved_end={end}"
        ));
    }
    if end < start {
        return Ok(None);
    }
    Ok(Some((start as usize, end as usize)))
}

pub fn get_interpdata(
    inserts: &Map<String, Value>,
    insertkey: &str,
    ctx: &ProgramLoadContext,
    strict: bool,
) -> Result<Value> {
    // An indexed key (`reply[content]`, `calls[2][name]`) resolves its base, then walks the index
    // path into the resolved value. The base resolves through this same function (with no path of
    // its own), so all the special-key and lookup logic below still applies.
    let (base, segments) = parse_indexed_key(insertkey);
    if !segments.is_empty() {
        let mut current = get_interpdata(inserts, base, ctx, strict)?;
        for segment in segments {
            current = index_value(current, segment, insertkey)?;
        }
        return Ok(current);
    }

    match insertkey {
        "HH:MM" => {
            let now = Local::now();
            return Ok(Value::String(now.format("%H:%M").to_string()));
        }
        "HH:MM:SS" => {
            let now = Local::now();
            return Ok(Value::String(now.format("%H:%M:%S").to_string()));
        }
        _ => {}
    }

    // Style keys (`{RED}`, `{BOLD}`, `{RESET}`, `{#FFAA00}`) are reserved like `ARG`/`HH:MM`: they
    // resolve to an ANSI escape carried inside the text. It is inert until a display surface renders
    // it (the terminal shows color; `chat` strips it), and survives save/reload because it lives in
    // the stored string. Upper-case only, so a lower-case key of the same name is unaffected.
    if let Some(ansi) = crate::color::style_ansi(insertkey) {
        return Ok(Value::String(ansi));
    }

    if insertkey.starts_with("ARG") && insertkey[3..].chars().all(|c| c.is_ascii_digit()) {
        if let Some(v) = inserts.get(insertkey) {
            return Ok(v.clone());
        }
        return undefined_value(insertkey, strict);
    }

    if let Some(v) = inserts.get(insertkey) {
        return Ok(v.clone());
    }

    if let Some(dir) = ctx.inserts_dir.as_ref() {
        let ie_path = dir.join(format!("{insertkey}.ie"));
        if ie_path.exists() {
            let raw = fs::read_to_string(&ie_path)?;
            let val = parse_insert_value(&raw).with_context(|| format!("reading {}", ie_path.display()))?;
            return Ok(recursive_escape(val));
        }
        let plain_path = dir.join(insertkey);
        if plain_path.exists() {
            let raw = fs::read_to_string(&plain_path)?;
            return Ok(recursive_escape(Value::String(raw.trim().to_string())));
        }
    }

    undefined_value(insertkey, strict)
}

/// What an undefined key resolves to. Interpolating an undefined key is always an error; the
/// analyzer proves every program-level interpolation is assigned first. The lenient (`false`)
/// branch only serves internal, non-user probes — the blob-base existence check and the analyzer's
/// own constant-folding — which must not error on an absent key.
fn undefined_value(key: &str, strict: bool) -> Result<Value> {
    if strict {
        Err(missing_key(format!(
            "Interpolation of undefined key '{key}'. Only program string literals interpolate; \
             assign the key earlier, or write literal braces as '\\{{{key}\\}}'."
        )))
    } else {
        Ok(Value::String(String::new()))
    }
}

pub fn set_interpdata(inserts: &mut Map<String, Value>, key: &str, value: Value) {
    // Assigning a value defines the key — including the empty string. Presence means "was
    // assigned", which is what distinguishes a key set to "" (interpolates to "") from one that
    // was never assigned (a strict-context error). Only `null` (no real `.ie` value produces it;
    // it is the internal "delete") removes the key. To genuinely unset, use `delete_interpdata`.
    if value.is_null() {
        inserts.remove(key);
        return;
    }
    inserts.insert(key.to_string(), value);
}

pub fn delete_interpdata(inserts: &mut Map<String, Value>, key: &str) {
    inserts.remove(key);
}

/// Removes brace escapes (`ESCAPE{` -> `{`) from a single string. Used at output boundaries
/// (chat → LLM, shell command, speak) so external text that was stored escaped is emitted as the
/// literal braces it really contained. `print`/`write` do the same via their own render paths.
pub fn unescape_braces(s: &str) -> String {
    s.replace(&format!("{ESCAPE}{INSERT_START}"), &INSERT_START.to_string())
        .replace(&format!("{ESCAPE}{INSERT_STOP}"), &INSERT_STOP.to_string())
}

pub fn recursive_unescape(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(
            s.replace(
                &format!("{ESCAPE}{INSERT_START}"),
                &INSERT_START.to_string(),
            )
            .replace(&format!("{ESCAPE}{INSERT_STOP}"), &INSERT_STOP.to_string()),
        ),
        Value::Array(arr) => Value::Array(arr.into_iter().map(recursive_unescape).collect()),
        Value::Object(obj) => Value::Object(
            obj.into_iter()
                .map(|(k, v)| {
                    (
                        recursive_unescape(Value::String(k))
                            .as_str()
                            .unwrap()
                            .to_string(),
                        recursive_unescape(v),
                    )
                })
                .collect(),
        ),
        v => v,
    }
}

pub fn recursive_escape(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(
            s.replace(
                &INSERT_START.to_string(),
                &format!("{ESCAPE}{INSERT_START}"),
            )
            .replace(&INSERT_STOP.to_string(), &format!("{ESCAPE}{INSERT_STOP}")),
        ),
        Value::Array(arr) => Value::Array(arr.into_iter().map(recursive_escape).collect()),
        Value::Object(obj) => Value::Object(
            obj.into_iter()
                .map(|(k, v)| {
                    (
                        recursive_escape(Value::String(k))
                            .as_str()
                            .unwrap()
                            .to_string(),
                        recursive_escape(v),
                    )
                })
                .collect(),
        ),
        v => v,
    }
}

pub fn recursive_interpolate(
    inserts: &Map<String, Value>,
    value: Value,
    ctx: &ProgramLoadContext,
    strict: bool,
) -> Result<Value> {
    match value {
        // Interpolation failures are propagated, not swallowed. The validation phase is
        // responsible for proving interpolation cannot fail at runtime, so an error here
        // is a real engine/validation gap that must surface during tests rather than
        // silently leak a raw `{...}` template into a prompt or onto the user's screen.
        // (`interpolate_inserts` already special-cases a whole-string `{key}`, so there
        // is no need for a separate simple-key branch here.)
        Value::String(s) => interpolate_inserts(inserts, &s, ctx, strict),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                // `[{xs}... b]`: the list's elements take the spread's place.
                match item.as_object().filter(|o| o.len() == 1).and_then(|o| o.get(crate::common::SPREAD)) {
                    Some(spread) => match recursive_interpolate(inserts, spread.clone(), ctx, strict)? {
                        Value::Array(elements) => out.extend(elements),
                        other => return Err(crate::runtime::spread_error("list", &other, false)),
                    },
                    None => out.push(recursive_interpolate(inserts, item, ctx, strict)?),
                }
            }
            Ok(Value::Array(out))
        }
        Value::Object(obj) => {
            if let Some(cmd) = obj.get("cmd").and_then(Value::as_str) {
                if cmd == "match" || cmd == "replace" {
                    return Ok(Value::Object(obj));
                }
                if cmd == "proc"
                    || cmd == "parallel_wait"
                    || cmd == "parallel_race"
                    || cmd == "parallel_one_sided"
                    || cmd == "declared_proc"
                {
                    let mut obj = obj;
                    if let Some(tasks_val) = obj.get_mut("tasks") {
                        if let Some(s) = tasks_val.as_str() {
                            if let Some(insertkey) = get_simple_insertkey(s) {
                                let v = get_interpdata(inserts, &insertkey, ctx, strict)?;
                                *tasks_val = v;
                            }
                        } else if let Some(arr) = tasks_val.as_array_mut() {
                            for i in 0..arr.len() {
                                if let Some(s) = arr[i].as_str() {
                                    if let Some(insertkey) = get_simple_insertkey(s) {
                                        let v = get_interpdata(inserts, &insertkey, ctx, strict)?;
                                        arr[i] = v;
                                    }
                                }
                            }
                        }
                    }
                    return Ok(Value::Object(obj));
                }
            }
            // Some commands accept blob references embedded in a text field ("Check out{img}").
            // Those fields are left raw here so the blob survives the generic string pass (which
            // would reject it); the command re-interpolates them with `interpolate_parts`.
            let exempt: &[&str] = match obj.get("cmd").and_then(Value::as_str) {
                Some("chat") => &["messages", "prompt", "system"],
                Some("print") | Some("speak") => &["text"],
                Some("user_input") => &["prompt"],
                Some(c) if c == crate::common::INPUT_CMD => &["prompt"],
                Some("user_choice") => &["description"],
                // A `#( … )`'s source is math whose `{…}` are operands, read one by one.
                Some("math") => &["expression"],
                _ => &[],
            };
            let mut out = Map::new();
            for (k, v) in obj {
                // `({o}... b = 1)`: the object's entries take the spread's place. Entries are
                // written in source order, so a later one replaces an earlier one with its key.
                if k.starts_with(crate::common::SPREAD) {
                    match recursive_interpolate(inserts, v, ctx, strict)? {
                        got @ Value::Object(_) if !crate::blob::is_ref(&got) && !is_rich_text(&got) => {
                            if let Value::Object(entries) = got {
                                out.extend(entries);
                            }
                        }
                        other => return Err(crate::runtime::spread_error("object", &other, false)),
                    }
                    continue;
                }
                let new_k_val = recursive_interpolate(inserts, Value::String(k), ctx, strict)?;
                let new_k = value_to_string(&new_k_val);
                let new_v = if exempt.contains(&new_k.as_str()) {
                    v
                } else {
                    recursive_interpolate(inserts, v, ctx, strict)?
                };
                out.insert(new_k, new_v);
            }
            Ok(Value::Object(out))
        }
        v => Ok(v),
    }
}

/// Rewrites every whole `{n}` (digits only) in a match/replace pattern into the matcher's
/// backreference sentinel, recursively over list/object patterns. Run before ordinary interpolation,
/// so a `{head}`-style key in the same pattern still resolves against the inserts as usual while a
/// `{2}` becomes a backreference to the second `*` instead of an insert lookup. Escaped braces
/// are left untouched, so they stay a literal `{2}`.
pub fn mark_pattern_backrefs(value: Value) -> Value {
    match value {
        Value::String(s) => Value::String(mark_backrefs_in_str(&s)),
        Value::Array(arr) => Value::Array(arr.into_iter().map(mark_pattern_backrefs).collect()),
        Value::Object(obj) => Value::Object(
            obj.into_iter()
                .map(|(k, v)| (k, mark_pattern_backrefs(v)))
                .collect(),
        ),
        v => v,
    }
}

fn mark_backrefs_in_str(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == ESCAPE && matches!(chars.get(i + 1), Some(&n) if n == INSERT_START || n == INSERT_STOP)
        {
            out.push(c);
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if c == INSERT_START {
            if let Some(close) = matching_close(&chars, i) {
                let inner: String = chars[i + 1..close].iter().collect();
                if !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit()) {
                    out.push(crate::common::BACKREF_MARK);
                    out.push_str(&inner);
                    out.push(crate::common::BACKREF_MARK);
                    i = close + 1;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

pub fn extract_insert_keys(value: &Value) -> Vec<String> {
    let mut keys = Vec::new();
    match value {
        Value::String(s) => {
            keys.extend(extract_from_str(s));
        }
        Value::Array(arr) => {
            for v in arr {
                keys.extend(extract_insert_keys(v));
            }
        }
        Value::Object(obj) => {
            for (k, v) in obj {
                keys.extend(extract_from_str(k));
                keys.extend(extract_insert_keys(v));
            }
        }
        _ => {}
    }
    keys
}

fn extract_from_str(s: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut depth = 0;
    let mut current = String::new();
    let mut in_key = false;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            if in_key {
                current.push(ch);
            }
            continue;
        }
        if ch == ESCAPE {
            escaped = true;
            continue;
        }
        if ch == INSERT_START {
            depth += 1;
            if depth == 1 {
                in_key = true;
                current.clear();
                continue;
            }
        }
        if ch == INSERT_STOP {
            if depth == 1 && in_key {
                // The analyzer cares about the base key being read, not the index path walked into
                // its value, so `reply[content]` registers as a read of `reply`.
                keys.push(index_base(&current).to_string());
                in_key = false;
                depth -= 1;
                continue;
            }
            if depth > 0 {
                depth -= 1;
            }
        }
        if in_key {
            current.push(ch);
        }
    }
    keys
}

/// Renders a resolved insert value for placement *inside surrounding text*. Strings embed
/// as-is; a list or object as its one-line source (`value_to_string`). A blob, or text carrying
/// one, has no text form and is an error.
pub fn render_embedded(value: &Value, key: &str) -> Result<String> {
    if crate::blob::is_ref(value) {
        return Err(anyhow!(
            "Interpolation error: cannot place the blob `{{{key}}}` inside text. A blob (e.g. an \
             image from `open`) does not stringify; pass `{{{key}}}` on its own to a `chat` \
             message or to `print`/`user_input`/`user_choice`."
        ));
    }
    if is_rich_text(value) {
        return Err(anyhow!(
            "Interpolation error: `{{{key}}}` is text with an embedded blob, which has no plain-text \
             form here. Use it where a blob is allowed (a `chat` message or a `print`/`user_input`/\
             `user_choice` display)."
        ));
    }
    Ok(value_to_string(value))
}

pub fn value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        // A list or object stringifies to its interpolation-language source on one line, the same
        // writer save states use (`save::format_ie_inline`): `[a b]`, `(k=v k='two words')`. Never
        // JSON: that is only emitted at the chat/API boundary, which serializes separately. A blob
        // (or rich text carrying one) has no plain-text form and never reaches this point:
        // `join_values` keeps it structural and `Str` fields reject it upstream.
        Value::Array(_) | Value::Object(_) => crate::save::format_ie_inline(value),
        Value::Null => unreachable!("{}", crate::common::NO_NULL),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn ctx() -> ProgramLoadContext {
        ProgramLoadContext::new(PathBuf::from("/tmp/interp_test.ie"), None).unwrap()
    }

    fn inserts(pairs: &[(&str, Value)]) -> Map<String, Value> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect()
    }

    fn interp(pairs: &[(&str, Value)], content: &str) -> Value {
        interpolate_inserts(&inserts(pairs), content, &ctx(), false).unwrap()
    }

    #[test]
    fn simple_string_interpolation() {
        assert_eq!(
            interp(&[("name", json!("Ada"))], "Hi {name}!"),
            json!("Hi Ada!")
        );
    }

    #[test]
    fn parse_indexed_key_splits_base_and_path() {
        assert_eq!(parse_indexed_key("reply"), ("reply", vec![]));
        assert_eq!(parse_indexed_key("reply[content]"), ("reply", vec!["content"]));
        assert_eq!(parse_indexed_key("calls[2][name]"), ("calls", vec!["2", "name"]));
        // Malformed or leading-bracket forms fall back to a literal key.
        assert_eq!(parse_indexed_key("[content]"), ("[content]", vec![]));
        assert_eq!(parse_indexed_key("a[b"), ("a[b", vec![]));
        assert_eq!(parse_indexed_key("a[]"), ("a[]", vec![]));
    }

    #[test]
    fn indexes_objects_and_lists() {
        let data = &[(
            "reply",
            json!({"content": "hi", "items": ["x", "y", "z"]}),
        )];
        // Object key, 1-based list index, negative-from-end, and nesting.
        assert_eq!(interp(data, "{reply[content]}"), json!("hi"));
        assert_eq!(interp(data, "{reply[items][1]}"), json!("x"));
        assert_eq!(interp(data, "{reply[items][-1]}"), json!("z"));
        assert_eq!(interp(data, "say {reply[items][2]}!"), json!("say y!"));
    }

    #[test]
    fn slices_lists_in_interpolation() {
        let data = &[("xs", json!(["a", "b", "c", "d", "e"]))];
        // 1-based, inclusive both ends, negatives from the end (the `list_slice` convention).
        assert_eq!(interp(data, "{xs[2:-1]}"), json!(["b", "c", "d", "e"]));
        assert_eq!(interp(data, "{xs[2:3]}"), json!(["b", "c"]));
        assert_eq!(interp(data, "{xs[1:-1]}"), json!(["a", "b", "c", "d", "e"]));
        // end before start, and the `to == 0` case, yield an empty list.
        assert_eq!(interp(data, "{xs[3:2]}"), json!([] as [Value; 0]));
        assert_eq!(interp(data, "{xs[2:0]}"), json!([] as [Value; 0]));
        // A whole-string slice preserves the list type rather than stringifying it.
        assert!(interp(data, "{xs[2:3]}").is_array());
    }

    #[test]
    fn slice_bounds_must_be_integers() {
        let data = &[("xs", json!(["a", "b", "c"]))];
        let err = interpolate_inserts(&inserts(data), "{xs[1:x]}", &ctx(), false).unwrap_err();
        assert!(err.to_string().contains("slice bounds must be integers"), "{err}");
    }

    #[test]
    fn value_to_string_renders_ie_syntax_not_json() {
        // Scalars are unchanged (plain text, unquoted).
        assert_eq!(value_to_string(&json!("shell")), "shell");
        assert_eq!(value_to_string(&json!(42)), "42");
        // Objects and lists become one-line `.ie` source, never JSON: the save-state writer's
        // inline form. Leaf strings are bare when safe and single-quoted when not.
        let tool_call = json!({
            "id": "jEc77bnhaHAUwLhzF6CTCyVaEK3nIQGb",
            "name": "shell",
            "arguments": { "command": "python3 -c \"print('Python is working!')\"" },
        });
        let rendered = value_to_string(&tool_call);
        assert_eq!(
            rendered,
            r#"(id=jEc77bnhaHAUwLhzF6CTCyVaEK3nIQGb name=shell arguments=(command='python3 -c "print(\'Python is working!\')"'))"#
        );
        assert_eq!(crate::parser::parse_insert_value(&rendered).unwrap(), tool_call);

        // Lists are space-separated; an empty string leaf is quoted so it is not lost.
        let list = json!(["a", "b c", "", ["nested", "deep"], {"k": "two words"}]);
        let rendered = value_to_string(&list);
        assert_eq!(rendered, r#"[a 'b c' '' [nested deep] (k='two words')]"#);
        assert_eq!(crate::parser::parse_insert_value(&rendered).unwrap(), list);
    }

    #[test]
    fn indexing_errors_are_reported() {
        let data = inserts(&[("r", json!({"a": "1"}))]);
        // Strict resolution surfaces a missing-key / out-of-range / wrong-type error.
        assert!(interpolate_inserts(&data, "{r[nope]}", &ctx(), true).is_err());
        let list = inserts(&[("r", json!(["a", "b"]))]);
        assert!(interpolate_inserts(&list, "{r[5]}", &ctx(), true).is_err());
        assert!(interpolate_inserts(&list, "{r[x]}", &ctx(), true).is_err());
        let scalar = inserts(&[("r", json!("plain"))]);
        assert!(interpolate_inserts(&scalar, "{r[a]}", &ctx(), true).is_err());
    }

    #[test]
    fn whole_string_key_preserves_type() {
        // `x = {list}` keeps the array rather than stringifying it.
        assert_eq!(
            interp(&[("list", json!([1, 2, 3]))], "{list}"),
            json!([1, 2, 3])
        );
    }

    fn blob(uri: &str) -> Value {
        crate::blob::Ref::new(uri, None).to_value()
    }

    #[test]
    fn blob_embedded_in_text_becomes_rich_text() {
        // A blob in surrounding text yields the tagged rich-text form, with the text split around
        // the image. A bare `{img}` still passes the blob through unchanged.
        let pairs = [("img", blob("a.png"))];
        let rich = interp(&pairs, "see {img} here");
        assert_eq!(
            rich,
            json!({ "__text__": ["see ", { "__ref__": { "uri": "a.png" } }, " here"] })
        );
        assert!(is_rich_text(&rich));
        assert_eq!(interp(&pairs, "{img}"), blob("a.png"));
    }

    #[test]
    fn text_without_a_blob_stays_a_plain_string() {
        assert_eq!(interp(&[("x", json!("hi"))], "say {x}"), json!("say hi"));
    }

    #[test]
    fn rich_text_splices_into_parts_for_display() {
        // A stored rich-text value expands into print/chat parts: its image survives and the
        // surrounding runs merge with the literal text around the interpolation.
        let rich = interp(&[("img", blob("a.png"))], "look {img}!");
        let parts = interpolate_parts(&inserts(&[("cap", rich)]), "intro {cap} outro", &ctx())
            .unwrap();
        assert_eq!(
            parts,
            vec![
                json!("intro look "),
                blob("a.png"),
                json!("! outro"),
            ]
        );
    }

    #[test]
    fn join_values_keeps_blobs_as_rich_text() {
        // Folding values that include a blob yields embeddable rich text, never a flattened
        // `[image: uri]` string — the blob survives as its own part with the text around it.
        let joined = join_values(vec![
            json!("see "),
            blob("a.png"),
            json!(" now"),
        ]);
        assert_eq!(
            joined,
            json!({ "__text__": ["see ", { "__ref__": { "uri": "a.png" } }, " now"] })
        );
        // No blobs: it collapses to a plain string.
        assert_eq!(
            join_values(vec![json!("a"), json!("b"), json!("c")]),
            json!("abc")
        );
    }

    #[test]
    fn nested_keys_resolve_inside_out() {
        let pairs = [("i", json!("2")), ("question-2", json!("Why?"))];
        assert_eq!(interp(&pairs, "{question-{i}}"), json!("Why?"));
    }

    #[test]
    fn double_braces_are_indirection() {
        // `{{x}}` looks up the key whose name is the value of `x`.
        let pairs = [("x", json!("y")), ("y", json!("Z"))];
        assert_eq!(interp(&pairs, "{{x}}"), json!("Z"));
    }

    #[test]
    fn escaped_braces_are_preserved_and_never_interpolate() {
        // This is exactly what the old `〠` sentinel was guarding: an escaped key must
        // survive verbatim even when an insert of that name exists.
        let e = ESCAPE;
        assert_eq!(
            interp(&[("x", json!("LEAK"))], &format!("{e}{{x{e}}}")),
            json!(format!("{e}{{x{e}}}"))
        );
        assert_eq!(
            interp(&[("name", json!("Ada"))], &format!("Hi {{name}}, use {e}{{name{e}}}.")),
            json!(format!("Hi Ada, use {e}{{name{e}}}."))
        );
    }

    #[test]
    fn literal_text_containing_sentinel_char_is_untouched() {
        // The former implementation used '〠' as an internal marker; user data containing
        // it would have been corrupted. It must now pass through unchanged.
        assert_eq!(interp(&[], ".〠 〠."), json!(".〠 〠."));
        assert_eq!(
            interp(&[("name", json!("Ada"))], "{name}〠"),
            json!("Ada〠")
        );
    }

    #[test]
    fn list_embedded_in_text_is_written_as_source() {
        assert_eq!(
            interp(&[("xs", json!(["a", "b c", ["d"]]))], "items: {xs}."),
            json!("items: [a 'b c' [d]].")
        );
    }

    #[test]
    fn whole_string_list_still_passes_through() {
        // The lone `{list}` form is unaffected — it returns the list itself.
        assert_eq!(
            interp(&[("xs", json!(["a", "b"]))], "{xs}"),
            json!(["a", "b"])
        );
    }

    #[test]
    fn string_still_embeds_in_text() {
        assert_eq!(
            interp(&[("who", json!("Ada"))], "hi {who}!"),
            json!("hi Ada!")
        );
    }

    #[test]
    fn missing_key_is_empty_string() {
        assert_eq!(interp(&[], "[{absent}]"), json!("[]"));
    }

    #[test]
    fn blob_size_modifier_sets_width() {
        // `{img@50%}` resolves to the blob with its display width set, anywhere it is interpolated
        // as a value (so it also works for a user_choice option element).
        let blob = json!({"__ref__": {"uri": "/a.png", "mime": "image/png"}});
        let v = interp(&[("img", blob)], "{img@50%}");
        let r = crate::blob::Ref::from_value(&v).expect("still a blob");
        assert_eq!(r.width.as_deref(), Some("50%"));
        assert_eq!(r.uri, "/a.png");
    }

    #[test]
    fn at_modifier_on_non_blob_is_a_literal_key() {
        // When the base isn't a blob, `@` stays an ordinary key character.
        assert_eq!(interp(&[("a@b", json!("X"))], "{a@b}"), json!("X"));
    }

    #[test]
    fn lone_close_brace_is_literal() {
        assert_eq!(interp(&[], "50}"), json!("50}"));
    }

    #[test]
    fn unmatched_open_brace_errors() {
        assert!(interpolate_inserts(&inserts(&[]), "{oops", &ctx(), false).is_err());
    }

    #[test]
    fn simple_insertkey_is_escape_aware() {
        assert_eq!(get_simple_insertkey("{x}"), Some("x".to_string()));
        assert_eq!(get_simple_insertkey("{a-{b}}"), Some("a-{b}".to_string()));
        assert_eq!(get_simple_insertkey("{x}y"), None);
        assert_eq!(get_simple_insertkey(&format!("{ESCAPE}{{x{ESCAPE}}}")), None);
        assert_eq!(get_simple_insertkey("text"), None);
    }

    #[test]
    fn assigning_empty_string_defines_the_key() {
        // An assignment defines the key even when the value is "": presence means "was assigned".
        // This is what lets a strict interpolation of a legitimately-empty value (e.g. a clean
        // command's empty stderr) read back as "" instead of being a "never assigned" error.
        let mut map = Map::new();
        set_interpdata(&mut map, "stderr", json!(""));
        assert_eq!(map.get("stderr"), Some(&json!("")));
        // Strict lookup of a key assigned "" returns "" rather than erroring.
        assert_eq!(get_interpdata(&map, "stderr", &ctx(), true).unwrap(), json!(""));
    }

    #[test]
    fn assigning_null_unsets_the_key() {
        // `null` is the one value that removes a key (the internal "delete"); no real `.ie` value
        // produces it. A genuinely-absent key is still a strict-context error.
        let mut map = inserts(&[("x", json!("v"))]);
        set_interpdata(&mut map, "x", Value::Null);
        assert!(!map.contains_key("x"));
        assert!(get_interpdata(&map, "x", &ctx(), true).is_err());
    }

    #[test]
    fn strict_interpolation_of_never_assigned_key_errors() {
        // Outside `?`/`@` (strict = true), interpolating a key that was never assigned is an
        // error rather than the empty string.
        assert!(interpolate_inserts(&inserts(&[]), "{absent}", &ctx(), true).is_err());
    }
}
