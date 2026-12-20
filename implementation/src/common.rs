use crate::model::ProgramLoadContext;
use std::path::PathBuf;

/// The reserved noncharacter that brackets a backreference index in an interpolated pattern. A
/// `{n}` in a match/replace pattern is not resolved to an insert — `interp::mark_pattern_backrefs`
/// rewrites it to `MARK n MARK`, and the matcher below requires the run captured by the n-th `*` to
/// recur there. It is a noncharacter, so it never appears in real text (same premise as blob sentinels).
pub const BACKREF_MARK: char = '\u{FFFF}';

/// Prefix of every insert key the engine mints for itself (a lowered `{f(x)}` call, an index, a
/// destructuring temp, a scope stash). A noncharacter, so a key the program *writes* can never
/// collide: the lexer cannot put one in an identifier. Save states spell it `(inline_…)` instead,
/// since `save_states` lives in the `.ie` source and must stay typeable (see `save::inline_key`).
pub const GENERATED_MARK: char = '\u{FFFE}';

/// The command `value < 'prompt'` lowers to when the parser cannot tell whether `value` is a list
/// (then it is a `user_choice`) or text (a `user_input` with that default); the runtime decides.
pub const INPUT_CMD: &str = "\u{FFFE}input";

/// The output name of `+ = cmd(…)`: the command runs and its result is stored nowhere.
pub const DISCARD: &str = "\u{FFFE}discard";

/// The key a function body's `return(…)` writes; the call's value. Starts with `GENERATED_MARK`.
pub const RETURN_KEY: &str = "\u{FFFE}return";

/// A `{x}...` spread in a list or object literal, a pattern's or a value's: as a list element
/// `{SPREAD: "{x}"}`, as an object entry a key starting with `SPREAD` (numbered, so several fit in
/// one object) with `"{x}"` as its value. Once interpolated, the list's elements or the object's
/// entries take its place (in a pattern, each matched literally).
pub const SPREAD: &str = "\u{FFFE}spread";

/// The keys of a pattern operator node, `{OP: operands}`: `a | b` and a `|{list}` spread are
/// `{OR: [a, b]}` / `{OR: list}`, `a & b` is `{AND: [a, b]}`, `!a` is `{NOT: a}`. They start with
/// `GENERATED_MARK`, so no object a program writes is one.
pub const PATTERN_OR: &str = "\u{FFFE}or";
pub const PATTERN_AND: &str = "\u{FFFE}and";
pub const PATTERN_NOT: &str = "\u{FFFE}not";

/// A pattern seen as an operator node or a leaf value.
pub enum PatternNode<'a> {
    /// The alternatives: an array, or before interpolation the `{list}` a spread names.
    Or(&'a serde_json::Value),
    And(&'a [serde_json::Value]),
    Not(&'a serde_json::Value),
    Leaf,
}

pub fn pattern_node(pattern: &serde_json::Value) -> PatternNode<'_> {
    let Some(obj) = pattern.as_object().filter(|o| o.len() == 1) else {
        return PatternNode::Leaf;
    };
    if let Some(alternatives) = obj.get(PATTERN_OR) {
        PatternNode::Or(alternatives)
    } else if let Some(serde_json::Value::Array(terms)) = obj.get(PATTERN_AND) {
        PatternNode::And(terms)
    } else if let Some(negated) = obj.get(PATTERN_NOT) {
        PatternNode::Not(negated)
    } else {
        PatternNode::Leaf
    }
}

/// A pattern as source text, for diagnostics.
pub fn pattern_source(pattern: &serde_json::Value) -> String {
    use serde_json::Value;
    let join = |terms: &[Value], op: &str| {
        terms.iter().map(|t| match pattern_node(t) {
            PatternNode::Leaf | PatternNode::Not(_) => pattern_source(t),
            _ => format!("({})", pattern_source(t)),
        }).collect::<Vec<_>>().join(op)
    };
    match pattern_node(pattern) {
        PatternNode::Or(Value::Array(terms)) => return join(terms, " | "),
        PatternNode::Or(list) => return format!("|{}", pattern_source(list)),
        PatternNode::And(terms) => return join(terms, " & "),
        PatternNode::Not(negated) => return format!("!{}", pattern_source(negated)),
        PatternNode::Leaf => {}
    }
    match pattern {
        Value::Object(pats) if pats.len() == 1 && pats.contains_key(SPREAD) => {
            format!("{}...", pattern_source(&pats[SPREAD]))
        }
        Value::Object(pats) => {
            let entries: Vec<String> = pats
                .iter()
                .map(|(k, v)| match (k == OBJECT_PATTERN_REST, v.as_str()) {
                    (true, Some(marker)) => marker.to_string(),
                    _ if k.starts_with(SPREAD) => format!("{}...", pattern_source(v)),
                    _ => format!("{}={}", source_text(k), pattern_source(v)),
                })
                .collect();
            format!("({})", entries.join(" "))
        }
        Value::Array(items) => format!("[{}]", items.iter().map(pattern_source).collect::<Vec<_>>().join(" ")),
        Value::String(s) => source_text(s),
        other => other.to_string(),
    }
}

/// In-memory text with its escapes written as source escapes.
fn source_text(text: &str) -> String {
    text.replace(ESCAPE, "\\")
}

/// Marks the character after it as literal in a string held in memory. Before `{`/`}` it is a brace
/// that never interpolates (source `\{`, or a brace in outside text such as user input or a `chat`
/// reply, escaped on the way in), removed when text leaves the program. Before `*`, `+` or `~` in a
/// pattern it is that character rather than a wildcard or the undefined-matcher (source `\*`, or
/// any character of a value interpolated into a pattern). A noncharacter, so no text contains it.
pub const ESCAPE: char = '\u{1FFFE}';

/// `text` as a literal inside a pattern: every `*`, `+` and `~` escaped.
pub fn escape_pattern_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '*' | '+' | '~') {
            out.push(ESCAPE);
        }
        out.push(c);
    }
    out
}

/// Resolves the escapes of `.ie` source text: a `\` always escapes the character after it.
/// `\n` `\t` `\r` are a newline, tab and carriage return, `\\` `\'` `\"` the character itself,
/// `\{` `\}` a brace that never interpolates, and `\*` `\+` `\~` a literal character where a
/// pattern would read a wildcard or the undefined-matcher (`in_pattern`); elsewhere they are the
/// plain character. Any other escape is an error: a backslash is written `\\`.
pub fn unescape_source(raw: &str, in_pattern: bool) -> anyhow::Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some(c @ ('\\' | '\'' | '"')) => out.push(c),
            Some(c @ ('{' | '}')) => {
                out.push(ESCAPE);
                out.push(c);
            }
            Some(c @ ('*' | '+' | '~')) => {
                if in_pattern {
                    out.push(ESCAPE);
                }
                out.push(c);
            }
            Some(c) => anyhow::bail!(
                "'\\{c}' is not an escape; a backslash is written '\\\\' (escapes: \\n \\t \\r \\\\ \\' \\\" \\{{ \\}} \\* \\+ \\~)"
            ),
            None => anyhow::bail!("a lone '\\' ends the text; a backslash is written '\\\\'"),
        }
    }
    Ok(out)
}

/// The key a `**` or `++` entry leaves in an object pattern (`(foo = 1 **)`), with that marker as its
/// value: the subject may have keys beyond the ones named, which `**` captures as an object. Without
/// it an object pattern matches only an object with exactly its keys. Starts with `GENERATED_MARK`,
/// so no key a program writes can collide with it.
pub const OBJECT_PATTERN_REST: &str = "\u{FFFE}rest";

/// Whether `text` can be written as a bare value in `.ie` source and read back unchanged, as a list
/// element, an object key or value, or an assignment's value. It cannot hold whitespace, control
/// characters, a `\` (an escape in bare text) or the punctuation that ends or opens something there
/// (`& | ( ) , = [ ] { }`), nor start with a quote or with `..` (a comment), nor end with `@` (which
/// a space after it makes a replacement), nor be `~` alone (which `name = ~` reads as removal).
/// `parser::tests::bare_values_round_trip_in_every_context` checks this against both parsers.
pub fn is_bare_value(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with("..")
        && !text.starts_with(['\'', '"'])
        && !text.ends_with('@')
        && text != "~"
        && !text.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '\\' | ESCAPE | '&' | '|' | '(' | ')' | ',' | '=' | '[' | ']' | '{' | '}')
        })
}

/// Why a null can never be a program value: the language writes none, and outside JSON is
/// converted on entry (`from_json`). Reaching one is an engine bug.
pub const NO_NULL: &str = "null is not an interpolation-language value";

/// JSON from outside (a model's tool-call arguments) as a program value. The language has strings,
/// lists and objects only: a number or boolean becomes its text, an object entry whose value is
/// null is left out (JSON's way of saying it is absent), and a null list element becomes `''` so
/// the elements after it keep their positions.
pub fn from_json(value: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        Value::Null => Value::String(String::new()),
        Value::Bool(b) => Value::String(b.to_string()),
        Value::Number(n) => Value::String(n.to_string()),
        Value::String(s) => Value::String(s),
        Value::Array(items) => Value::Array(items.into_iter().map(from_json).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k, from_json(v))).collect(),
        ),
    }
}

/// `word` with its indefinite article, for a diagnostic: "a list", "an object".
pub fn with_article(word: &str) -> String {
    let article = if word.starts_with(['a', 'e', 'i', 'o', 'u']) { "an" } else { "a" };
    format!("{article} {word}")
}

pub fn wildcard_match(pattern: &str, s: &str) -> bool {
    wildcard_captures(pattern, s).is_some()
}

/// One token of a pattern that carries backreferences: a literal run, a capturing `*`, or a
/// backreference to an earlier `*`'s capture.
enum PatTok {
    Lit(String),
    /// A wildcard; `true` for a capturing `*`, `false` for `+`.
    Star(bool),
    Backref(usize),
}

/// Splits a backreference-bearing pattern into literal/wildcard/backref tokens, escapes resolved as
/// in [`wildcard_segments`]; a `MARK…MARK` run decodes to its backreference index.
fn tokenize_backref_pattern(pattern: &str) -> Vec<PatTok> {
    let mut toks = Vec::new();
    let mut lit = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ESCAPE if chars.peek().is_some_and(|c| matches!(c, '*' | '+' | '~')) => {
                lit.push(chars.next().expect("peeked"));
            }
            '*' | '+' => {
                toks.push(PatTok::Lit(std::mem::take(&mut lit)));
                toks.push(PatTok::Star(ch == '*'));
            }
            BACKREF_MARK => {
                let mut digits = String::new();
                for d in chars.by_ref() {
                    if d == BACKREF_MARK {
                        break;
                    }
                    digits.push(d);
                }
                toks.push(PatTok::Lit(std::mem::take(&mut lit)));
                toks.push(PatTok::Backref(digits.parse().unwrap_or(0)));
            }
            _ => lit.push(ch),
        }
    }
    toks.push(PatTok::Lit(lit));
    toks
}

/// Matches a backreference-bearing pattern against `text`, returning one capture per `*` (in order)
/// or `None`. `*` is greedy (longest run first, with backtracking); a `Backref(n)` matches the text
/// already captured by the n-th `*` — which is always bound by the time it is reached, since a
/// backreference only ever points at an earlier `*`. A backreference to a not-yet-bound `*` fails
/// the match rather than panicking (the analyzer rejects it up front).
fn backref_captures(pattern: &str, text: &str) -> Option<Vec<String>> {
    let toks = tokenize_backref_pattern(pattern);
    let mut caps = Vec::new();
    backref_match(&toks, text, 0, &mut caps).then_some(caps)
}

fn backref_match(toks: &[PatTok], text: &str, cursor: usize, caps: &mut Vec<String>) -> bool {
    match toks.first() {
        None => cursor == text.len(),
        Some(PatTok::Lit(s)) => {
            text[cursor..].starts_with(s.as_str())
                && backref_match(&toks[1..], text, cursor + s.len(), caps)
        }
        Some(PatTok::Backref(n)) => {
            let Some(expected) = n.checked_sub(1).and_then(|i| caps.get(i)).cloned() else {
                return false;
            };
            text[cursor..].starts_with(expected.as_str())
                && backref_match(&toks[1..], text, cursor + expected.len(), caps)
        }
        Some(PatTok::Star(capture)) => {
            // Greedy: try the longest run this `*` can take first, backtracking shorter.
            let mut ends: Vec<usize> = text[cursor..]
                .char_indices()
                .map(|(i, _)| cursor + i)
                .collect();
            ends.push(text.len());
            for end in ends.into_iter().rev() {
                if *capture {
                    caps.push(text[cursor..end].to_string());
                }
                if backref_match(&toks[1..], text, end, caps) {
                    return true;
                }
                if *capture {
                    caps.pop();
                }
            }
            false
        }
    }
}

/// `*`-wildcard match over strings, returning the captured runs (one per `*`) in source order, or
/// `None` if the pattern does not match. Operates on `&str` directly and leans on the standard
/// library's optimized `str::find`, so it stays fast on long text — the hot path for `replace` and
/// the common (blob-free) `match`. Values carrying embedded blobs are matched by encoding the blob
/// as a reserved sentinel char and matching here, then decoding (see `runtime::structural_match`).
pub fn wildcard_captures(pattern: &str, text: &str) -> Option<Vec<String>> {
    // Backreference patterns take a general backtracking matcher; the common (backref-free) case
    // keeps the optimized segment scan below untouched.
    if pattern.contains(BACKREF_MARK) {
        return backref_captures(pattern, text);
    }
    let (segments, capturing) = wildcard_segments(pattern);
    if segments.len() == 1 {
        return (segments[0] == text).then(Vec::new);
    }
    let first = &segments[0];
    if !text.starts_with(first.as_str()) {
        return None;
    }
    let mut runs = Vec::with_capacity(segments.len() - 1);
    if !str_match_from(&segments, text, 0, first.len(), &mut runs) {
        return None;
    }
    Some(runs.into_iter().zip(capturing).filter(|(_, c)| *c).map(|(run, _)| run).collect())
}

/// Splits a string pattern at its wildcards: the literal runs between them (one more than the
/// wildcards), and per wildcard whether it captures (`*`) or not (`+`). An `ESCAPE` before `*`, `+`
/// or `~` makes that character literal.
pub fn wildcard_segments(pattern: &str) -> (Vec<String>, Vec<bool>) {
    let mut segments = Vec::new();
    let mut capturing = Vec::new();
    let mut current = String::new();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ESCAPE if chars.peek().is_some_and(|c| matches!(c, '*' | '+' | '~')) => {
                current.push(chars.next().expect("peeked"));
            }
            '*' | '+' => {
                segments.push(std::mem::take(&mut current));
                capturing.push(ch == '*');
            }
            _ => current.push(ch),
        }
    }
    segments.push(current);
    (segments, capturing)
}

/// Number of `*` wildcards (capture groups) a string pattern binds.
pub fn wildcard_count(pattern: &str) -> usize {
    wildcard_segments(pattern).1.into_iter().filter(|c| *c).count()
}

fn str_match_from(
    segments: &[String],
    text: &str,
    star_index: usize,
    cursor: usize,
    captures: &mut Vec<String>,
) -> bool {
    let next_literal = segments[star_index + 1].as_str();
    // Try later matches of the next literal first, so a `*` is greedy (matches as much as it can).
    for next_start in str_candidate_starts(text, next_literal, cursor).into_iter().rev() {
        let next_end = next_start + next_literal.len();
        captures.push(text[cursor..next_start].to_string());
        let is_last_star = star_index + 1 == segments.len() - 1;
        let matched = if is_last_star {
            next_end == text.len()
        } else {
            str_match_from(segments, text, star_index + 1, next_end, captures)
        };
        if matched {
            return true;
        }
        captures.pop();
    }
    false
}

fn str_candidate_starts(text: &str, literal: &str, min_start: usize) -> Vec<usize> {
    if min_start > text.len() || !text.is_char_boundary(min_start) {
        return Vec::new();
    }
    if literal.is_empty() {
        let mut starts = text[min_start..]
            .char_indices()
            .map(|(offset, _)| min_start + offset)
            .collect::<Vec<_>>();
        starts.push(text.len());
        return starts;
    }
    if literal.len() > text.len().saturating_sub(min_start) {
        return Vec::new();
    }
    let mut starts = Vec::new();
    let mut search_from = min_start;
    while search_from <= text.len().saturating_sub(literal.len()) {
        let Some(rel) = text[search_from..].find(literal) else {
            break;
        };
        let start = search_from + rel;
        starts.push(start);
        let Some(ch) = text[start..].chars().next() else {
            break;
        };
        search_from = start + ch.len_utf8();
    }
    starts
}

/// Generic `*`-wildcard matcher over a token slice. `*` (the `star` token) matches any run of
/// tokens; every other token matches itself. Returns the captured runs (one per `*`), in source
/// order, or `None` if the pattern does not match. Plain-string matching uses `char` tokens; the
/// `match` command uses characters-or-blobs so a `*` can capture an image without stringifying it.
pub fn glob_captures<T: Clone + PartialEq>(
    pattern: &[T],
    text: &[T],
    star: &T,
) -> Option<Vec<Vec<T>>> {
    let segments: Vec<&[T]> = split_on(pattern, star);
    if segments.len() == 1 {
        return (pattern == text).then(Vec::new);
    }
    let first = segments[0];
    if !text.starts_with(first) {
        return None;
    }
    let mut captures = Vec::with_capacity(segments.len() - 1);
    if match_from(&segments, text, 0, first.len(), &mut captures) {
        Some(captures)
    } else {
        None
    }
}

/// Splits `slice` on every element equal to `sep`, yielding the segments between separators
/// (including empty ones at the ends and between adjacent separators) — like `str::split`.
fn split_on<'a, T: PartialEq>(slice: &'a [T], sep: &T) -> Vec<&'a [T]> {
    let mut segments = Vec::new();
    let mut start = 0;
    for (i, item) in slice.iter().enumerate() {
        if item == sep {
            segments.push(&slice[start..i]);
            start = i + 1;
        }
    }
    segments.push(&slice[start..]);
    segments
}

fn match_from<T: Clone + PartialEq>(
    segments: &[&[T]],
    text: &[T],
    star_index: usize,
    cursor: usize,
    captures: &mut Vec<Vec<T>>,
) -> bool {
    let next_literal = segments[star_index + 1];
    let candidates = candidate_starts(text, next_literal, cursor);
    for next_start in candidates.into_iter().rev() {
        let next_end = next_start + next_literal.len();
        captures.push(text[cursor..next_start].to_vec());
        let is_last_star = star_index + 1 == segments.len() - 1;
        let matched = if is_last_star {
            next_end == text.len()
        } else {
            match_from(segments, text, star_index + 1, next_end, captures)
        };
        if matched {
            return true;
        }
        captures.pop();
    }
    false
}

fn candidate_starts<T: PartialEq>(text: &[T], literal: &[T], min_start: usize) -> Vec<usize> {
    if min_start > text.len() {
        return Vec::new();
    }
    if literal.is_empty() {
        return (min_start..=text.len()).collect();
    }
    if literal.len() > text.len() - min_start {
        return Vec::new();
    }
    let mut starts = Vec::new();
    let mut search_from = min_start;
    while search_from + literal.len() <= text.len() {
        match find_sub(&text[search_from..], literal) {
            Some(rel) => {
                let start = search_from + rel;
                starts.push(start);
                search_from = start + 1;
            }
            None => break,
        }
    }
    starts
}

/// Index of the first occurrence of `needle` in `haystack`, by element equality.
/// Finds the first occurrence of `needle` in `haystack`. Rather than comparing the full needle
/// window at every offset (brute force, O(haystack·needle) — the cause of a wildcard-replace
/// slowdown on long text), it scans for the next position whose *first* token matches, then
/// verifies the tail. That makes it near-linear whenever the leading token is not ubiquitous, while
/// staying generic over the token type — so character text and character-or-blob `match` atoms both
/// take the fast path, with no string-only special case.
fn find_sub<T: PartialEq>(haystack: &[T], needle: &[T]) -> Option<usize> {
    let Some(first) = needle.first() else {
        return Some(0);
    };
    if needle.len() > haystack.len() {
        return None;
    }
    let last_start = haystack.len() - needle.len();
    let mut i = 0;
    while i <= last_start {
        match haystack[i..=last_start].iter().position(|t| t == first) {
            Some(offset) => {
                let start = i + offset;
                if haystack[start + 1..start + needle.len()] == needle[1..] {
                    return Some(start);
                }
                i = start + 1;
            }
            None => return None,
        }
    }
    None
}

pub fn resolve_path(ctx: &ProgramLoadContext, path: &str) -> PathBuf {
    let expanded = shellexpand::tilde(path).to_string();
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        path
    } else {
        ctx.program_dir.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng, rngs::StdRng};

    /// Builds a pattern with `{n}` backreferences encoded as the matcher expects (`MARK n MARK`).
    fn backref(pattern: &str) -> String {
        let mut out = String::new();
        let mut chars = pattern.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '{' {
                let mut digits = String::new();
                while let Some(&d) = chars.peek() {
                    chars.next();
                    if d == '}' {
                        break;
                    }
                    digits.push(d);
                }
                out.push(BACKREF_MARK);
                out.push_str(&digits);
                out.push(BACKREF_MARK);
            } else {
                out.push(ch);
            }
        }
        out
    }

    #[test]
    fn backreference_requires_the_captured_run_to_recur() {
        // `* * {2}*`: prefix, word, the same word again, suffix.
        let p = backref("* * {2}*");
        assert_eq!(
            wildcard_captures(&p, " foo bar bar baz "),
            Some(vec![" foo".into(), "bar".into(), " baz ".into()])
        );
        // No adjacent duplicate: no match.
        assert_eq!(wildcard_captures(&p, " foo bar baz "), None);
    }

    #[test]
    fn backreference_matches_repeated_phrases_not_just_words() {
        // The captured `*` can span spaces, so the same pattern collapses a repeated phrase.
        let p = backref("* * {2}*");
        assert!(wildcard_captures(&p, "x ab cd ab cd y").is_some());
        assert!(wildcard_captures(&p, "x ab cd ef gh y").is_none());
    }

    #[test]
    fn backreference_to_an_unbound_star_never_matches() {
        // `{1}` points at the first `*`, which comes *after* it — unbound when reached.
        let p = backref("{1}*");
        assert_eq!(wildcard_captures(&p, "anything"), None);
    }

    fn regex_reference(pattern: &str, text: &str) -> Option<Vec<String>> {
        let mut regex = String::from("^");
        let mut chars = pattern.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                ESCAPE if chars.peek().is_some_and(|c| matches!(c, '*' | '+' | '~')) => {
                    regex.push_str(&regex::escape(&chars.next().expect("peeked").to_string()));
                }
                '*' => regex.push_str("(.*)"),
                '+' => regex.push_str("(?:.*)"),
                _ => regex.push_str(&regex::escape(&ch.to_string())),
            }
        }
        regex.push('$');
        let compiled = regex::RegexBuilder::new(&regex)
            .dot_matches_new_line(true)
            .build()
            .ok()?;
        let captures = compiled.captures(text)?;
        Some(
            captures
                .iter()
                .skip(1)
                .map(|group| group.map_or_else(String::new, |m| m.as_str().to_string()))
                .collect(),
        )
    }

    #[test]
    fn wildcard_captures_matches_regex_reference_on_known_cases() {
        let cases = [
            ("abc", "abc"),
            ("abc", "ab"),
            ("a*c", "abc"),
            ("*", "abc"),
            ("**", "abc"),
            (
                "*<action-output>*</action-output>*",
                "<action-output>x</action-output>",
            ),
            (
                "*<action-output>*</action-output>*",
                "<action-output>a</action-output><action-output>b</action-output>",
            ),
            ("*\\n*", "a\nb\nc"),
            ("a**b", "axxxb"),
            ("*aa*", "aaa"),
            ("*aa*a", "aaaaa"),
            // `!*` (written `!` here for `ESCAPE`) is a literal asterisk; `+` matches without capturing.
            ("+", "abc"),
            ("a+c*", "abcd"),
            ("*+*", "abc"),
            ("!+", "+"),
            ("!+", "a"),
            ("!*", "*"),
            ("!*", "a"),
            ("a!*c", "a*c"),
            ("a!*c", "abc"),
            ("!*!*", "**"),
            ("*!*", "x*"),
            ("!**", "*abc"),
            ("a!b", "a!b"),
            ("a!b", "axb"),
        ];
        for (pattern, text) in cases {
            let pattern = &pattern.replace("!*", &format!("{ESCAPE}*")).replace("!+", &format!("{ESCAPE}+"));
            assert_eq!(
                wildcard_captures(pattern, text),
                regex_reference(pattern, text),
                "pattern={pattern:?} text={text:?}"
            );
            assert_eq!(
                wildcard_match(pattern, text),
                regex_reference(pattern, text).is_some(),
                "pattern={pattern:?} text={text:?}"
            );
        }
    }

    #[test]
    fn wildcard_captures_matches_regex_reference_on_random_inputs() {
        let mut rng = StdRng::seed_from_u64(7);
        let pattern_chars = ['a', 'b', 'c', '*', '!', '<', '>', '/', ' '];
        let text_chars = ['a', 'b', 'c', '*', '!', '<', '>', '/', ' ', '\n'];
        for _ in 0..2_000 {
            let pattern_len = rng.gen_range(0..16);
            let text_len = rng.gen_range(0..24);
            let pattern = (0..pattern_len)
                .map(|_| pattern_chars[rng.gen_range(0..pattern_chars.len())])
                .collect::<String>();
            let text = (0..text_len)
                .map(|_| text_chars[rng.gen_range(0..text_chars.len())])
                .collect::<String>();
            assert_eq!(
                wildcard_captures(&pattern, &text),
                regex_reference(&pattern, &text),
                "pattern={pattern:?} text={text:?}"
            );
        }
    }
}

#[cfg(test)]
mod from_json_tests {
    use serde_json::json;

    #[test]
    fn outside_json_becomes_strings_lists_and_objects() {
        assert_eq!(
            super::from_json(json!({"n": 3, "b": true, "gone": null, "xs": [1, null, "x"], "o": {"z": null}})),
            json!({"n": "3", "b": "true", "xs": ["1", "", "x"], "o": {}})
        );
    }
}
