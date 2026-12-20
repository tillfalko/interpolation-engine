//! English text normalization for speech synthesis.
//!
//! [`normalize`] rewrites a chunk of prose into the words a speech model should say: numbers,
//! currencies, units, abbreviations, symbols, dates and times become words, and markdown emphasis and
//! heading markers are dropped. [`sentence_end`] decides, on raw streamed text, whether a terminator
//! ends a sentence.
//!
//! Both decide every `.` through one classifier, `classify_dot`, so they agree: a `.` that
//! `sentence_end` reports as not ending a sentence (decimal point, abbreviation, initial, dotted
//! acronym, file or domain name, list marker) is one `normalize` rewrites away, and every `.` left in
//! `normalize`'s output ends a sentence by the same classifier read with the text complete.
//!
//! Conventions:
//! - A `.` after an ordinary word followed by whitespace ends a sentence, whatever follows.
//! - A `.` after an abbreviation that may close a sentence ("etc.", "Inc.", "a.m.", "U.S.", initials,
//!   units after a number) ends one only when the next word is a capitalized sentence opener ("The",
//!   "He", "I", "Then", ...). Titles ("Mr.", "Dr." before a name, "St." before a name) never do.
//! - `!`, `?` and `‽` end a sentence unless another of them follows ("?!" ends once, at the last) or
//!   the next word starts lowercase (`"Help!" she cried`).
//! - An ellipsis (`…` or a run of two or more `.`) ends a sentence only when whitespace and then an
//!   uppercase letter follow. `normalize` writes every ellipsis as `…`.
//! - Numbers read American style without "and" ("one hundred twelve"); slashed dates read month first
//!   unless the first field exceeds 12; dotted dates (`12.03.2026`) read day first.

use regex::Regex;
use std::sync::LazyLock;

/// Rewrites a chunk of prose into the words a speech model should say: numbers, currencies, units,
/// abbreviations, symbols, dates and times become words, and no `.` is left that does not end a sentence.
///
/// `text` should hold whole sentences: a decision at the end of `text` treats it as the end of the
/// stream. Ellipses become `…`; runs of spaces collapse to one.
pub fn normalize(text: &str) -> String {
    let prepared = prepare(text);
    let mut out = String::with_capacity(prepared.len() * 2);
    let mut pos = 0;
    while pos < prepared.len() {
        if let Some((len, spoken)) = rewrite_at(&prepared, pos) {
            emit(&mut out, &spoken, prepared[pos + len..].chars().next());
            pos += len.max(1);
        } else {
            let c = prepared[pos..].chars().next().unwrap_or(' ');
            out.push(c);
            pos += c.len_utf8();
        }
    }
    enforce_dots(&collapse_spaces(&out))
}

/// Whether the terminator at byte `i` of `text` (`.`, `!`, `?` or `…`) ends a sentence. `None` when the
/// answer depends on text not yet received: `text` is a stream prefix, and e.g. "2." followed by nothing
/// may still become "2.8".
///
/// A terminator that is the last character of `text`, or is followed only by closing quotes or
/// brackets, yields `None`; the caller flushes the remainder at the end of the stream. The lookahead
/// never exceeds the next word. `Some(false)` when `i` is out of range, not on a char boundary, or
/// not at one of `.`, `!`, `?`, `‽`, `…`.
pub fn sentence_end(text: &str, i: usize) -> Option<bool> {
    if i >= text.len() || !text.is_char_boundary(i) {
        return Some(false);
    }
    let c = text[i..].chars().next()?;
    let rest = &text[i + c.len_utf8()..];
    match c {
        '.' => classify_dot(text, i, false).map(|d| d.ends),
        '!' | '?' | '‽' => mark_ends(rest, false),
        '…' => ellipsis_ends(rest, false),
        _ => Some(false),
    }
}

// ---------------------------------------------------------------------------------------------
// Sentence ends
// ---------------------------------------------------------------------------------------------

/// Characters skipped after a terminator before looking for whitespace.
const CLOSERS: &[char] = &['"', '\'', '”', '’', ')', ']', '}', '»', '›', '*', '_', '`'];
/// Characters skipped before the next word.
const OPENERS: &[char] = &['"', '\'', '“', '‘', '(', '[', '{', '«', '‹', '*', '_', '`', '¿', '¡'];

/// Capitalized words that open a sentence; after an abbreviation that may close a sentence, one of
/// these as the next word means it did.
const STARTERS: &[&str] = &[
    "A", "About", "Above", "Across", "Actually", "After", "Afterwards", "Again", "Ah", "All", "Almost",
    "Also", "Although", "Always", "Among", "An", "And", "Another", "Any", "Anyone", "Anything",
    "Anyway", "Are", "Aren", "As", "At", "Back", "Be", "Because", "Before", "Behind", "Being", "Below",
    "Beside", "Besides", "Between", "Beyond", "Both", "But", "By", "Can", "Could", "Couldn", "Despite",
    "Did", "Didn", "Do", "Does", "Doesn", "Don", "During", "Each", "Eight", "Either", "Even",
    "Eventually", "Every", "Everyone", "Everything", "Few", "Finally", "First", "Five", "For", "Four",
    "From", "Had", "Hadn", "Has", "Hasn", "Have", "Haven", "He", "Hence", "Her", "Here", "Hers",
    "Herself", "Him", "Himself", "His", "How", "However", "I", "If", "In", "Indeed", "Inside",
    "Instead", "Is", "Isn", "It", "Its", "Just", "Last", "Later", "Let", "Like", "Luckily", "Many",
    "Maybe", "Me", "Meanwhile", "Might", "Mine", "More", "Moreover", "Most", "Much", "Must", "My",
    "Near", "Neither", "Never", "Next", "Nine", "No", "Nobody", "None", "Nor", "Not", "Nothing", "Now",
    "Of", "Off", "Oh", "Often", "On", "Once", "One", "Only", "Or", "Other", "Others", "Otherwise",
    "Our", "Ours", "Out", "Outside", "Over", "Perhaps", "Please", "Rather", "Second", "Seven",
    "Several", "Shall", "She", "Should", "Shouldn", "Since", "Six", "So", "Some", "Someone",
    "Something", "Sometimes", "Soon", "Still", "Such", "Suddenly", "Ten", "Than", "Thanks", "That",
    "The", "Their", "Theirs", "Them", "Then", "There", "Therefore", "These", "They", "Third", "This",
    "Those", "Though", "Three", "Through", "Thus", "To", "Today", "Together", "Tomorrow", "Tonight",
    "Too", "Two", "Under", "Unfortunately", "Unless", "Unlike", "Until", "Up", "Upon", "Us", "Very",
    "Was", "Wasn", "We", "Well", "Were", "Weren", "What", "Whatever", "When", "Whenever", "Where",
    "Whether", "Which", "While", "Who", "Whoever", "Whom", "Whose", "Why", "Will", "With", "Within",
    "Without", "Won", "Would", "Wouldn", "Yes", "Yesterday", "Yet", "You", "Your", "Yours",
];

fn is_starter(word: &str) -> bool {
    let base = word.split(['\'', '’']).next().unwrap_or(word);
    STARTERS.contains(&base)
}

/// End decision of `!`, `?` or `‽`; `rest` is the text after it.
fn mark_ends(rest: &str, eof: bool) -> Option<bool> {
    if rest.starts_with(['!', '?', '‽', '.', '…']) {
        return Some(false);
    }
    next_case_after(rest, eof, |c| !c.is_lowercase())
}

/// End decision of an ellipsis; `rest` is the text after it.
fn ellipsis_ends(rest: &str, eof: bool) -> Option<bool> {
    next_case_after(rest, eof, char::is_uppercase)
}

/// Skips closers; requires whitespace, then applies `ends` to the first character of the next word.
fn next_case_after(rest: &str, eof: bool, ends: impl Fn(char) -> bool) -> Option<bool> {
    let after = rest.trim_start_matches(CLOSERS);
    match after.chars().next() {
        None => return eof.then_some(true),
        Some(c) if !c.is_whitespace() => return Some(false),
        _ => {}
    }
    match after.trim_start().trim_start_matches(OPENERS).chars().next() {
        None => eof.then_some(true),
        Some(c) => Some(ends(c)),
    }
}

/// The text after a `.` and its whitespace, read as far as a decision needs.
#[derive(Clone, Copy)]
struct Ahead<'a> {
    rest: &'a str,
    /// `rest` runs to the end of the text, not just of the received prefix.
    eof: bool,
}

impl<'a> Ahead<'a> {
    /// The next character; `Some(None)` at the end of the text, `None` when not yet received.
    fn first(&self) -> Option<Option<char>> {
        match self.rest.chars().next() {
            Some(c) => Some(Some(c)),
            None => self.eof.then_some(None),
        }
    }

    /// The next word (letters, with inner apostrophes) and the character after it; the word is empty
    /// when `rest` does not start with a letter. `None` while the word may still grow.
    fn word(&self) -> Option<(&'a str, Option<char>)> {
        let mut end = 0;
        let mut chars = self.rest.char_indices().peekable();
        while let Some((i, c)) = chars.next() {
            if c.is_alphabetic() {
                end = i + c.len_utf8();
                continue;
            }
            if (c == '\'' || c == '’') && end == i && end > 0 {
                match chars.peek() {
                    Some(&(_, n)) if n.is_alphabetic() => continue,
                    None if !self.eof => return None,
                    _ => {}
                }
            }
            return Some((&self.rest[..end], Some(c)));
        }
        self.eof.then_some((&self.rest[..end], None))
    }

    fn starts_with_digit(&self) -> Option<bool> {
        Some(self.first()?.is_some_and(|c| c.is_ascii_digit() || c == '#'))
    }

    /// Whether the next word is a capitalized sentence opener; true at the end of the text.
    fn starts_sentence(&self) -> Option<bool> {
        let Some(c) = self.first()? else { return Some(true) };
        if !c.is_uppercase() {
            return Some(false);
        }
        let (w, after) = self.word()?;
        if w.chars().count() == 1 && after == Some('.') {
            return Some(false);
        }
        Some(is_starter(w))
    }

    /// Whether the next word is capitalized and not a sentence opener, i.e. likely a name.
    fn starts_name(&self) -> Option<bool> {
        let Some(c) = self.first()? else { return Some(false) };
        if !c.is_uppercase() {
            return Some(false);
        }
        let (w, _) = self.word()?;
        Some(!w.is_empty() && !is_starter(w))
    }

    fn starts_roman(&self) -> Option<bool> {
        let (w, _) = self.word()?;
        Some(!w.is_empty() && w.chars().all(|c| "IVXLCDM".contains(c)))
    }
}

/// How a `.` after an abbreviation decides whether it also ends the sentence.
#[derive(Clone, Copy, PartialEq, Debug)]
enum End {
    Never,
    /// Ends when the next word is a capitalized sentence opener.
    Starter,
}

enum Lookup {
    /// An ordinary word: its `.` ends a sentence when whitespace follows.
    Plain,
    /// An abbreviation: spoken form of the token, and its end rule.
    Abbr(String, End),
}

/// Classification of one `.`.
struct Dot {
    ends: bool,
    /// Byte start of the token before the `.`.
    start: usize,
    /// Spoken replacement for `text[start..dot]` when the token is an abbreviation.
    spoken: Option<String>,
}

/// Classifies the `.` at byte `i`. `eof`: `text` is complete, so its end is the end of the stream.
fn classify_dot(text: &str, i: usize, eof: bool) -> Option<Dot> {
    let rest = &text[i + 1..];
    if rest.starts_with(|c: char| c == '.' || c.is_alphanumeric()) {
        return Some(Dot { ends: false, start: i, spoken: None });
    }
    let before = &text[..i];
    if before.ends_with(['.', '…']) {
        return Some(Dot { ends: ellipsis_ends(rest, eof)?, start: i, spoken: None });
    }
    let after = rest.trim_start_matches(CLOSERS);
    let spaced = match after.chars().next() {
        None if !eof => return None,
        None => true,
        Some(c) => c.is_whitespace(),
    };
    let (start, raw_start) = token_before(text, i);
    let token = &text[start..i];
    let prev = prev_token(text, raw_start);
    let line_start = {
        let b = text[..raw_start].trim_end_matches([' ', '\t']);
        b.is_empty() || b.ends_with('\n')
    };
    let ahead = Ahead {
        rest: if spaced { after.trim_start().trim_start_matches(OPENERS) } else { after },
        eof,
    };
    match lookup(token, prev, line_start, ahead)? {
        Lookup::Plain => Some(Dot { ends: spaced, start, spoken: None }),
        Lookup::Abbr(spoken, end) => {
            let ends = if spaced && end == End::Starter { ahead.starts_sentence()? } else { false };
            Some(Dot { ends, start, spoken: Some(spoken) })
        }
    }
}

/// Start of the token ending at byte `i` without leading openers, and the start with them.
fn token_before(text: &str, i: usize) -> (usize, usize) {
    let raw = text[..i]
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(p, c)| p + c.len_utf8());
    let t = &text[raw..i];
    (raw + t.len() - t.trim_start_matches(OPENERS).len(), raw)
}

/// The token before byte `raw` (skipping whitespace), stripped of openers and closers.
fn prev_token(text: &str, raw: usize) -> Option<&str> {
    let before = text[..raw].trim_end();
    let s = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map_or(0, |(p, c)| p + c.len_utf8());
    let t = before[s..].trim_start_matches(OPENERS).trim_end_matches(CLOSERS);
    (!t.is_empty()).then_some(t)
}

/// A token read as a quantity, so that a following unit abbreviation belongs to it.
fn is_quantity(t: &str) -> bool {
    t.ends_with(|c: char| c.is_ascii_digit() || vulgar(c).is_some())
        || matches!(t, "sq" | "sq." | "cu" | "cu." | "fl" | "fl.")
}

/// A capitalized word naming a place before "St."/"Dr.", or an ordinal ("5th Ave.").
fn is_name(t: &str) -> bool {
    let first_upper = t.chars().next().is_some_and(char::is_uppercase);
    let wordlike = t.chars().all(|c| c.is_alphabetic() || matches!(c, '\'' | '’' | '-'));
    (first_upper && wordlike && t.chars().count() >= 2 && !is_starter(t) && !TITLES.iter().any(|(k, _)| *k == t))
        || ORDINAL_TOKEN.is_match(t)
}

static ORDINAL_TOKEN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+(st|nd|rd|th)$").unwrap());

/// Reads the token before a `.` and decides whether it is an abbreviation. `None` when the decision
/// needs text not yet received.
fn lookup(token: &str, prev: Option<&str>, line_start: bool, a: Ahead) -> Option<Lookup> {
    use Lookup::*;
    if token.is_empty() {
        return Some(Plain);
    }
    if token.bytes().all(|b| b.is_ascii_digit()) {
        // A list marker ("1. Buy bread") at a line start; `prepare` removes it.
        return Some(if line_start && token.len() <= 3 { Abbr(String::new(), End::Never) } else { Plain });
    }
    if token.contains('.') {
        return Some(dotted(token));
    }
    if !token.chars().all(char::is_alphanumeric) {
        return Some(Plain);
    }
    let alpha = token.trim_start_matches(|c: char| c.is_ascii_digit());
    if is_unit_word(alpha) && (alpha.len() < token.len() || prev.is_some_and(is_quantity)) {
        return Some(Abbr(token.to_string(), End::Starter));
    }
    if alpha.len() < token.len() {
        return Some(Plain);
    }
    let abbr = |s: &str, e| Some(Abbr(s.to_string(), e));
    match token {
        "Dr" | "St" => {
            let (title, place) = if token == "Dr" { ("Doctor", "Drive") } else { ("Saint", "Street") };
            if a.starts_name()? {
                return abbr(title, End::Never);
            }
            if prev.is_some_and(is_name) || token == "St" {
                return abbr(place, End::Starter);
            }
            return abbr(title, End::Never);
        }
        "No" | "no" | "Nos" | "nos" => {
            let spoken = if token.ends_with('s') { "numbers" } else { "number" };
            return if a.starts_with_digit()? { abbr(spoken, End::Never) } else { Some(Plain) };
        }
        "v" => return abbr("versus", End::Never),
        "al" if prev == Some("et") => return abbr("al", End::Starter),
        "est" | "Est" => {
            return if a.starts_with_digit()? {
                abbr(&match_case(token, "established"), End::Never)
            } else {
                abbr(&match_case(token, "estimated"), End::Starter)
            };
        }
        _ => {}
    }
    if let Some(s) = find(NUMBERED, token) {
        return if a.starts_with_digit()? { abbr(s, End::Never) } else { Some(Plain) };
    }
    if let Some(s) = find(REFERENCES, token) {
        let numbered = a.starts_with_digit()? || a.starts_roman()?;
        return abbr(s, if numbered { End::Never } else { End::Starter });
    }
    if let Some(s) = find(MONTH_ABBREVIATIONS, token) {
        return abbr(s, if a.starts_with_digit()? { End::Never } else { End::Starter });
    }
    if let Some(s) = find(WEEKDAY_ABBREVIATIONS, token) {
        let dated = match a.first()? {
            Some(c) if c.is_ascii_digit() || c == ',' => true,
            Some(c) if c.is_uppercase() => month_number(a.word()?.0).is_some(),
            _ => false,
        };
        return if dated { abbr(s, End::Never) } else { Some(Plain) };
    }
    if let Some(s) = find(TITLES, token) {
        return abbr(s, End::Never);
    }
    if let Some(s) = find(GENERAL, token) {
        return abbr(s, End::Starter);
    }
    let mut cs = token.chars();
    if let (Some(f), true) = (cs.next(), token.len() > 1) {
        if f.is_uppercase() && cs.all(char::is_lowercase) {
            let lower = token.to_lowercase();
            if let Some(s) = find(GENERAL, &lower) {
                return abbr(&match_case(token, s), End::Starter);
            }
            if let Some(s) = find(REFERENCES, &lower) {
                let numbered = a.starts_with_digit()? || a.starts_roman()?;
                return abbr(&match_case(token, s), if numbered { End::Never } else { End::Starter });
            }
        }
    }
    if token.len() == 1 && token.bytes().all(|b| b.is_ascii_uppercase()) {
        return abbr(token, End::Starter);
    }
    Some(Plain)
}

/// A token with inner dots: a known Latin abbreviation, a dotted acronym spelled as letters, or plain.
fn dotted(token: &str) -> Lookup {
    let lower = token.to_lowercase();
    if let Some(s) = find(DOTTED, &lower) {
        return Lookup::Abbr(match_case(token, s), End::Never);
    }
    let acronym = token
        .split('.')
        .all(|s| (1..=2).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphabetic()));
    if acronym {
        Lookup::Abbr(spell_upper(token), End::Starter)
    } else {
        Lookup::Plain
    }
}

/// Letters of `s` in uppercase, separated by spaces; non-letters dropped.
fn spell_upper(s: &str) -> String {
    let letters: Vec<String> = s.chars().filter(|c| c.is_alphabetic()).map(|c| c.to_uppercase().collect()).collect();
    letters.join(" ")
}

/// `s` capitalized when `like` starts uppercase.
fn match_case(like: &str, s: &str) -> String {
    if like.starts_with(char::is_uppercase) {
        let mut cs = s.chars();
        cs.next().map_or(String::new(), |f| f.to_uppercase().chain(cs).collect())
    } else {
        s.to_string()
    }
}

fn find(table: &[(&str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

// ---------------------------------------------------------------------------------------------
// Abbreviation tables (token without its final `.`, spoken form)
// ---------------------------------------------------------------------------------------------

/// Titles and name prefixes: their `.` never ends a sentence.
const TITLES: &[(&str, &str)] = &[
    ("Mr", "Mister"), ("Mrs", "Missus"), ("Ms", "Miz"), ("Mx", "Mix"), ("Messrs", "Messieurs"),
    ("Mmes", "Mesdames"), ("Mme", "Madame"), ("Mlle", "Mademoiselle"), ("Prof", "Professor"),
    ("Rev", "Reverend"), ("Revd", "Reverend"), ("Hon", "Honorable"), ("Gen", "General"),
    ("Col", "Colonel"), ("Capt", "Captain"), ("Cpt", "Captain"), ("Lt", "Lieutenant"),
    ("Lieut", "Lieutenant"), ("Sgt", "Sergeant"), ("Maj", "Major"), ("Cpl", "Corporal"),
    ("Pvt", "Private"), ("Pte", "Private"), ("Adm", "Admiral"), ("Cmdr", "Commander"),
    ("Cdr", "Commander"), ("Brig", "Brigadier"), ("Gov", "Governor"), ("Sen", "Senator"),
    ("Rep", "Representative"), ("Pres", "President"), ("Supt", "Superintendent"),
    ("Insp", "Inspector"), ("Det", "Detective"), ("Ofc", "Officer"), ("Fr", "Father"),
    ("Br", "Brother"), ("Msgr", "Monsignor"), ("Mt", "Mount"), ("Ft", "Fort"),
    ("Sts", "Saints"), ("Ald", "Alderman"), ("Atty", "Attorney"), ("vs", "versus"), ("Vs", "Versus"),
    ("viz", "namely"), ("cf", "compare"), ("Cf", "Compare"),
];

/// Abbreviations that may close a sentence.
const GENERAL: &[(&str, &str)] = &[
    ("etc", "et cetera"), ("Inc", "Incorporated"), ("Ltd", "Limited"), ("Co", "Company"),
    ("Corp", "Corporation"), ("Bros", "Brothers"), ("Jr", "Junior"), ("Sr", "Senior"),
    ("Esq", "Esquire"), ("approx", "approximately"), ("dept", "department"), ("Dept", "Department"),
    ("govt", "government"), ("Govt", "Government"), ("avg", "average"), ("min", "minimum"),
    ("max", "maximum"), ("misc", "miscellaneous"), ("incl", "including"), ("esp", "especially"),
    ("ext", "extension"), ("tel", "telephone"), ("Univ", "University"), ("Assn", "Association"),
    ("Assoc", "Associates"), ("Intl", "International"), ("Natl", "National"),
    ("Mfg", "Manufacturing"), ("Ave", "Avenue"), ("Rd", "Road"), ("Blvd", "Boulevard"), ("Ln", "Lane"),
    ("Hwy", "Highway"), ("Pkwy", "Parkway"), ("Sq", "Square"), ("Ct", "Court"), ("Pl", "Place"),
    ("Cres", "Crescent"), ("Terr", "Terrace"), ("Apt", "Apartment"), ("Ste", "Suite"),
    ("Bldg", "Building"), ("Rm", "Room"), ("Mgr", "Manager"), ("Dist", "District"),
    ("Twp", "Township"), ("Mtn", "Mountain"), ("Mts", "Mountains"), ("Sta", "Station"),
    ("Jct", "Junction"), ("Hosp", "Hospital"), ("Acad", "Academy"), ("Inst", "Institute"),
    ("Soc", "Society"), ("orig", "original"), ("abbr", "abbreviation"), ("cont", "continued"),
    ("contd", "continued"),
];

/// Read as their spoken form only before a number; otherwise ordinary words.
const NUMBERED: &[(&str, &str)] = &[
    ("p", "page"), ("pp", "pages"), ("pg", "page"), ("pgs", "pages"), ("art", "article"),
    ("Art", "Article"), ("op", "opus"), ("Op", "Opus"), ("ver", "version"), ("sec", "section"),
    ("Sec", "Section"), ("ca", "circa"), ("c", "circa"), ("ex", "example"),
];

/// Reference words: never a sentence end before a number or roman numeral.
const REFERENCES: &[(&str, &str)] = &[
    ("fig", "figure"), ("Fig", "Figure"), ("figs", "figures"), ("Figs", "Figures"), ("ch", "chapter"),
    ("Ch", "Chapter"), ("chap", "chapter"), ("Chap", "Chapter"), ("vol", "volume"), ("Vol", "Volume"),
    ("vols", "volumes"), ("Vols", "Volumes"), ("para", "paragraph"), ("Para", "Paragraph"),
    ("eq", "equation"), ("Eq", "Equation"), ("eqs", "equations"), ("ed", "edition"), ("Ed", "Edition"),
    ("eds", "editions"), ("no", "number"), ("Sect", "Section"), ("sect", "section"), ("Pt", "Part"),
    ("Bk", "Book"), ("bk", "book"), ("Ex", "Exhibit"), ("App", "Appendix"),
];

const MONTH_ABBREVIATIONS: &[(&str, &str)] = &[
    ("Jan", "January"), ("Feb", "February"), ("Mar", "March"), ("Apr", "April"), ("Jun", "June"),
    ("Jul", "July"), ("Aug", "August"), ("Sep", "September"), ("Sept", "September"),
    ("Oct", "October"), ("Nov", "November"), ("Dec", "December"),
];

/// Expanded only before a date ("Mon., Jan. 5", "Sat. 12 March"): "the Sun." stays a word.
const WEEKDAY_ABBREVIATIONS: &[(&str, &str)] = &[
    ("Mon", "Monday"), ("Tue", "Tuesday"), ("Tues", "Tuesday"), ("Wed", "Wednesday"),
    ("Thu", "Thursday"), ("Thur", "Thursday"), ("Thurs", "Thursday"), ("Fri", "Friday"),
    ("Sat", "Saturday"), ("Sun", "Sunday"),
];

/// Dotted abbreviations (lowercase, without the final `.`) read as words.
const DOTTED: &[(&str, &str)] = &[
    ("e.g", "for example"), ("i.e", "that is"), ("a.k.a", "also known as"), ("n.b", "note"),
];

const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October",
    "November", "December",
];

/// Month number (1-12) of a full or abbreviated capitalized month name.
fn month_number(w: &str) -> Option<usize> {
    if let Some(i) = MONTHS.iter().position(|m| *m == w) {
        return Some(i + 1);
    }
    let full = find(MONTH_ABBREVIATIONS, w)?;
    MONTHS.iter().position(|m| *m == full).map(|i| i + 1)
}

/// Unit abbreviations that may carry a `.` after a number ("2 tsp.", "5 in.").
fn is_unit_word(w: &str) -> bool {
    !w.is_empty()
        && (matches!(w, "sq" | "cu" | "fl" | "deg" | "doz")
            || UNITS.iter().any(|u| u.key == w && u.key.chars().all(|c| c.is_ascii_alphabetic())))
}

/// Value of a unicode vulgar fraction character.
fn vulgar(c: char) -> Option<(u64, u64)> {
    Some(match c {
        '½' => (1, 2), '⅓' => (1, 3), '⅔' => (2, 3), '¼' => (1, 4), '¾' => (3, 4), '⅕' => (1, 5),
        '⅖' => (2, 5), '⅗' => (3, 5), '⅘' => (4, 5), '⅙' => (1, 6), '⅚' => (5, 6), '⅐' => (1, 7),
        '⅛' => (1, 8), '⅜' => (3, 8), '⅝' => (5, 8), '⅞' => (7, 8), '⅑' => (1, 9), '⅒' => (1, 10),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Units and currencies
// ---------------------------------------------------------------------------------------------

struct Unit {
    key: &'static str,
    one: &'static str,
    many: &'static str,
    /// Only directly attached to the number ("60W", not "60 W", which may be "West").
    tight: bool,
}

const fn u(key: &'static str, one: &'static str, many: &'static str) -> Unit {
    Unit { key, one, many, tight: false }
}

const fn t(key: &'static str, one: &'static str, many: &'static str) -> Unit {
    Unit { key, one, many, tight: true }
}

/// Unit symbols after a number. A space in a key matches an optional `.` and optional whitespace.
static UNITS: &[Unit] = &[
    // length
    u("mm", "millimeter", "millimeters"), u("cm", "centimeter", "centimeters"), u("m", "meter", "meters"),
    u("km", "kilometer", "kilometers"), u("µm", "micrometer", "micrometers"),
    u("μm", "micrometer", "micrometers"), u("nm", "nanometer", "nanometers"), u("in", "inch", "inches"),
    u("ft", "foot", "feet"), u("yd", "yard", "yards"), u("yds", "yards", "yards"), u("mi", "mile", "miles"),
    // mass
    u("mg", "milligram", "milligrams"), u("g", "gram", "grams"), u("kg", "kilogram", "kilograms"),
    u("µg", "microgram", "micrograms"), u("mcg", "microgram", "micrograms"), u("lb", "pound", "pounds"),
    u("lbs", "pounds", "pounds"), u("oz", "ounce", "ounces"),
    // volume
    u("ml", "milliliter", "milliliters"), u("mL", "milliliter", "milliliters"),
    u("cl", "centiliter", "centiliters"), u("dl", "deciliter", "deciliters"), u("l", "liter", "liters"),
    u("L", "liter", "liters"), u("gal", "gallon", "gallons"), u("qt", "quart", "quarts"),
    u("fl oz", "fluid ounce", "fluid ounces"), u("tsp", "teaspoon", "teaspoons"),
    u("tbsp", "tablespoon", "tablespoons"), u("Tbsp", "tablespoon", "tablespoons"),
    u("tbs", "tablespoon", "tablespoons"), u("cc", "cubic centimeter", "cubic centimeters"),
    // time
    u("ms", "millisecond", "milliseconds"), u("µs", "microsecond", "microseconds"),
    u("ns", "nanosecond", "nanoseconds"), u("s", "second", "seconds"), u("sec", "second", "seconds"),
    u("secs", "seconds", "seconds"), u("min", "minute", "minutes"), u("mins", "minutes", "minutes"),
    u("h", "hour", "hours"), u("hr", "hour", "hours"), u("hrs", "hours", "hours"), u("wk", "week", "weeks"),
    u("wks", "weeks", "weeks"), u("mo", "month", "months"), u("mos", "months", "months"),
    u("yr", "year", "years"), u("yrs", "years", "years"),
    // speed and rates
    u("mph", "mile per hour", "miles per hour"), u("kph", "kilometer per hour", "kilometers per hour"),
    u("kmh", "kilometer per hour", "kilometers per hour"), u("fps", "frame per second", "frames per second"),
    u("rpm", "revolution per minute", "revolutions per minute"), u("bpm", "beat per minute", "beats per minute"),
    u("mpg", "mile per gallon", "miles per gallon"), u("kts", "knots", "knots"),
    u("ppm", "part per million", "parts per million"), u("ppb", "part per billion", "parts per billion"),
    u("psi", "pound per square inch", "pounds per square inch"),
    // temperature and angle
    u("°C", "degree Celsius", "degrees Celsius"), u("° C", "degree Celsius", "degrees Celsius"),
    u("℃", "degree Celsius", "degrees Celsius"), u("°F", "degree Fahrenheit", "degrees Fahrenheit"),
    u("° F", "degree Fahrenheit", "degrees Fahrenheit"), u("℉", "degree Fahrenheit", "degrees Fahrenheit"),
    u("°K", "kelvin", "kelvins"), u("°", "degree", "degrees"), u("deg", "degree", "degrees"),
    // area and volume
    u("sq ft", "square foot", "square feet"), u("sq m", "square meter", "square meters"),
    u("sq km", "square kilometer", "square kilometers"), u("sq mi", "square mile", "square miles"),
    u("sq in", "square inch", "square inches"), u("sq yd", "square yard", "square yards"),
    u("cu ft", "cubic foot", "cubic feet"), u("cu in", "cubic inch", "cubic inches"),
    u("ha", "hectare", "hectares"),
    // data
    u("KB", "kilobyte", "kilobytes"), u("kB", "kilobyte", "kilobytes"), u("MB", "megabyte", "megabytes"),
    u("GB", "gigabyte", "gigabytes"), u("TB", "terabyte", "terabytes"), u("PB", "petabyte", "petabytes"),
    u("KiB", "kibibyte", "kibibytes"), u("MiB", "mebibyte", "mebibytes"), u("GiB", "gibibyte", "gibibytes"),
    u("TiB", "tebibyte", "tebibytes"), u("Kb", "kilobit", "kilobits"), u("Mb", "megabit", "megabits"),
    u("Gb", "gigabit", "gigabits"), u("kbps", "kilobit per second", "kilobits per second"),
    u("Mbps", "megabit per second", "megabits per second"), u("Gbps", "gigabit per second", "gigabits per second"),
    // frequency, electricity, energy, pressure, sound
    u("Hz", "hertz", "hertz"), u("kHz", "kilohertz", "kilohertz"), u("MHz", "megahertz", "megahertz"),
    u("GHz", "gigahertz", "gigahertz"), u("THz", "terahertz", "terahertz"), t("W", "watt", "watts"),
    u("kW", "kilowatt", "kilowatts"), u("MW", "megawatt", "megawatts"), u("GW", "gigawatt", "gigawatts"),
    u("kWh", "kilowatt hour", "kilowatt hours"), u("Wh", "watt hour", "watt hours"), u("V", "volt", "volts"),
    u("mV", "millivolt", "millivolts"), u("kV", "kilovolt", "kilovolts"),
    u("mA", "milliamp", "milliamps"), u("mAh", "milliamp hour", "milliamp hours"), u("Ω", "ohm", "ohms"),
    u("kΩ", "kilohm", "kilohms"), u("Pa", "pascal", "pascals"), u("kPa", "kilopascal", "kilopascals"),
    u("hPa", "hectopascal", "hectopascals"), u("atm", "atmosphere", "atmospheres"),
    u("mmHg", "millimeter of mercury", "millimeters of mercury"),
    u("kJ", "kilojoule", "kilojoules"), u("cal", "calorie", "calories"), u("kcal", "kilocalorie", "kilocalories"),
    u("dB", "decibel", "decibels"), u("kN", "kilonewton", "kilonewtons"),
    u("hp", "horsepower", "horsepower"), u("px", "pixel", "pixels"), u("pcs", "pieces", "pieces"),
    u("doz", "dozen", "dozen"),
];

/// Unit-like nouns that take "half a" after a fraction ("1/2 cup" -> "half a cup").
const MEASURE_NOUNS: &[(&str, &str)] = &[
    ("cup", "cups"), ("teaspoon", "teaspoons"), ("tablespoon", "tablespoons"), ("mile", "miles"),
    ("hour", "hours"), ("minute", "minutes"), ("second", "seconds"), ("inch", "inches"),
    ("foot", "feet"), ("pound", "pounds"), ("ounce", "ounces"), ("gallon", "gallons"), ("liter", "liters"),
    ("litre", "litres"), ("meter", "meters"), ("metre", "metres"), ("kilometer", "kilometers"),
    ("kilogram", "kilograms"), ("gram", "grams"), ("day", "days"), ("week", "weeks"), ("month", "months"),
    ("year", "years"), ("dozen", "dozen"), ("pint", "pints"), ("quart", "quarts"), ("acre", "acres"),
    ("ton", "tons"), ("tonne", "tonnes"), ("glass", "glasses"), ("stick", "sticks"), ("can", "cans"),
    ("bottle", "bottles"), ("loaf", "loaves"), ("slice", "slices"), ("piece", "pieces"), ("mug", "mugs"),
    ("bowl", "bowls"), ("league", "leagues"), ("yard", "yards"), ("pinch", "pinches"),
];

struct Currency {
    one: &'static str,
    many: &'static str,
    /// Subunit names, or `None` when amounts read with "point".
    sub: Option<(&'static str, &'static str)>,
}

const fn cur(one: &'static str, many: &'static str, sub: Option<(&'static str, &'static str)>) -> Currency {
    Currency { one, many, sub }
}

const CENTS: Option<(&str, &str)> = Some(("cent", "cents"));

/// Currency signs, longest first where one is a prefix of another.
static CURRENCY_SIGNS: &[(&str, Currency)] = &[
    ("US$", cur("US dollar", "US dollars", CENTS)), ("AU$", cur("Australian dollar", "Australian dollars", CENTS)),
    ("A$", cur("Australian dollar", "Australian dollars", CENTS)),
    ("CA$", cur("Canadian dollar", "Canadian dollars", CENTS)),
    ("C$", cur("Canadian dollar", "Canadian dollars", CENTS)),
    ("NZ$", cur("New Zealand dollar", "New Zealand dollars", CENTS)),
    ("HK$", cur("Hong Kong dollar", "Hong Kong dollars", CENTS)),
    ("S$", cur("Singapore dollar", "Singapore dollars", CENTS)),
    ("R$", cur("real", "reais", Some(("centavo", "centavos")))), ("$", cur("dollar", "dollars", CENTS)),
    ("€", cur("euro", "euros", CENTS)), ("£", cur("pound", "pounds", Some(("penny", "pence")))),
    ("¥", cur("yen", "yen", None)), ("₹", cur("rupee", "rupees", Some(("paisa", "paise")))),
    ("₩", cur("won", "won", None)), ("₽", cur("ruble", "rubles", Some(("kopek", "kopeks")))),
    ("₺", cur("lira", "lira", Some(("kurus", "kurus")))), ("₪", cur("shekel", "shekels", Some(("agora", "agorot")))),
    ("₦", cur("naira", "naira", Some(("kobo", "kobo")))), ("₱", cur("peso", "pesos", Some(("centavo", "centavos")))),
    ("฿", cur("baht", "baht", Some(("satang", "satang")))), ("₫", cur("dong", "dong", None)),
    ("₴", cur("hryvnia", "hryvnias", Some(("kopiyka", "kopiyky")))), ("₿", cur("bitcoin", "bitcoin", None)),
];

/// ISO currency codes, read before or after an amount.
static CURRENCY_CODES: &[(&str, Currency)] = &[
    ("USD", cur("US dollar", "US dollars", CENTS)), ("EUR", cur("euro", "euros", CENTS)),
    ("GBP", cur("pound", "pounds", Some(("penny", "pence")))), ("JPY", cur("yen", "yen", None)),
    ("CNY", cur("yuan", "yuan", None)), ("RMB", cur("yuan", "yuan", None)),
    ("INR", cur("rupee", "rupees", Some(("paisa", "paise")))),
    ("CAD", cur("Canadian dollar", "Canadian dollars", CENTS)),
    ("AUD", cur("Australian dollar", "Australian dollars", CENTS)),
    ("NZD", cur("New Zealand dollar", "New Zealand dollars", CENTS)),
    ("HKD", cur("Hong Kong dollar", "Hong Kong dollars", CENTS)),
    ("SGD", cur("Singapore dollar", "Singapore dollars", CENTS)),
    ("CHF", cur("Swiss franc", "Swiss francs", Some(("centime", "centimes")))),
    ("SEK", cur("Swedish krona", "Swedish kronor", Some(("ore", "ore")))),
    ("NOK", cur("Norwegian krone", "Norwegian kroner", Some(("ore", "ore")))),
    ("DKK", cur("Danish krone", "Danish kroner", Some(("ore", "ore")))),
    ("RUB", cur("ruble", "rubles", Some(("kopek", "kopeks")))),
    ("BRL", cur("real", "reais", Some(("centavo", "centavos")))),
    ("MXN", cur("Mexican peso", "Mexican pesos", Some(("centavo", "centavos")))),
    ("KRW", cur("won", "won", None)), ("ZAR", cur("rand", "rand", CENTS)),
    ("TRY", cur("lira", "lira", Some(("kurus", "kurus")))), ("BTC", cur("bitcoin", "bitcoin", None)),
    ("ETH", cur("ether", "ether", None)),
];

// ---------------------------------------------------------------------------------------------
// Number words
// ---------------------------------------------------------------------------------------------

const ONES: [&str; 20] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven",
    "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
];
const TENS: [&str; 10] = ["", "", "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety"];
const SCALES: [&str; 12] = [
    "", "thousand", "million", "billion", "trillion", "quadrillion", "quintillion", "sextillion",
    "septillion", "octillion", "nonillion", "decillion",
];

/// Words for 0-99.
fn below_hundred(n: u64) -> String {
    match n {
        0..=19 => ONES[n as usize].to_string(),
        _ if n % 10 == 0 => TENS[(n / 10) as usize].to_string(),
        _ => format!("{}-{}", TENS[(n / 10) as usize], ONES[(n % 10) as usize]),
    }
}

/// Words for 1-999 ("one hundred twelve").
fn below_thousand(n: u64) -> String {
    match (n / 100, n % 100) {
        (0, r) => below_hundred(r),
        (h, 0) => format!("{} hundred", ONES[h as usize]),
        (h, r) => format!("{} hundred {}", ONES[h as usize], below_hundred(r)),
    }
}

fn cardinal(n: u64) -> String {
    cardinal_digits(&n.to_string()).unwrap_or_default()
}

/// Cardinal words for a run of ASCII digits without leading zeros; `None` beyond 36 digits.
fn cardinal_digits(digits: &str) -> Option<String> {
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some("zero".into());
    }
    if digits.len() > 3 * SCALES.len() {
        return None;
    }
    let mut groups = Vec::new();
    let mut end = digits.len();
    while end > 0 {
        let start = end.saturating_sub(3);
        groups.push(digits[start..end].parse::<u64>().ok()?);
        end = start;
    }
    let mut parts = Vec::new();
    for (scale, &g) in groups.iter().enumerate().rev() {
        if g > 0 {
            parts.push(below_thousand(g));
            if scale > 0 {
                parts.push(SCALES[scale].to_string());
            }
        }
    }
    Some(parts.join(" "))
}

/// Each digit as a word ("007" -> "zero zero seven").
fn digit_words(digits: &str) -> String {
    let words: Vec<&str> = digits.chars().filter_map(|c| c.to_digit(10)).map(|d| ONES[d as usize]).collect();
    words.join(" ")
}

/// An integer as written: digit by digit when it has a leading zero or is too long, else cardinal.
fn int_words(digits: &str) -> String {
    if digits.len() > 1 && digits.starts_with('0') || digits.len() > 15 {
        return digit_words(digits);
    }
    cardinal_digits(digits).unwrap_or_else(|| digit_words(digits))
}

/// Ordinal form of cardinal words ("twenty-one" -> "twenty-first").
fn ordinal_words(cardinal: &str) -> String {
    let split = cardinal.rfind([' ', '-']).map_or(0, |p| p + 1);
    let (head, last) = cardinal.split_at(split);
    let last = match last {
        "one" => "first".to_string(),
        "two" => "second".to_string(),
        "three" => "third".to_string(),
        "five" => "fifth".to_string(),
        "eight" => "eighth".to_string(),
        "nine" => "ninth".to_string(),
        "twelve" => "twelfth".to_string(),
        w if w.ends_with('y') => format!("{}ieth", &w[..w.len() - 1]),
        w => format!("{w}th"),
    };
    format!("{head}{last}")
}

fn ordinal(n: u64) -> String {
    ordinal_words(&cardinal(n))
}

/// A year as spoken: "ten sixty-six", "nineteen hundred", "two thousand five", "twenty twenty-six".
fn year_words(n: u64) -> String {
    let (hi, lo) = (n / 100, n % 100);
    match n {
        0..=999 => cardinal(n),
        2000..=2009 => cardinal(n),
        _ if n >= 10000 || n % 1000 == 0 => cardinal(n),
        _ if lo == 0 => format!("{} hundred", below_hundred(hi)),
        _ if lo < 10 => format!("{} oh {}", below_hundred(hi), ONES[lo as usize]),
        _ => format!("{} {}", below_hundred(hi), below_hundred(lo)),
    }
}

/// Plural of the last word of number words ("nineteen ninety" -> "nineteen nineties").
fn plural_number(words: &str) -> String {
    match words.strip_suffix('y') {
        Some(stem) => format!("{stem}ies"),
        None if words.ends_with('x') => format!("{words}es"),
        None => format!("{words}s"),
    }
}

/// A decade: "1990" -> "nineteen nineties", "90" -> "nineties", "2000" -> "two thousands".
fn decade_words(n: u64) -> String {
    plural_number(&if n < 100 { below_hundred(n) } else { year_words(n) })
}

/// Number words for an optional integer part and an optional fraction part ("2.8", ".5").
fn decimal_words(int: &str, frac: Option<&str>) -> String {
    let mut s = if int.is_empty() { String::new() } else { int_words(int) };
    if let Some(f) = frac {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str("point ");
        s.push_str(&digit_words(f));
    }
    s
}

/// Denominator word: "half", "quarter", "third", ... with plural for numerators other than one.
fn denominator(d: u64, plural: bool) -> String {
    let w = match d {
        2 => "half".to_string(),
        4 => "quarter".to_string(),
        _ => ordinal(d),
    };
    match (plural, d) {
        (false, _) => w,
        (true, 2) => "halves".into(),
        (true, _) => format!("{w}s"),
    }
}

/// "one half", "three quarters", "two thirds".
fn fraction_words(n: u64, d: u64) -> String {
    format!("{} {}", cardinal(n), denominator(d, n != 1))
}

/// Fraction after "and" in a mixed number: "a half", "an eighth", "three quarters".
fn fraction_after_and(n: u64, d: u64) -> String {
    if n == 1 {
        let den = denominator(d, false);
        format!("{} {den}", article(&den))
    } else {
        fraction_words(n, d)
    }
}

fn article(word: &str) -> &'static str {
    let w = word.to_lowercase();
    let vowel_sound = (w.starts_with(['a', 'e', 'i', 'o']) && !w.starts_with("one"))
        || (w.starts_with('u') && !w.starts_with("uni") && !w.starts_with("us"))
        || w.starts_with("hour")
        || w.starts_with("honor");
    if vowel_sound { "an" } else { "a" }
}

/// Clock time words; `None` for an invalid time.
fn time_words(h: u64, m: u64, s: Option<u64>, meridiem: Option<&str>) -> Option<String> {
    if h > 24 || m > 59 || s.is_some_and(|s| s > 59) || (meridiem.is_some() && !(1..=12).contains(&h)) {
        return None;
    }
    let hour = if h == 0 { "zero".to_string() } else { cardinal(h) };
    let mut out = match (m, meridiem) {
        (0, Some(_)) => hour,
        (0, None) if (1..=12).contains(&h) => format!("{hour} o'clock"),
        (0, None) => format!("{hour} hundred"),
        (1..=9, _) => format!("{hour} oh {}", ONES[m as usize]),
        _ => format!("{hour} {}", below_hundred(m)),
    };
    if let Some(s) = s.filter(|&s| s > 0) {
        out.push_str(&format!(" and {} {}", cardinal(s), if s == 1 { "second" } else { "seconds" }));
    }
    if let Some(mer) = meridiem {
        out.push(' ');
        out.push_str(mer);
    }
    Some(out)
}

/// Roman numeral value; `None` unless `s` is a canonical numeral.
fn roman_value(s: &str) -> Option<u64> {
    if s.is_empty() || s.len() > 15 {
        return None;
    }
    let val = |c| match c {
        'I' => Some(1), 'V' => Some(5), 'X' => Some(10), 'L' => Some(50), 'C' => Some(100),
        'D' => Some(500), 'M' => Some(1000), _ => None,
    };
    let vals: Vec<u64> = s.chars().map(val).collect::<Option<_>>()?;
    let mut total = 0;
    for (i, &v) in vals.iter().enumerate() {
        if vals.get(i + 1).is_some_and(|&n| n > v) { total -= v as i64 } else { total += v as i64 }
    }
    let n = u64::try_from(total).ok().filter(|&n| n > 0 && n < 4000)?;
    (to_roman(n) == s).then_some(n)
}

fn to_roman(mut n: u64) -> String {
    const TABLE: [(u64, &str); 13] = [
        (1000, "M"), (900, "CM"), (500, "D"), (400, "CD"), (100, "C"), (90, "XC"), (50, "L"), (40, "XL"),
        (10, "X"), (9, "IX"), (5, "V"), (4, "IV"), (1, "I"),
    ];
    let mut s = String::new();
    for (v, r) in TABLE {
        while n >= v {
            s.push_str(r);
            n -= v;
        }
    }
    s
}

// ---------------------------------------------------------------------------------------------
// Driver: preparation, rule dispatch, output assembly
// ---------------------------------------------------------------------------------------------

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("normalizer pattern")
}

static MD_IMAGE: LazyLock<Regex> = LazyLock::new(|| re(r"!\[([^\]\n]*)\]\([^)\s]*\)"));
static MD_LINK: LazyLock<Regex> = LazyLock::new(|| re(r"\[([^\]\n]+)\]\([^)\s]*\)"));
static MD_HEADING: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^[ \t]{0,3}#{1,6}[ \t]+"));
static MD_RULE: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^[ \t]*(?:[-*_][ \t]*){3,}$"));
static MD_BULLET: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^[ \t]*[-*+•][ \t]+"));
static LIST_NUMBER: LazyLock<Regex> = LazyLock::new(|| re(r"(?m)^[ \t]*\d{1,3}\.(?:[ \t]+|$)"));
static MD_STAR: LazyLock<Regex> = LazyLock::new(|| re(r"(^|[^\w*])\*(\S(?:[^*\n]*\S)?)\*($|[^\w*])"));
static MD_UNDERSCORE: LazyLock<Regex> = LazyLock::new(|| re(r"(^|[^\w])_(\S(?:[^_\n]*\S)?)_($|[^\w])"));
static ELLIPSIS: LazyLock<Regex> = LazyLock::new(|| re(r"\.{2,}"));

/// Text-level cleanup before the rule scan: markdown markers, list markers, ellipses, odd spaces.
fn prepare(text: &str) -> String {
    let mut s = text.replace(['\u{a0}', '\u{202f}', '\u{2009}', '\u{2007}'], " ");
    s = MD_IMAGE.replace_all(&s, "$1").into_owned();
    s = MD_LINK.replace_all(&s, "$1").into_owned();
    s = MD_RULE.replace_all(&s, "").into_owned();
    s = MD_HEADING.replace_all(&s, "").into_owned();
    s = MD_BULLET.replace_all(&s, "").into_owned();
    s = LIST_NUMBER.replace_all(&s, "").into_owned();
    s = s.replace("**", "").replace("__", "").replace("~~", "").replace('`', "");
    // Adjacent matches share a boundary character, so a second pass catches the ones the first skipped.
    for _ in 0..2 {
        s = MD_STAR.replace_all(&s, "$1$2$3").into_owned();
        s = MD_UNDERSCORE.replace_all(&s, "$1$2$3").into_owned();
    }
    ELLIPSIS.replace_all(&s, "…").into_owned()
}

/// Appends `spoken`, separating it by a space from letters or digits on either side.
fn emit(out: &mut String, spoken: &str, next: Option<char>) {
    if spoken.is_empty() {
        return;
    }
    let alnum = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
    if alnum(out.chars().next_back()) && alnum(spoken.chars().next()) {
        out.push(' ');
    }
    out.push_str(spoken);
    if alnum(spoken.chars().next_back()) && alnum(next) {
        out.push(' ');
    }
}

fn collapse_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == ' ' && out.ends_with(' ') {
            continue;
        }
        out.push(c);
    }
    out
}

/// Removes every `.` that does not end a sentence by `classify_dot` on the complete text.
fn enforce_dots(s: &str) -> String {
    let mut s = s.to_string();
    loop {
        let bad: Vec<usize> = s
            .char_indices()
            .filter(|&(i, c)| c == '.' && !classify_dot(&s, i, true).is_some_and(|d| d.ends))
            .map(|(i, _)| i)
            .collect();
        if bad.is_empty() {
            return s;
        }
        let mut out = String::with_capacity(s.len());
        let mut last = 0;
        for i in bad {
            out.push_str(&s[last..i]);
            let alnum = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
            if alnum(s[..i].chars().next_back()) && alnum(s[i + 1..].chars().next()) {
                out.push(' ');
            }
            last = i + 1;
        }
        out.push_str(&s[last..]);
        s = out;
    }
}

/// The rewrite starting at byte `pos`: bytes consumed and their spoken form.
fn rewrite_at(s: &str, pos: usize) -> Option<(usize, String)> {
    let c = s[pos..].chars().next()?;
    if c.is_ascii_digit() || matches!(c, '.' | '-' | '−') {
        return numeric_rule(s, pos);
    }
    if c.is_alphabetic() {
        return if at_word_start(s, pos) { word_rule(s, pos) } else { None };
    }
    symbol_rule(s, pos, c)
}

/// Whether a word starting at `pos` is preceded by a boundary rather than part of a longer token.
fn at_word_start(s: &str, pos: usize) -> bool {
    let mut back = s[..pos].chars().rev();
    match back.next() {
        None => true,
        Some(c) if c.is_whitespace() || matches!(c, '—' | '–') => true,
        Some('\'' | '’') => !back.next().is_some_and(char::is_alphanumeric),
        Some(c) => OPENERS.contains(&c),
    }
}

/// The char at byte `i`, if any.
fn char_at(s: &str, i: usize) -> Option<char> {
    s.get(i..).and_then(|r| r.chars().next())
}

/// Whether byte `i` starts no letter or digit (a right word boundary).
fn boundary_at(s: &str, i: usize) -> bool {
    !char_at(s, i).is_some_and(char::is_alphanumeric)
}

/// Length to consume for a `.` at byte `i` that belongs to the preceding token: 1 when it does not
/// end a sentence (so it is dropped with the token), 0 when it does or is not a `.`.
fn trailing_dot(s: &str, i: usize) -> usize {
    let mid = char_at(s, i) == Some('.') && !char_at(s, i + 1).is_some_and(|c| c.is_alphanumeric() || c == '.');
    usize::from(mid && classify_dot(s, i, true).is_some_and(|d| !d.ends))
}

// ---------------------------------------------------------------------------------------------
// Words: URLs, emails, abbreviations, dotted names, dates with month names, roman numerals
// ---------------------------------------------------------------------------------------------

static URL: LazyLock<Regex> =
    LazyLock::new(|| re(r#"^(?:[A-Za-z][A-Za-z0-9+.-]*://|www\.)[^\s<>"]*[^\s<>".,;:!?)'\]”’]"#));
static EMAIL: LazyLock<Regex> =
    LazyLock::new(|| re(r"^[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}"));
static ABBREVIATION: LazyLock<Regex> = LazyLock::new(|| re(r"^\p{L}+(?:\.\p{L}+)*\."));
static CHAIN: LazyLock<Regex> = LazyLock::new(|| re(r"^[A-Za-z][A-Za-z0-9_-]*(?:\.[A-Za-z][A-Za-z0-9_-]*)+"));
static URL_PATH: LazyLock<Regex> = LazyLock::new(|| re(r#"^/[^\s<>"]*[^\s<>".,;:!?)'\]”’]"#));
static MONTH_DATE: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^(January|February|March|April|May|June|July|August|September|October|November|December|Sept|Jan|Feb|Mar|Apr|Jun|Jul|Aug|Sep|Oct|Nov|Dec)(\.?)\s+(\d{1,4})(st|nd|rd|th)?")
});
static DATE_YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"^(,?)\s+(\d{4})"));
static TITLE_NO_DOT: LazyLock<Regex> = LazyLock::new(|| re(r"^(Mr|Mrs|Ms|Mx|Prof|Dr|St|Mt)[ \t]+\p{Lu}"));
static ERA_BEFORE: LazyLock<Regex> = LazyLock::new(|| re(r"^(AD|A\.D\.) \d"));
static ROMAN: LazyLock<Regex> = LazyLock::new(|| re(r"^[IVXLCDM]+"));

/// Extensions spelled letter by letter after a file name's last dot.
const FILE_EXTENSIONS: &[&str] = &[
    "txt", "pdf", "jpg", "jpeg", "png", "gif", "svg", "csv", "tsv", "xml", "html", "htm", "css", "js",
    "ts", "rs", "py", "rb", "md", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "exe", "dll", "zip", "tar",
    "gz", "mp3", "mp4", "wav", "ogg", "json", "yaml", "yml", "toml", "ini", "cfg", "log", "sh", "bat",
    "iso", "bin", "dat", "sql", "db", "c", "h", "cpp", "hpp", "go", "ie", "kt", "lua", "php", "tsx", "jsx",
];

/// Top-level domains read as words; a dotted name ending in one may continue with a URL path.
const WORD_TLDS: &[&str] = &["com", "org", "net", "edu", "gov", "info", "biz", "app", "dev", "me", "mil", "int"];

fn word_rule(s: &str, pos: usize) -> Option<(usize, String)> {
    let rest = &s[pos..];
    if let Some(m) = URL.find(rest) {
        return Some((m.end(), speak_url(m.as_str())));
    }
    if let Some(m) = EMAIL.find(rest) {
        let (local, domain) = m.as_str().split_once('@')?;
        return Some((m.end(), format!("{} at {}", speak_url(local), speak_url(domain))));
    }
    if let Some(r) = month_date(s, pos) {
        return Some(r);
    }
    if let Some(r) = roman_rule(s, pos) {
        return Some(r);
    }
    if let Some(m) = ABBREVIATION.find(rest) {
        let dot = pos + m.end() - 1;
        if let Some(Dot { ends, start, spoken: Some(spoken) }) = classify_dot(s, dot, true) {
            if start == pos {
                let tail = if ends { "." } else { "" };
                return Some((m.end(), format!("{spoken}{tail}")));
            }
        }
    }
    if let Some(m) = CHAIN.find(rest) {
        return Some(dotted_name(s, pos, m.as_str()));
    }
    if let Some(r) = currency_rule(s, pos) {
        return Some(r);
    }
    short_word(s, pos)
}

/// A dotted name without a final abbreviation dot: "e.g", "U.S", "file.txt", "example.com/path".
fn dotted_name(s: &str, pos: usize, name: &str) -> (usize, String) {
    if let Some(sp) = find(DOTTED, &name.to_lowercase()) {
        return (name.len(), match_case(name, sp));
    }
    let segs: Vec<&str> = name.split('.').collect();
    if segs.iter().all(|g| g.len() <= 2 && g.bytes().all(|b| b.is_ascii_alphabetic())) {
        return (name.len(), spell_upper(name));
    }
    let last = segs[segs.len() - 1];
    let extension = FILE_EXTENSIONS.contains(&last.to_lowercase().as_str());
    if !extension && (WORD_TLDS.contains(&last) || (last.len() == 2 && last.bytes().all(|b| b.is_ascii_lowercase()))) {
        let end = pos + name.len();
        let path = URL_PATH.find(&s[end..]).map_or(0, |m| m.end());
        return (name.len() + path, speak_url(&s[pos..end + path]));
    }
    let mut words: Vec<String> = segs.iter().map(|g| speak_url(g)).collect();
    if extension {
        let spelled: Vec<String> = last.chars().map(|c| c.to_lowercase().to_string()).collect();
        *words.last_mut().unwrap() = spelled.join(" ");
    }
    (name.len(), words.join(" dot "))
}

/// Speaks a URL, domain or email part: separators as words, numbers as numbers.
fn speak_url(url: &str) -> String {
    let body = url.split_once("://").map_or(url, |(_, b)| b).trim_end_matches('/');
    let mut words: Vec<String> = Vec::new();
    let mut run = String::new();
    let flush = |run: &mut String, words: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        if run.bytes().all(|b| b.is_ascii_digit()) {
            words.push(if run.len() <= 4 { int_words(run) } else { digit_words(run) });
        } else if run == "www" {
            words.push("w w w".into());
        } else {
            // Letters and digits mixed ("v2"): split at each switch.
            let mut part = String::new();
            let mut digits = false;
            for c in run.chars() {
                if !part.is_empty() && c.is_ascii_digit() != digits {
                    words.push(if digits { int_words(&part) } else { part.clone() });
                    part.clear();
                }
                digits = c.is_ascii_digit();
                part.push(c);
            }
            words.push(if digits { int_words(&part) } else { part });
        }
        run.clear();
    };
    for c in body.chars() {
        let sep = match c {
            '.' => "dot", '/' => "slash", '-' => "dash", '_' => "underscore", '?' => "question mark",
            '=' => "equals", '&' => "and", '#' => "hash", ':' => "colon", '%' => "percent", '~' => "tilde",
            '+' => "plus", '@' => "at",
            c if c.is_alphanumeric() => {
                run.push(c);
                continue;
            }
            _ => "",
        };
        flush(&mut run, &mut words);
        if !sep.is_empty() {
            words.push(sep.into());
        }
    }
    flush(&mut run, &mut words);
    words.join(" ")
}

/// "March 12", "Mar. 12th, 2026", "May 2026".
fn month_date(s: &str, pos: usize) -> Option<(usize, String)> {
    let c = MONTH_DATE.captures(&s[pos..])?;
    let month_tok = c.get(1)?.as_str();
    let month = MONTHS[month_number(month_tok)? - 1];
    if !c[2].is_empty() && MONTHS.contains(&month_tok) {
        return None;
    }
    let num = &c[3];
    let mut end = pos + c.get(0)?.end();
    if !boundary_at(s, end) || matches!(char_at(s, end), Some(':' | '/')) {
        return None;
    }
    let n: u64 = num.parse().ok()?;
    if num.len() == 4 && c.get(4).is_none() {
        return (1000..3000).contains(&n).then(|| (end - pos, format!("{month} {}", year_words(n))));
    }
    if num.len() > 2 || !(1..=31).contains(&n) || num.starts_with('0') && num.len() == 1 {
        return None;
    }
    let mut out = format!("{month} {}", ordinal(n));
    if let Some(y) = DATE_YEAR.captures(&s[end..]) {
        let yend = end + y.get(0)?.end();
        if boundary_at(s, yend) {
            out.push_str(&format!("{} {}", &y[1], year_words(y[2].parse().ok()?)));
            end = yend;
        }
    }
    Some((end - pos, out))
}

/// Abbreviations written without a dot, and "w/", "w/o".
fn short_word(s: &str, pos: usize) -> Option<(usize, String)> {
    let rest = &s[pos..];
    if let Some(c) = TITLE_NO_DOT.captures(rest) {
        let t = c.get(1)?;
        let ahead = Ahead { rest: rest[t.end()..].trim_start(), eof: true };
        let spoken = match t.as_str() {
            "Dr" | "St" if !ahead.starts_name()? => {
                let prev = prev_token(s, pos);
                if t.as_str() == "Dr" && !prev.is_some_and(is_name) { "Doctor" } else if t.as_str() == "Dr" { "Drive" } else { "Street" }
            }
            "Dr" => "Doctor",
            "St" => "Saint",
            k => find(TITLES, k)?,
        };
        return Some((t.end(), spoken.to_string()));
    }
    if let Some(c) = ERA_BEFORE.captures(rest) {
        return Some((c[1].len(), spell_upper(&c[1])));
    }
    for (word, spoken) in [("w/o", "without"), ("w/", "with"), ("vs", "versus"), ("etc", "et cetera")] {
        if rest.starts_with(word) && (word.ends_with('/') || boundary_at(s, pos + word.len()))
            && char_at(s, pos + word.len()) != Some('.')
        {
            return Some((word.len(), spoken.to_string()));
        }
    }
    None
}

/// Keywords after which a roman numeral is a plain number ("Chapter IV", "World War II").
const ROMAN_KEYWORDS: &[&str] = &[
    "chapter", "part", "book", "volume", "vol", "vols", "act", "scene", "section", "sect", "phase",
    "level", "stage", "round", "episode", "season", "article", "title", "class", "type", "mark", "mk",
    "psalm", "canto", "appendix", "annex", "grade", "tier", "wave", "war", "bowl", "ch", "chap", "bk",
    "pt", "era", "age", "generation", "series", "day", "floor", "track", "verse", "lesson", "unit",
];

/// Names that take regnal numbers, including the single-letter ones ("Henry V", "George I").
const REGNAL_NAMES: &[&str] = &[
    "Henry", "Louis", "Charles", "George", "Edward", "William", "Richard", "James", "Elizabeth", "Mary",
    "Victoria", "Philip", "Peter", "Catherine", "Frederick", "Ludwig", "John", "Paul", "Benedict", "Pius",
    "Leo", "Gregory", "Innocent", "Clement", "Alexander", "Constantine", "Napoleon", "Ramesses", "Ramses",
    "Amenhotep", "Thutmose", "Nicholas", "Ivan", "Alfonso", "Ferdinand", "Isabella", "Henri", "Gustav",
    "Carl", "Olaf", "Harald", "Christian", "Wilhelm", "Friedrich", "Otto", "Rudolf", "Maximilian",
    "Selim", "Mehmed", "Suleiman", "Murad", "Darius", "Xerxes", "Ptolemy", "Cleopatra", "Antiochus",
    "Baldwin", "Robert", "David", "Malcolm", "Kenneth", "Duncan", "Stephen", "Juan", "Carlos", "Felipe",
    "Pedro", "Manuel", "Afonso", "Sancho", "Edmund", "Harold", "Anne", "Urban", "Boniface", "Sixtus",
    "Julius", "Pope", "King", "Queen", "Emperor", "Tsar", "Czar", "Pharaoh", "Sultan", "Shah",
];

fn roman_rule(s: &str, pos: usize) -> Option<(usize, String)> {
    let numeral = ROMAN.find(&s[pos..])?.as_str();
    let end = pos + numeral.len();
    let next = char_at(s, end);
    if next.is_some_and(char::is_alphanumeric) {
        return None;
    }
    if matches!(next, Some('\'' | '’')) && char_at(s, end + 1).is_some_and(|c| c.is_alphabetic() && c != 's') {
        return None;
    }
    let v = roman_value(numeral)?;
    let len = numeral.len() + trailing_dot(s, end);
    let raw = s[..pos].trim_end();
    let prev = prev_token(s, pos)?;
    if raw.len() == s[..pos].len() {
        return None;
    }
    let key = prev.trim_end_matches('.').to_lowercase();
    if ROMAN_KEYWORDS.contains(&key.as_str()) {
        return Some((len, cardinal(v)));
    }
    if REGNAL_NAMES.contains(&prev) {
        let single_ok = match numeral {
            "I" => !next.is_some_and(char::is_whitespace),
            "X" | "L" | "C" | "D" | "M" => false,
            _ => true,
        };
        if single_ok {
            return Some((len, format!("the {}", ordinal(v))));
        }
    }
    let all_caps = prev.chars().all(|c| !c.is_lowercase());
    if numeral.len() >= 2 && (2..=39).contains(&v) && is_name(prev) && !all_caps {
        return Some((len, format!("the {}", ordinal(v))));
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Numbers: dates, times, phone numbers, currency, percent, units, fractions, ranges, years
// ---------------------------------------------------------------------------------------------

static GROUPED: LazyLock<Regex> = LazyLock::new(|| re(r"^\d{1,3}(?:,\d{3})+"));
static DIGITS: LazyLock<Regex> = LazyLock::new(|| re(r"^\d+"));
static PHONE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:(\d{3})[-.](\d{3})[-.]|(\d{3}) (\d{3}) |(\d{3})-)(\d{4})"));
static PAREN_PHONE: LazyLock<Regex> = LazyLock::new(|| re(r"^\((\d{3})\) ?(\d{3})[-. ](\d{4})"));
static ISO_DATE: LazyLock<Regex> = LazyLock::new(|| re(r"^(\d{4})[-/](\d{1,2})[-/](\d{1,2})"));
static NUM_DATE: LazyLock<Regex> = LazyLock::new(|| re(r"^(\d{1,2})([/.-])(\d{1,2})([/.-])(\d{4}|\d{2})"));
static TIME: LazyLock<Regex> = LazyLock::new(|| re(r"^(\d{1,2}):(\d{2})(?::(\d{2}))?"));
static RATIO: LazyLock<Regex> = LazyLock::new(|| re(r"^(\d+):(\d+)"));
static MERIDIEM: LazyLock<Regex> = LazyLock::new(|| re(r"^ ?(?:([aApP])\. ?([mM])|([aApP])([mM]))"));
static VERSION: LazyLock<Regex> = LazyLock::new(|| re(r"^\d+(?:\.\d+){2,}"));
static FEET_INCHES: LazyLock<Regex> = LazyLock::new(|| re(r#"^(\d{1,2})['’′] ?(\d{1,2})(?:"|”|″|'')"#));
static ORDINAL_SUFFIX: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:st|nd|rd|th)"));
static DECADE_SUFFIX: LazyLock<Regex> = LazyLock::new(|| re(r"^['’]?s"));
static MONTH_AFTER: LazyLock<Regex> = LazyLock::new(|| {
    re(r"^\s+(January|February|March|April|May|June|July|August|September|October|November|December|Sept|Jan|Feb|Mar|Apr|Jun|Jul|Aug|Sep|Oct|Nov|Dec)")
});
static MIXED: LazyLock<Regex> = LazyLock::new(|| re(r"^ (\d{1,3})/(\d{1,3})"));
static SLASH_NUM: LazyLock<Regex> = LazyLock::new(|| re(r"^/(\d{1,3})"));
static RANGE_DASH: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:-|\s?[–—]\s?)"));
static TIMES_BY: LazyLock<Regex> = LazyLock::new(|| re(r"^ ?x ?"));
static ERA: LazyLock<Regex> = LazyLock::new(|| re(r"^ ?(BCE|BC|AD|CE|B\.C\.E|B\.C|A\.D|C\.E)"));
static SCALE_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"^ (thousand|million|billion|trillion)"));
static SCALE_LETTER: LazyLock<Regex> = LazyLock::new(|| re(r"^(k|K|mn|m|M|bn|b|B|tn)"));
static MONEY_RANGE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:-|\s?[–—]\s?| to )"));
static UNITS_BY_LENGTH: LazyLock<Vec<&'static Unit>> = LazyLock::new(|| {
    let mut v: Vec<&Unit> = UNITS.iter().collect();
    v.sort_by_key(|u| std::cmp::Reverse(u.key.chars().count()));
    v
});

/// Lowercase words after a 4-digit number that still leave it a year ("in 1990 the ...").
const FUNCTION_WORDS: &[&str] = &[
    "the", "a", "an", "and", "or", "but", "to", "when", "while", "after", "before", "as", "at", "on",
    "in", "he", "she", "it", "they", "we", "i", "you", "there", "this", "that", "was", "were", "is",
    "had", "of", "his", "her", "their", "its", "with", "by", "for", "during", "until", "so", "then", "saw",
    "came", "brought", "marked", "began", "ended", "through", "onward", "onwards", "election", "season",
];

/// Words after which "in" right after a number is the unit ("5 in tall").
const INCH_FOLLOWERS: &[&str] = &[
    "tall", "long", "wide", "deep", "thick", "high", "across", "diameter", "x", "by", "of", "in",
];

/// A parsed number token.
struct Num<'a> {
    neg: bool,
    /// Integer digits without separators; empty for ".5".
    int: String,
    frac: Option<&'a str>,
    /// Written with thousands separators.
    commas: bool,
    end: usize,
}

impl Num<'_> {
    fn words(&self) -> String {
        let w = decimal_words(&self.int, self.frac);
        if self.neg { format!("minus {w}") } else { w }
    }

    fn is_one(&self) -> bool {
        self.int == "1" && self.frac.is_none()
    }

    /// A bare integer: no sign, decimals or separators.
    fn bare(&self) -> bool {
        !self.neg && self.frac.is_none() && !self.commas && !self.int.is_empty()
    }

    fn value(&self) -> Option<u64> {
        if self.int.len() > 18 { None } else { self.int.parse().ok() }
    }
}

/// Whether a `-` at `pos` can be a minus sign: it follows a boundary, not a word or number.
fn sign_allowed(s: &str, pos: usize) -> bool {
    match s[..pos].chars().next_back() {
        None => true,
        Some(p) => p.is_whitespace() || OPENERS.contains(&p) || matches!(p, '=' | '<' | '>' | '+' | '×' | ':'),
    }
}

/// Parses a number at `pos` (optional sign, separators, decimals, or ".5").
fn parse_num(s: &str, pos: usize) -> Option<Num<'_>> {
    let mut i = pos;
    let mut neg = false;
    if let Some(c @ ('-' | '−')) = char_at(s, i) {
        if !sign_allowed(s, pos) {
            return None;
        }
        neg = true;
        i += c.len_utf8();
    }
    let rest = &s[i..];
    let mut commas = false;
    let int = match GROUPED.find(rest) {
        Some(m) if !char_at(s, i + m.end()).is_some_and(|c| c.is_ascii_digit()) => {
            commas = true;
            m.as_str().replace(',', "")
        }
        _ => DIGITS.find(rest).map_or(String::new(), |m| m.as_str().to_string()),
    };
    i += if commas { GROUPED.find(rest)?.end() } else { int.len() };
    let mut frac = None;
    if char_at(s, i) == Some('.') {
        if let Some(m) = DIGITS.find(&s[i + 1..]) {
            frac = Some(&s[i + 1..i + 1 + m.end()]);
            i += 1 + m.end();
        }
    }
    if int.is_empty() && frac.is_none() {
        return None;
    }
    Some(Num { neg, int, frac, commas, end: i })
}

/// Number rules at a digit, `.` or minus sign.
fn numeric_rule(s: &str, pos: usize) -> Option<(usize, String)> {
    let c = char_at(s, pos)?;
    let prev = s[..pos].chars().next_back();
    if c == '-' && char_at(s, pos + 1) == Some('>') {
        return Some((2, "to".into()));
    }
    if matches!(c, '-' | '−') {
        if !sign_allowed(s, pos) {
            return None;
        }
        let after = pos + c.len_utf8();
        if let Some((len, words)) = currency_rule(s, after) {
            return Some((after - pos + len, format!("minus {words}")));
        }
        if c == '-' && char_at(s, after) == Some(' ') {
            let before = s[..pos].trim_end_matches(' ').chars().next_back();
            let operand = s[after..].trim_start_matches(' ').chars().next();
            if before.is_some_and(|b| b.is_ascii_digit()) && operand.is_some_and(|o| o.is_ascii_digit()) {
                return Some((1, "minus".into()));
            }
        }
        if !char_at(s, after).is_some_and(|d| d.is_ascii_digit() || d == '.') {
            return None;
        }
    }
    if c == '.' && (prev.is_some_and(char::is_alphanumeric) || !char_at(s, pos + 1).is_some_and(|d| d.is_ascii_digit())) {
        return None;
    }
    if c.is_ascii_digit() {
        if let Some(r) = special_number(s, pos) {
            return Some(r);
        }
    }
    let num = parse_num(s, pos)?;
    let (end, words) = number_with_context(s, pos, &num);
    Some((end - pos, words))
}

/// Shapes read as a whole: phone numbers, numeric dates, times, versions, feet and inches, ratios.
fn special_number(s: &str, pos: usize) -> Option<(usize, String)> {
    let rest = &s[pos..];
    let whole = |len: usize| {
        let next = char_at(s, pos + len);
        !next.is_some_and(|c| c.is_alphanumeric())
            && !(matches!(next, Some('/' | '.' | '-' | ':')) && char_at(s, pos + len + 1).is_some_and(|c| c.is_ascii_digit()))
    };
    if let Some(c) = ISO_DATE.captures(rest) {
        let len = c.get(0)?.end();
        if whole(len) {
            if let Some(d) = date_words(c[2].parse().ok()?, c[3].parse().ok()?, &c[1]) {
                return Some((len, d));
            }
        }
    }
    if let Some(c) = NUM_DATE.captures(rest) {
        let len = c.get(0)?.end();
        if c[2] == c[4] && whole(len) {
            let (a, b): (u64, u64) = (c[1].parse().ok()?, c[3].parse().ok()?);
            let (m, d) = if &c[2] == "." || a > 12 { (b, a) } else { (a, b) };
            if let Some(words) = date_words(m, d, &c[5]) {
                return Some((len, words));
            }
        }
    }
    if let Some(c) = PHONE.captures(rest) {
        let len = c.get(0)?.end();
        if whole(len) {
            let groups: Vec<String> = c.iter().skip(1).flatten().map(|g| digit_words(g.as_str())).collect();
            return Some((len, groups.join(", ")));
        }
    }
    if let Some(c) = TIME.captures(rest) {
        let mut len = c.get(0)?.end();
        if whole(len) || meridiem_at(s, pos + len).0.is_some() {
            let (meridiem, mlen) = meridiem_at(s, pos + len);
            let sec = c.get(3).and_then(|x| x.as_str().parse().ok());
            if let Some(w) = time_words(c[1].parse().ok()?, c[2].parse().ok()?, sec, meridiem) {
                len += mlen;
                return Some((len, w));
            }
        }
    }
    if let Some(m) = VERSION.find(rest) {
        if whole(m.end()) {
            let parts: Vec<String> = m.as_str().split('.').map(int_words).collect();
            return Some((m.end(), parts.join(" dot ")));
        }
    }
    if let Some(c) = FEET_INCHES.captures(rest) {
        let (f, i): (u64, u64) = (c[1].parse().ok()?, c[2].parse().ok()?);
        if i < 12 {
            let feet = if f == 1 { "foot" } else { "feet" };
            let inches = if i == 1 { "inch" } else { "inches" };
            return Some((c.get(0)?.end(), format!("{} {feet} {} {inches}", cardinal(f), cardinal(i))));
        }
    }
    if let Some(c) = RATIO.captures(rest) {
        let len = c.get(0)?.end();
        if whole(len) {
            return Some((len, format!("{} to {}", int_words(&c[1]), int_words(&c[2]))));
        }
    }
    None
}

/// "a.m."/"pm" after a time at byte `at`: its spoken form and the bytes it takes, including a
/// final `.` that does not end the sentence.
fn meridiem_at(s: &str, at: usize) -> (Option<&'static str>, usize) {
    let Some(c) = MERIDIEM.captures(&s[at..]) else { return (None, 0) };
    let end = at + c.get(0).map_or(0, |m| m.end());
    if !boundary_at(s, end) {
        return (None, 0);
    }
    let letter = c.get(1).or(c.get(3)).map_or("", |m| m.as_str());
    let spoken = if letter.eq_ignore_ascii_case("a") { "A M" } else { "P M" };
    let dot = if c.get(1).is_some() { trailing_dot(s, end) } else { 0 };
    (Some(spoken), end - at + dot)
}

/// "March twelfth, twenty twenty-six"; `None` for an impossible month or day.
fn date_words(m: u64, d: u64, year: &str) -> Option<String> {
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y: u64 = year.parse().ok()?;
    let year = if year.len() == 2 {
        if y < 10 { format!("oh {}", ONES[y as usize]) } else { below_hundred(y) }
    } else {
        year_words(y)
    };
    Some(format!("{} {}, {year}", MONTHS[m as usize - 1], ordinal(d)))
}

/// Reads a number together with what follows it; returns the end byte and the words.
fn number_with_context(s: &str, pos: usize, num: &Num) -> (usize, String) {
    let end = num.end;
    let rest = &s[end..];
    let plain = !num.neg && num.frac.is_none() && !num.int.is_empty();
    if plain {
        if let Some(m) = ORDINAL_SUFFIX.find(rest) {
            if boundary_at(s, end + m.end()) {
                let ord = ordinal_words(&int_words(&num.int));
                let e = end + m.end();
                if let Some((me, month)) = month_after(s, e) {
                    return (me, format!("the {ord} of {month}"));
                }
                return (e, ord);
            }
        }
    }
    if num.bare() {
        let v = num.value().unwrap_or(0);
        if let Some(m) = DECADE_SUFFIX.find(rest) {
            let decade = v % 10 == 0 && (num.int.len() == 2 && v >= 10 || num.int.len() == 4 && (1000..3000).contains(&v));
            if decade && boundary_at(s, end + m.end()) {
                return (end + m.end(), decade_words(v));
            }
        }
        if num.int.len() <= 2 && (1..=31).contains(&v) {
            if let Some((me, month)) = month_after(s, end) {
                let mut out = format!("the {} of {month}", ordinal(v));
                let mut e = me;
                if let Some(y) = DATE_YEAR.captures(&s[me..]) {
                    let ye = me + y.get(0).map_or(0, |m| m.end());
                    if boundary_at(s, ye) {
                        out.push_str(&format!("{} {}", &y[1], year_words(y[2].parse().unwrap_or(0))));
                        e = ye;
                    }
                }
                return (e, out);
            }
        }
        if num.int.len() <= 2 && (1..=12).contains(&v) {
            if let (Some(mer), len) = meridiem_at(s, end) {
                return (end + len, format!("{} {mer}", cardinal(v)));
            }
        }
        if let Some(r) = fraction_after(s, num, v) {
            return r;
        }
        if let Some(c) = SLASH_NUM.captures(rest) {
            let e = end + c.get(0).map_or(0, |m| m.end());
            if !char_at(s, e).is_some_and(|c| c.is_ascii_digit() || c == '/') && boundary_at(s, e) {
                if let Some(r) = slashed_pair(s, pos, e, v, &c[1]) {
                    return r;
                }
            }
        }
    }
    if let Some(r) = range_after(s, pos, num) {
        return r;
    }
    if let Some(c) = TIMES_BY.find(rest) {
        let e = end + c.end();
        if char_at(s, e).is_some_and(|c| c.is_ascii_digit()) && c.as_str().contains('x') {
            return (e, format!("{} by", num.words()));
        }
        if c.as_str().starts_with('x') && boundary_at(s, end + 1) {
            return (end + 1, format!("{} times", num.words()));
        }
    }
    if let Some((e, sfx)) = suffix(s, end, num.bare() && num.int.len() <= 4) {
        return (e, sfx.render(num, &num.words()));
    }
    if is_year(s, pos, num) {
        return (end, year_words(num.value().unwrap_or(0)));
    }
    (end, num.words())
}

/// A month name after a day number: end byte (with a non-final abbreviation dot) and full name.
fn month_after(s: &str, at: usize) -> Option<(usize, &'static str)> {
    let c = MONTH_AFTER.captures(&s[at..])?;
    let e = at + c.get(0)?.end();
    if !boundary_at(s, e) {
        return None;
    }
    let name = MONTHS[month_number(&c[1])? - 1];
    let dot = if name != &c[1] { trailing_dot(s, e) } else { 0 };
    Some((e + dot, name))
}

/// Mixed numbers ("1 1/2", "1½", "2 ¾") with an optional unit.
fn fraction_after(s: &str, num: &Num, whole: u64) -> Option<(usize, String)> {
    let end = num.end;
    let (n, d, e) = if let Some(c) = MIXED.captures(&s[end..]) {
        let e = end + c.get(0)?.end();
        if char_at(s, e).is_some_and(|c| c.is_ascii_digit() || c == '/') {
            return None;
        }
        (c[1].parse().ok()?, c[2].parse().ok()?, e)
    } else {
        let skip = usize::from(char_at(s, end) == Some(' '));
        let v = char_at(s, end + skip)?;
        let (n, d) = vulgar(v)?;
        (n, d, end + skip + v.len_utf8())
    };
    if n == 0 || d < 2 || n >= d {
        return None;
    }
    let words = format!("{} and {}", cardinal(whole), fraction_after_and(n, d));
    if let Some((ue, _, many)) = unit_after(s, e) {
        return Some((ue, format!("{words} {many}")));
    }
    Some((e, words))
}

/// "1/2", "3/4 cup", "24/7", "on 12/25" (month/day after a date word), "12/20" ("twelve out of
/// twenty"). `pos` is the numerator's start, `e` the end of the denominator.
fn slashed_pair(s: &str, pos: usize, e: usize, n: u64, den: &str) -> Option<(usize, String)> {
    let d: u64 = den.parse().ok()?;
    if den.starts_with('0') {
        return None;
    }
    if (n, d) == (24, 7) {
        return Some((e, "twenty-four seven".into()));
    }
    const DENOMINATORS: [u64; 15] = [2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 16, 20, 32, 64, 100];
    let proper = n >= 1 && n < d && DENOMINATORS.contains(&d);
    let improper = n >= d && n < 10 && (2..=4).contains(&d);
    if proper || improper {
        if let Some((ue, one, many)) = unit_after(s, e) {
            let words = if !proper {
                format!("{} {many}", fraction_words(n, d))
            } else if (n, d) == (1, 2) {
                format!("half {} {one}", article(&one))
            } else {
                format!("{} of {} {one}", fraction_words(n, d), article(&one))
            };
            return Some((ue, words));
        }
    }
    let date_cue = prev_token(s, pos).is_some_and(|w| DATE_CUES.contains(&w.to_lowercase().as_str()));
    if date_cue && (1..=12).contains(&n) && (1..=31).contains(&d) {
        return Some((e, format!("{} {}", MONTHS[n as usize - 1], ordinal(d))));
    }
    if (proper || improper) && d <= 10 {
        return Some((e, fraction_words(n, d)));
    }
    if n == d {
        return Some((e, format!("{0} {0}", cardinal(n))));
    }
    if n < d {
        return Some((e, format!("{} out of {}", cardinal(n), cardinal(d))));
    }
    Some((e, format!("{} slash {}", cardinal(n), cardinal(d))))
}

/// Words before "12/25" that make it a month and day.
const DATE_CUES: &[&str] = &["on", "by", "until", "till", "since", "from", "before", "after", "due", "dated", "through"];

/// A unit or measure noun at byte `at`: end byte, singular and plural spoken forms.
fn unit_after(s: &str, at: usize) -> Option<(usize, String, String)> {
    if let Some(u) = match_unit(s, at) {
        return Some(u);
    }
    let rest = s.get(at..)?.strip_prefix(' ')?;
    let len = rest.find(|c: char| !c.is_alphabetic()).unwrap_or(rest.len());
    let w = &rest[..len];
    let (one, many) = MEASURE_NOUNS.iter().find(|(o, m)| *o == w || *m == w)?;
    let keep = if w == *many { many } else { one };
    Some((at + 1 + len, one.to_string(), keep.to_string()))
}

/// "10-20", "1990–1995", "10-20 km", "15-20%".
fn range_after(s: &str, pos: usize, num: &Num) -> Option<(usize, String)> {
    if num.neg {
        return None;
    }
    let dash = RANGE_DASH.find(&s[num.end..])?;
    let p2 = num.end + dash.end();
    if !char_at(s, p2)?.is_ascii_digit() {
        return None;
    }
    let second = parse_num(s, p2)?;
    if char_at(s, second.end).is_some_and(|c| c.is_ascii_digit() || c == '-') {
        return None;
    }
    let (v1, v2) = (num.value(), second.value());
    let year1 = num.bare() && num.int.len() == 4 && v1.is_some_and(|v| (1000..2100).contains(&v));
    let year2 = second.bare() && (second.int.len() == 4 && v2.is_some_and(|v| (1000..2100).contains(&v)) || second.int.len() == 2);
    let (w1, w2) = if year1 && year2 && is_year(s, pos, num) {
        let y2 = v2.unwrap_or(0);
        (year_words(v1.unwrap_or(0)), if second.int.len() == 2 { below_hundred(y2) } else { year_words(y2) })
    } else {
        (num.words(), second.words())
    };
    if let Some((e, sfx)) = suffix(s, second.end, false) {
        return Some((e, format!("{w1} to {}", sfx.render(&second, &w2))));
    }
    Some((second.end, format!("{w1} to {w2}")))
}

/// Whether a bare 4-digit number reads as a year: 1000-2099, unless an ordinary lowercase word
/// follows ("1500 soldiers").
fn is_year(s: &str, pos: usize, num: &Num) -> bool {
    if !num.bare() || num.int.len() != 4 || !num.value().is_some_and(|v| (1000..2100).contains(&v)) {
        return false;
    }
    if prev_token(s, pos).is_some_and(|w| w.eq_ignore_ascii_case("year")) {
        return true;
    }
    let rest = &s[num.end..];
    let Some(after) = rest.strip_prefix(|c: char| c.is_whitespace()) else { return true };
    let w: String = after.chars().take_while(|c| c.is_alphabetic()).collect();
    !(w.starts_with(char::is_lowercase) && !FUNCTION_WORDS.contains(&w.as_str()))
}

enum Suffix {
    Percent,
    PerMille,
    Cents,
    Money(&'static Currency),
    Era(String),
    Unit(String, String),
}

impl Suffix {
    /// The number (already read as `words`) with this suffix.
    fn render(&self, num: &Num, words: &str) -> String {
        match self {
            Suffix::Percent => format!("{words} percent"),
            Suffix::PerMille => format!("{words} per mille"),
            Suffix::Cents => format!("{words} {}", if num.is_one() { "cent" } else { "cents" }),
            Suffix::Money(c) => money(num, None, c),
            Suffix::Era(e) => format!("{} {e}", year_words(num.value().unwrap_or(0))),
            Suffix::Unit(one, many) => format!("{words} {}", if num.is_one() { one } else { many }),
        }
    }
}

/// What follows a number at byte `at`: percent, currency, era (when `era` allows) or unit.
fn suffix(s: &str, at: usize, era: bool) -> Option<(usize, Suffix)> {
    let rest = &s[at..];
    let (sp, body) = match rest.strip_prefix(' ') {
        Some(b) => (1, b),
        None => (0, rest),
    };
    for (sym, sfx) in [("%", Suffix::Percent), ("‰", Suffix::PerMille), ("¢", Suffix::Cents)] {
        if body.starts_with(sym) {
            return Some((at + sp + sym.len(), sfx));
        }
    }
    for (sign, c) in CURRENCY_SIGNS {
        if body.starts_with(sign) && !body[sign.len()..].starts_with(|c: char| c.is_ascii_digit()) {
            return Some((at + sp + sign.len(), Suffix::Money(c)));
        }
    }
    for (code, c) in CURRENCY_CODES {
        if body.starts_with(code) && boundary_at(s, at + sp + code.len()) {
            return Some((at + sp + code.len(), Suffix::Money(c)));
        }
    }
    if era {
        if let Some(c) = ERA.captures(rest) {
            let e = at + c.get(0)?.end();
            if boundary_at(s, e) {
                let dot = if c[1].contains('.') { trailing_dot(s, e) } else { 0 };
                return Some((e + dot, Suffix::Era(spell_upper(&c[1]))));
            }
        }
    }
    let (e, one, many) = match_unit(s, at)?;
    Some((e, Suffix::Unit(one, many)))
}

/// Matches `key` at the start of `input`; a space in `key` matches an optional `.` and an optional
/// space. Returns the bytes matched.
fn match_key(input: &str, key: &str) -> Option<usize> {
    let mut i = 0;
    for k in key.chars() {
        if k == ' ' {
            if input[i..].starts_with('.') {
                i += 1;
            }
            if input[i..].starts_with(' ') {
                i += 1;
            }
            continue;
        }
        if !input[i..].starts_with(k) {
            return None;
        }
        i += k.len_utf8();
    }
    Some(i)
}

/// A unit symbol after a number at byte `at`, with powers ("m²") and rates ("km/h"): end byte
/// (with a non-final abbreviation dot), singular and plural spoken forms.
fn match_unit(s: &str, at: usize) -> Option<(usize, String, String)> {
    let spaced = char_at(s, at) == Some(' ');
    let start = at + usize::from(spaced);
    let (unit, mut e) = UNITS_BY_LENGTH.iter().find_map(|u| {
        if spaced && u.tight {
            return None;
        }
        let e = start + match_key(&s[start..], u.key)?;
        let next = char_at(s, e);
        let ok = !next.is_some_and(|c| c.is_alphanumeric() && !matches!(c, '²' | '³'))
            && (u.key != "in" || inch_context(s, e));
        ok.then_some((u, e))
    })?;
    let (mut one, mut many) = (unit.one.to_string(), unit.many.to_string());
    match power_at(s, e) {
        Some((2, len)) => {
            (one, many) = (format!("square {one}"), format!("square {many}"));
            e += len;
        }
        Some((_, len)) => {
            (one, many) = (format!("cubic {one}"), format!("cubic {many}"));
            e += len;
        }
        None => {}
    }
    if char_at(s, e) == Some('/') && !char_at(s, e + 1).is_some_and(|c| c == ' ') {
        if let Some((e2, per, _)) = match_unit(s, e + 1) {
            let per = per.strip_prefix("square ").map_or(per.clone(), |p| format!("{p} squared"));
            return Some((e2, format!("{one} per {per}"), format!("{many} per {per}")));
        }
    }
    if unit.key.ends_with(|c: char| c.is_ascii_alphabetic()) {
        e += trailing_dot(s, e);
    }
    Some((e, one, many))
}

/// A power marker after a unit: exponent and bytes.
fn power_at(s: &str, at: usize) -> Option<(u8, usize)> {
    match char_at(s, at)? {
        '²' => Some((2, '²'.len_utf8())),
        '³' => Some((3, '³'.len_utf8())),
        '^' => match char_at(s, at + 1)? {
            '2' => Some((2, 2)),
            '3' => Some((3, 2)),
            _ => None,
        },
        _ => None,
    }
}

/// Whether "in" ending at byte `e` after a number is the inch unit.
fn inch_context(s: &str, e: usize) -> bool {
    match char_at(s, e) {
        None => true,
        Some('.') => true,
        Some(c) if !c.is_whitespace() => !c.is_alphanumeric(),
        Some(_) => {
            let w: String = s[e..].trim_start().chars().take_while(|c| c.is_alphabetic()).collect();
            INCH_FOLLOWERS.contains(&w.as_str())
        }
    }
}

/// An amount with a currency sign or code at `pos`: "$3.50", "€1,299.99", "USD 5", "$1.5 million".
fn currency_rule(s: &str, pos: usize) -> Option<(usize, String)> {
    let rest = &s[pos..];
    let (len, c) = CURRENCY_SIGNS
        .iter()
        .find(|(k, _)| rest.starts_with(k))
        .map(|(k, c)| (k.len(), c))
        .or_else(|| {
            CURRENCY_CODES
                .iter()
                .find(|(k, _)| rest.starts_with(k) && !char_at(s, pos + k.len()).is_some_and(char::is_alphabetic))
                .map(|(k, c)| (k.len(), c))
        })?;
    let mut i = pos + len;
    if char_at(s, i) == Some(' ') {
        i += 1;
    }
    let inner_sign = matches!(char_at(s, i), Some('-' | '−'));
    if inner_sign {
        i += char_at(s, i)?.len_utf8();
    }
    if !char_at(s, i).is_some_and(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let mut num = parse_num(s, i)?;
    num.neg = inner_sign;
    let (scale, e) = scale_at(s, num.end);
    if let Some(r) = MONEY_RANGE.find(&s[e..]) {
        let mut j = e + r.end();
        if s[j..].starts_with(&rest[..len]) {
            j += len;
        }
        if char_at(s, j).is_some_and(|c| c.is_ascii_digit()) {
            if let Some(second) = parse_num(s, j) {
                let (scale2, e2) = scale_at(s, second.end);
                let simple = |n: &Num| n.frac.is_none_or(|f| f.len() != 2 || c.sub.is_none());
                let words = if simple(&num) && simple(&second) {
                    let w1 = scale.map_or(num.words(), |sc| format!("{} {sc}", num.words()));
                    let w2 = scale2.map_or(second.words(), |sc| format!("{} {sc}", second.words()));
                    format!("{w1} to {w2} {}", c.many)
                } else {
                    format!("{} to {}", money(&num, scale, c), money(&second, scale2, c))
                };
                return Some((e2 - pos, words));
            }
        }
    }
    Some((e - pos, money(&num, scale, c)))
}

/// A scale after an amount ("$5 million", "$2.5bn"): the scale word and the end byte.
fn scale_at(s: &str, at: usize) -> (Option<&'static str>, usize) {
    let rest = &s[at..];
    if let Some(c) = SCALE_WORD.captures(rest) {
        let e = at + c[0].len();
        if boundary_at(s, e) {
            let w = ["thousand", "million", "billion", "trillion"].into_iter().find(|w| *w == &c[1]);
            return (w, e);
        }
    }
    if let Some(m) = SCALE_LETTER.find(rest) {
        let e = at + m.end();
        if boundary_at(s, e) {
            let w = match m.as_str() {
                "k" | "K" => "thousand",
                "m" | "M" | "mn" => "million",
                "tn" => "trillion",
                _ => "billion",
            };
            return (Some(w), e);
        }
    }
    (None, at)
}

/// Spoken amount: "three dollars and fifty cents", "one dollar", "two point five billion dollars".
fn money(num: &Num, scale: Option<&str>, c: &Currency) -> String {
    let sign = if num.neg { "minus " } else { "" };
    let unsigned = decimal_words(&num.int, num.frac);
    if let Some(sc) = scale {
        return format!("{sign}{unsigned} {sc} {}", c.many);
    }
    let int_zero = num.int.bytes().all(|b| b == b'0');
    let main = |n: &str| if n == "1" { c.one } else { c.many };
    let body = match (num.frac, c.sub) {
        (None, _) => format!("{} {}", int_words(&num.int), main(&num.int)),
        (Some(f), Some((so, sm))) if f.len() == 2 => {
            let sub: u64 = f.parse().unwrap_or(0);
            let sub_name = if sub == 1 { so } else { sm };
            match (int_zero, sub) {
                (true, 0) => format!("zero {}", c.many),
                (true, _) => format!("{} {sub_name}", cardinal(sub)),
                (false, 0) => format!("{} {}", int_words(&num.int), main(&num.int)),
                (false, _) => format!("{} {} and {} {sub_name}", int_words(&num.int), main(&num.int), cardinal(sub)),
            }
        }
        _ => format!("{unsigned} {}", c.many),
    };
    format!("{sign}{body}")
}

// ---------------------------------------------------------------------------------------------
// Symbols
// ---------------------------------------------------------------------------------------------

static DECADE_SHORT: LazyLock<Regex> = LazyLock::new(|| re(r"^['’](\d)0s"));

fn symbol_rule(s: &str, pos: usize, c: char) -> Option<(usize, String)> {
    if let Some(r) = currency_rule(s, pos) {
        return Some(r);
    }
    if let Some(p) = PAREN_PHONE.captures(&s[pos..]) {
        let len = p.get(0)?.end();
        if boundary_at(s, pos + len) {
            let groups: Vec<String> = p.iter().skip(1).flatten().map(|g| digit_words(g.as_str())).collect();
            return Some((len, groups.join(", ")));
        }
    }
    let n = c.len_utf8();
    let prev = s[..pos].chars().next_back();
    let next = char_at(s, pos + n);
    let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_digit());
    let say = |w: &str| Some((n, w.to_string()));
    // Digits on both sides, ignoring single spaces.
    let between_digits = {
        let before = s[..pos].trim_end_matches(' ').chars().next_back();
        let after = s[pos + n..].trim_start_matches(' ').chars().next();
        digit(before) && digit(after)
    };
    match c {
        '&' => say("and"),
        '@' => say("at"),
        '#' if digit(next) => say("number"),
        '#' if prev.is_some_and(|p| p.is_ascii_uppercase()) && !next.is_some_and(char::is_alphanumeric) => say("sharp"),
        '#' if next.is_some_and(char::is_alphabetic) => say(""),
        '+' => say("plus"),
        '=' if next == Some('=') => Some((2, "equals".into())),
        '=' if next == Some('>') => Some((2, "implies".into())),
        '=' => say("equals"),
        '!' if next == Some('=') => Some((2, "does not equal".into())),
        '<' if next == Some('=') => Some((2, "less than or equal to".into())),
        '>' if next == Some('=') => Some((2, "greater than or equal to".into())),
        '<' if between_digits => say("less than"),
        '>' if between_digits => say("greater than"),
        '×' => say("times"),
        '÷' => say("divided by"),
        '±' => say("plus or minus"),
        '∓' => say("minus or plus"),
        '≈' => say("approximately"),
        '≠' => say("does not equal"),
        '≤' => say("less than or equal to"),
        '≥' => say("greater than or equal to"),
        '→' => say("to"),
        '∞' => say("infinity"),
        '~' if digit(s[pos + n..].trim_start_matches(' ').chars().next()) => say("about"),
        '-' if between_digits && prev == Some(' ') && next == Some(' ') => say("minus"),
        '*' if between_digits => say("times"),
        '*' => say(""),
        '^' if between_digits => say("to the power of"),
        '™' | '®' => say(""),
        '©' => say("copyright"),
        '§' => say("section"),
        '¶' => say("paragraph"),
        '°' => say("degrees"),
        '%' => say("percent"),
        '‰' => say("per mille"),
        '_' if prev.is_some_and(char::is_alphanumeric) && next.is_some_and(char::is_alphanumeric) => say(" "),
        '/' => slash(s, pos),
        '\'' | '’' if !prev.is_some_and(char::is_alphanumeric) => {
            let m = DECADE_SHORT.captures(&s[pos..])?;
            let e = pos + m.get(0)?.end();
            let tens: u64 = m[1].parse().ok()?;
            boundary_at(s, e).then(|| (e - pos, decade_words(tens * 10)))
        }
        _ => {
            let (num, den) = vulgar(c)?;
            if let Some((ue, one, many)) = unit_after(s, pos + n) {
                let w = if (num, den) == (1, 2) {
                    format!("half {} {one}", article(&one))
                } else if num < den {
                    format!("{} of {} {one}", fraction_words(num, den), article(&one))
                } else {
                    format!("{} {many}", fraction_words(num, den))
                };
                return Some((ue - pos, w));
            }
            say(&fraction_words(num, den))
        }
    }
}

/// "/" between words: "and/or" -> "and or", "yes/no" -> "yes or no", otherwise "slash".
fn slash(s: &str, pos: usize) -> Option<(usize, String)> {
    let before: String = s[..pos].chars().rev().take_while(|c| c.is_alphabetic()).collect::<Vec<_>>().into_iter().rev().collect();
    let after: String = s[pos + 1..].chars().take_while(|c| c.is_alphabetic()).collect();
    if before.is_empty() && after.is_empty() {
        let prev = s[..pos].chars().next_back();
        let next = char_at(s, pos + 1);
        return (prev.is_some_and(char::is_alphanumeric) || next.is_some_and(char::is_alphanumeric))
            .then(|| (1, "slash".into()));
    }
    if before == "and" && after == "or" {
        return Some((1, " ".into()));
    }
    let lower = |w: &str| !w.is_empty() && w.chars().all(char::is_lowercase);
    if lower(&before) && lower(&after) {
        return Some((1, " or ".into()));
    }
    Some((1, " slash ".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One `#[test]` per case: `name: input => expected normalize output;`.
    macro_rules! cases {
        ($($name:ident: $input:expr => $expected:expr;)*) => {
            $(
                #[test]
                fn $name() {
                    assert_eq!(normalize($input), $expected, "input: {:?}", $input);
                }
            )*
        };
    }

    /// One `#[test]` per case: `name: text, byte index => expected sentence_end`.
    macro_rules! ends {
        ($($name:ident: $text:expr, $i:expr => $expected:expr;)*) => {
            $(
                #[test]
                fn $name() {
                    assert_eq!(sentence_end($text, $i), $expected, "text: {:?} at {}", $text, $i);
                }
            )*
        };
    }

    /// Byte index of the `n`th (0-based) occurrence of `c`.
    fn nth(text: &str, c: char, n: usize) -> usize {
        text.match_indices(c).nth(n).map(|(i, _)| i).expect("terminator present")
    }

    // ---- regression sentences ----------------------------------------------------------------

    cases! {
        regression_doctor_map:
            "Dr. Smith paid $3.50 for the map on 12/03/2026 at 4:45 p.m."
            => "Doctor Smith paid three dollars and fifty cents for the map on December third, twenty twenty-six at four forty-five P M.";
        regression_tower:
            "The tower is 1,240 feet tall, roughly 378 m."
            => "The tower is one thousand two hundred forty feet tall, roughly three hundred seventy-eight meters.";
        regression_1066:
            "In 1066, about 7,000 soldiers crossed the channel."
            => "In ten sixty-six, about seven thousand soldiers crossed the channel.";
        regression_nato:
            "The NATO briefing lasted 2.5 hours; the CIA report was 47 pages."
            => "The NATO briefing lasted two point five hours; the CIA report was forty-seven pages.";
        regression_chapter:
            "Chapter IV begins on page 112, after the 3rd interlude."
            => "Chapter four begins on page one hundred twelve, after the third interlude.";
        regression_baker_street:
            "Turn left at St. Mary's, then walk 200 yards to No. 9 Baker St."
            => "Turn left at Saint Mary's, then walk two hundred yards to number nine Baker Street.";
        regression_euro:
            "It costs €1,299.99, or about 15% more than last year's model."
            => "It costs one thousand two hundred ninety-nine euros and ninety-nine cents, or about fifteen percent more than last year's model.";
        regression_recipe:
            "Mix 2 tsp. salt with 1/2 cup of water at 70°F."
            => "Mix two teaspoons salt with half a cup of water at seventy degrees Fahrenheit.";
        regression_miles:
            "I walked 2.8 miles." => "I walked two point eight miles.";
    }

    #[test]
    fn regression_miles_sentence_end() {
        let text = "I walked 2.8 miles.";
        assert_eq!(sentence_end(text, nth(text, '.', 0)), Some(false));
        assert_eq!(sentence_end(text, nth(text, '.', 1)), None);
        assert_eq!(sentence_end("I walked 2.8 miles. Then", nth(text, '.', 1)), Some(true));
    }

    // ---- cardinals and decimals --------------------------------------------------------------

    cases! {
        card_zero: "0" => "zero";
        card_single: "7" => "seven";
        card_teen: "13" => "thirteen";
        card_tens: "40" => "forty";
        card_hyphen: "42" => "forty-two";
        card_hundred: "100" => "one hundred";
        card_hundreds: "112" => "one hundred twelve";
        card_thousand_sep: "1,240" => "one thousand two hundred forty";
        card_million_sep: "1,000,000" => "one million";
        card_big_sep: "2,500,013" => "two million five hundred thousand thirteen";
        card_plain_thousand: "4096 bytes" => "four thousand ninety-six bytes";
        card_five_digit: "52000" => "fifty-two thousand";
        card_billion: "3,000,000,000" => "three billion";
        card_leading_zero: "007" => "zero zero seven";
        card_long_digits: "12345678901234567890" => "one two three four five six seven eight nine zero one two three four five six seven eight nine zero";
        card_negative: "It fell to -3 today." => "It fell to minus three today.";
        card_unicode_minus: "−12" => "minus twelve";
        card_negative_decimal: "-0.5" => "minus zero point five";
        dec_simple: "2.8" => "two point eight";
        dec_zero: "0.75" => "zero point seven five";
        dec_leading_dot: "about .5 of it" => "about point five of it";
        dec_long: "3.14159" => "three point one four one five nine";
        dec_with_sep: "1,234.5" => "one thousand two hundred thirty-four point five";
        card_scale_million: "1.5 million people" => "one point five million people";
        card_scale_billion: "7 billion" => "seven billion";
        card_glued_letters: "MP3 player" => "MP three player";
        card_glued_after: "a 3D model" => "a three D model";
        card_hyphen_word: "COVID-19" => "COVID-nineteen";
        card_list: "1, 2, 3" => "one, two, three";
        card_sentence_end: "There were 12." => "There were twelve.";
        card_in_parens: "(5)" => "(five)";
        card_quoted: "\"42\"" => "\"forty-two\"";
        card_bad_grouping: "1,24" => "one,twenty-four";
    }

    // ---- ordinals ----------------------------------------------------------------------------

    cases! {
        ord_first: "1st" => "first";
        ord_second: "2nd" => "second";
        ord_third: "3rd" => "third";
        ord_fourth: "4th" => "fourth";
        ord_fifth: "5th" => "fifth";
        ord_eighth: "8th" => "eighth";
        ord_ninth: "9th" => "ninth";
        ord_twelfth: "12th" => "twelfth";
        ord_twentieth: "20th" => "twentieth";
        ord_twenty_first: "21st" => "twenty-first";
        ord_hundred_twelfth: "112th" => "one hundred twelfth";
        ord_thousandth: "1,000th" => "one thousandth";
        ord_in_sentence: "the 3rd interlude" => "the third interlude";
        ord_month: "the 4th of July" => "the fourth of July";
        ord_before_month: "on 12th March" => "on the twelfth of March";
        ord_century: "the 19th century" => "the nineteenth century";
    }

    // ---- years, decades, eras ----------------------------------------------------------------

    cases! {
        year_1066: "in 1066" => "in ten sixty-six";
        year_2026: "It is 2026." => "It is twenty twenty-six.";
        year_2005: "in 2005" => "in two thousand five";
        year_2000: "in 2000" => "in two thousand";
        year_1900: "in 1900" => "in nineteen hundred";
        year_1905: "in 1905" => "in nineteen oh five";
        year_1999_comma: "In 1999, we left." => "In nineteen ninety-nine, we left.";
        year_before_function_word: "By 2030 the world changed." => "By twenty thirty the world changed.";
        year_count_noun: "1500 soldiers" => "one thousand five hundred soldiers";
        year_count_noun_1066: "1066 arrows" => "one thousand sixty-six arrows";
        year_outside_range: "3000 years" => "three thousand years";
        decade_full: "the 1990s" => "the nineteen nineties";
        decade_hundreds: "the 1900s" => "the nineteen hundreds";
        decade_two_thousands: "the 2000s" => "the two thousands";
        decade_tens: "the 2010s" => "the twenty tens";
        decade_apostrophe: "the '90s" => "the nineties";
        decade_curly: "the ’60s" => "the sixties";
        decade_short: "in his 20s" => "in his twenties";
        decade_possessive_form: "the 1980's" => "the nineteen eighties";
        era_bc: "300 BC" => "three hundred B C";
        era_bce: "44 BCE" => "forty-four B C E";
        era_ad_before: "AD 1066" => "A D ten sixty-six";
        era_ce: "1200 CE" => "twelve hundred C E";
        era_dotted: "500 B.C. was long ago." => "five hundred B C was long ago.";
        era_dotted_end: "It fell in 476 A.D." => "It fell in four hundred seventy-six A D.";
        year_range_en_dash: "1990–1995" => "nineteen ninety to nineteen ninety-five";
        year_range_short: "2020-21" => "twenty twenty to twenty-one";
        year_range_spaced: "from 1914 – 1918" => "from nineteen fourteen to nineteen eighteen";
    }

    // ---- currency ----------------------------------------------------------------------------

    cases! {
        cur_dollars_cents: "$3.50" => "three dollars and fifty cents";
        cur_one_dollar: "$1" => "one dollar";
        cur_one_dollar_cents: "$1.01" => "one dollar and one cent";
        cur_cents_only: "$0.99" => "ninety-nine cents";
        cur_one_cent: "$0.01" => "one cent";
        cur_zero: "$0.00" => "zero dollars";
        cur_whole_cents: "$5.00" => "five dollars";
        cur_thousands: "$1,200" => "one thousand two hundred dollars";
        cur_million: "$1.5 million" => "one point five million dollars";
        cur_billion: "$2.5 billion" => "two point five billion dollars";
        cur_million_whole: "$3 million" => "three million dollars";
        cur_k: "$5k" => "five thousand dollars";
        cur_bn: "$2bn" => "two billion dollars";
        cur_m: "$4M" => "four million dollars";
        cur_odd_decimal: "$3.5" => "three point five dollars";
        cur_euro: "€1,299.99" => "one thousand two hundred ninety-nine euros and ninety-nine cents";
        cur_euro_one: "€1" => "one euro";
        cur_euro_suffix: "50€" => "fifty euros";
        cur_euro_suffix_space: "50 €" => "fifty euros";
        cur_pound: "£5" => "five pounds";
        cur_pound_one: "£1" => "one pound";
        cur_pence: "£0.50" => "fifty pence";
        cur_penny: "£0.01" => "one penny";
        cur_pounds_pence: "£5.20" => "five pounds and twenty pence";
        cur_yen: "¥1000" => "one thousand yen";
        cur_yen_decimal: "¥1.5" => "one point five yen";
        cur_rupee: "₹500" => "five hundred rupees";
        cur_code_prefix: "USD 50" => "fifty US dollars";
        cur_code_suffix: "50 EUR" => "fifty euros";
        cur_code_gbp: "GBP 10.50" => "ten pounds and fifty pence";
        cur_us_dollar: "US$5" => "five US dollars";
        cur_aud: "A$20" => "twenty Australian dollars";
        cur_negative: "-$5" => "minus five dollars";
        cur_negative_inner: "$-5" => "minus five dollars";
        cur_range: "$10-20" => "ten to twenty dollars";
        cur_range_both: "$10-$20" => "ten to twenty dollars";
        cur_range_to: "$5 to $10" => "five to ten dollars";
        cur_range_cents: "$1.50-$2.25" => "one dollar and fifty cents to two dollars and twenty-five cents";
        cur_cents_sign: "50¢" => "fifty cents";
        cur_in_sentence: "It costs $20." => "It costs twenty dollars.";
        cur_sign_alone: "$ signs" => "$ signs";
        cur_leading_dot: "$.50" => "fifty cents";
    }

    // ---- percent -----------------------------------------------------------------------------

    cases! {
        pct_simple: "15%" => "fifteen percent";
        pct_spaced: "15 %" => "fifteen percent";
        pct_decimal: "2.5%" => "two point five percent";
        pct_negative: "-3%" => "minus three percent";
        pct_range: "15-20%" => "fifteen to twenty percent";
        pct_hundred: "100%" => "one hundred percent";
        pct_per_mille: "5‰" => "five per mille";
        pct_alone: "% of" => "percent of";
    }


    // ---- units -------------------------------------------------------------------------------

    cases! {
        unit_meter_one: "1 m" => "one meter";
        unit_meters: "378 m" => "three hundred seventy-eight meters";
        unit_meters_glued: "100m sprint" => "one hundred meters sprint";
        unit_km: "5 km" => "five kilometers";
        unit_km_decimal: "1.5 km" => "one point five kilometers";
        unit_cm: "30cm" => "thirty centimeters";
        unit_mm: "2 mm" => "two millimeters";
        unit_mi: "3 mi" => "three miles";
        unit_ft: "6 ft" => "six feet";
        unit_ft_one: "1 ft" => "one foot";
        unit_in_dot: "5 in. long" => "five inches long";
        unit_in_tall: "5 in tall" => "five inches tall";
        unit_in_end: "It is 5 in." => "It is five inches.";
        unit_in_word: "5 in the box" => "five in the box";
        unit_in_row: "3 in a row" => "three in a row";
        unit_yd: "10 yd" => "ten yards";
        unit_lb: "1 lb" => "one pound";
        unit_lbs: "20 lbs" => "twenty pounds";
        unit_oz: "8 oz" => "eight ounces";
        unit_kg: "70 kg" => "seventy kilograms";
        unit_g: "5 g" => "five grams";
        unit_mg: "500 mg" => "five hundred milligrams";
        unit_l: "2 L" => "two liters";
        unit_ml: "250 ml" => "two hundred fifty milliliters";
        unit_ml_upper: "250 mL" => "two hundred fifty milliliters";
        unit_mph: "60 mph" => "sixty miles per hour";
        unit_kmh: "60 km/h" => "sixty kilometers per hour";
        unit_kph: "1 kph" => "one kilometer per hour";
        unit_mps: "9.8 m/s" => "nine point eight meters per second";
        unit_mps2: "9.8 m/s²" => "nine point eight meters per second squared";
        unit_celsius: "20°C" => "twenty degrees Celsius";
        unit_celsius_negative: "-5°C" => "minus five degrees Celsius";
        unit_fahrenheit: "70°F" => "seventy degrees Fahrenheit";
        unit_fahrenheit_space: "70 °F" => "seventy degrees Fahrenheit";
        unit_degree_one: "1°" => "one degree";
        unit_degrees: "a 90° angle" => "a ninety degrees angle";
        unit_seconds: "5 s" => "five seconds";
        unit_seconds_glued: "45s timeout" => "forty-five seconds timeout";
        unit_decade_not_seconds: "in his 30s" => "in his thirties";
        unit_sec: "10 sec" => "ten seconds";
        unit_min: "5 min" => "five minutes";
        unit_min_dot: "Wait 5 min. then go." => "Wait five minutes then go.";
        unit_h: "24h" => "twenty-four hours";
        unit_hr: "1 hr" => "one hour";
        unit_hrs: "3 hrs" => "three hours";
        unit_ms: "200 ms" => "two hundred milliseconds";
        unit_tsp_dot: "2 tsp. salt" => "two teaspoons salt";
        unit_tsp_one: "1 tsp" => "one teaspoon";
        unit_tbsp: "3 tbsp" => "three tablespoons";
        unit_hz: "50 Hz" => "fifty hertz";
        unit_khz: "44.1 kHz" => "forty-four point one kilohertz";
        unit_ghz: "3 GHz" => "three gigahertz";
        unit_gb: "16 GB" => "sixteen gigabytes";
        unit_mb: "1 MB" => "one megabyte";
        unit_tb: "2TB" => "two terabytes";
        unit_mbps: "100 Mbps" => "one hundred megabits per second";
        unit_watt_tight: "60W bulb" => "sixty watts bulb";
        unit_watt_spaced_stays: "60 W 42nd" => "sixty W forty-second";
        unit_kw: "5 kW" => "five kilowatts";
        unit_volt: "12 V" => "twelve volts";
        unit_square_meters: "5 m²" => "five square meters";
        unit_cubic_meters: "2 m³" => "two cubic meters";
        unit_square_feet: "3 ft²" => "three square feet";
        unit_sq_ft: "500 sq ft" => "five hundred square feet";
        unit_sq_ft_dotted: "500 sq. ft. of space" => "five hundred square feet of space";
        unit_caret_power: "4 m^2" => "four square meters";
        unit_range: "10-20 km" => "ten to twenty kilometers";
        unit_not_word: "5 men" => "five men";
        unit_not_word_glued: "5 grams" => "five grams";
        unit_end_of_sentence: "It weighs 3 kg." => "It weighs three kilograms.";
        unit_end_then_starter: "Add 2 tsp. Then stir." => "Add two teaspoons. Then stir.";
        unit_rpm: "3000 rpm" => "three thousand revolutions per minute";
        unit_db: "85 dB" => "eighty-five decibels";
        unit_psi: "30 psi" => "thirty pounds per square inch";
    }

    // ---- fractions ---------------------------------------------------------------------------

    cases! {
        frac_half: "1/2" => "one half";
        frac_three_quarters: "3/4" => "three quarters";
        frac_quarter: "1/4" => "one quarter";
        frac_two_thirds: "2/3" => "two thirds";
        frac_eighths: "5/8" => "five eighths";
        frac_mixed: "1 1/2" => "one and a half";
        frac_mixed_quarter: "2 1/4" => "two and a quarter";
        frac_mixed_eighth: "3 1/8" => "three and an eighth";
        frac_mixed_cups: "1 1/2 cups" => "one and a half cups";
        frac_half_cup: "1/2 cup" => "half a cup";
        frac_three_quarters_cup: "3/4 cup" => "three quarters of a cup";
        frac_half_hour: "1/2 hour" => "half an hour";
        frac_half_inch: "1/2 in." => "half an inch.";
        frac_vulgar_half: "½" => "one half";
        frac_vulgar_quarter: "¼" => "one quarter";
        frac_vulgar_three_quarters: "¾" => "three quarters";
        frac_vulgar_third: "⅓" => "one third";
        frac_vulgar_unit: "½ tsp" => "half a teaspoon";
        frac_vulgar_mixed: "1½ cups" => "one and a half cups";
        frac_vulgar_mixed_space: "2 ¾ miles" => "two and three quarters miles";
        frac_improper: "3/2" => "three halves";
        frac_24_7: "open 24/7" => "open twenty-four seven";
        frac_month_day: "on 12/25" => "on December twenty-fifth";
        frac_even: "50/50" => "fifty fifty";
        frac_out_of: "12/20 HP" => "twelve out of twenty HP";
        frac_slash: "40/12" => "forty slash twelve";
        frac_no_date_cue: "score 12/25" => "score twelve out of twenty-five";
        frac_tenths: "9/10" => "nine tenths";
    }

    // ---- times -------------------------------------------------------------------------------

    cases! {
        time_basic: "4:45" => "four forty-five";
        time_oh: "4:05" => "four oh five";
        time_oclock: "12:00" => "twelve o'clock";
        time_24h: "16:30" => "sixteen thirty";
        time_24h_hundred: "16:00" => "sixteen hundred";
        time_midnight: "00:15" => "zero fifteen";
        time_pm_dotted: "4:45 p.m." => "four forty-five P M.";
        time_pm_dotted_mid: "At 4:45 p.m. we ate." => "At four forty-five P M we ate.";
        time_pm_glued: "4:45pm" => "four forty-five P M";
        time_am_upper: "7:30 AM" => "seven thirty A M";
        time_am_dotted_upper: "7:30 A.M. sharp" => "seven thirty A M sharp";
        time_hour_pm: "4pm" => "four P M";
        time_hour_am_dotted: "at 7 a.m. tomorrow" => "at seven A M tomorrow";
        time_hour_on_the_dot: "at 12 pm" => "at twelve P M";
        time_seconds: "1:30:15" => "one thirty and fifteen seconds";
        time_noon_pm: "12:00 p.m." => "twelve P M.";
        time_invalid_minutes: "4:75" => "four to seventy-five";
        time_verse: "John 3:16" => "John three sixteen";
        time_ratio: "16:9" => "sixteen to nine";
        time_end_then_starter: "We met at 5 p.m. Then it rained." => "We met at five P M. Then it rained.";
        time_end_then_name: "We met at 5 p.m. John left." => "We met at five P M John left.";
    }

    // ---- dates -------------------------------------------------------------------------------

    cases! {
        date_us_slash: "12/03/2026" => "December third, twenty twenty-six";
        date_day_first_slash: "31/12/2026" => "December thirty-first, twenty twenty-six";
        date_month_first_large_day: "12/31/2026" => "December thirty-first, twenty twenty-six";
        date_dotted: "12.03.2026" => "March twelfth, twenty twenty-six";
        date_dashed: "03-12-2026" => "March twelfth, twenty twenty-six";
        date_two_digit_year: "1/5/26" => "January fifth, twenty-six";
        date_two_digit_year_oh: "1/5/05" => "January fifth, oh five";
        date_iso: "2026-03-12" => "March twelfth, twenty twenty-six";
        date_iso_slash: "2026/03/12" => "March twelfth, twenty twenty-six";
        date_invalid_iso: "2026-13-45" => "twenty twenty-six-thirteen to forty-five";
        date_month_day_year: "March 12, 2026" => "March twelfth, twenty twenty-six";
        date_month_day: "March 12" => "March twelfth";
        date_month_day_suffix: "March 12th" => "March twelfth";
        date_month_abbrev_dot: "Mar. 12" => "March twelfth";
        date_month_abbrev: "Sept 5" => "September fifth";
        date_day_month_year: "12 March 2026" => "the twelfth of March twenty twenty-six";
        date_day_month: "on 5 May" => "on the fifth of May";
        date_day_month_abbrev: "5 Jan. 2026" => "the fifth of January twenty twenty-six";
        date_month_year: "May 2026" => "May twenty twenty-six";
        date_month_invalid_day: "March 45" => "March forty-five";
        date_weekday: "Mon., Jan. 5" => "Monday, January fifth";
        date_lowercase_may: "you may 5 times" => "you may five times";
    }

    // ---- ranges, scores, phone numbers, versions ---------------------------------------------

    cases! {
        range_simple: "10-20" => "ten to twenty";
        range_en_dash: "10–20" => "ten to twenty";
        range_pages: "pp. 4-7" => "pages four to seven";
        range_score: "won 3-2" => "won three to two";
        range_minus: "5 - 3 = 2" => "five minus three equals two";
        phone_dashed: "555-123-4567" => "five five five, one two three, four five six seven";
        phone_spaced: "555 123 4567" => "five five five, one two three, four five six seven";
        phone_parens: "(555) 123-4567" => "five five five, one two three, four five six seven";
        phone_short: "555-1234" => "five five five, one two three four";
        phone_dotted: "555.123.4567" => "five five five, one two three, four five six seven";
        version_three: "v1.2.3" => "v one dot two dot three";
        version_ip: "192.168.0.1" => "one hundred ninety-two dot one hundred sixty-eight dot zero dot one";
        version_two_parts_is_decimal: "v2.5" => "v two point five";
        feet_inches: "5'10\" tall" => "five feet ten inches tall";
        feet_inches_one: "6'1\"" => "six feet one inch";
        times_by: "3 x 4" => "three by four";
        times_glued: "4x4" => "four by four";
        times_multiplier: "3x faster" => "three times faster";
    }

    // ---- roman numerals ----------------------------------------------------------------------

    cases! {
        roman_chapter: "Chapter IV" => "Chapter four";
        roman_part_one: "Part I" => "Part one";
        roman_book: "Book XII" => "Book twelve";
        roman_volume_dot: "Vol. IV" => "Volume four";
        roman_act_scene: "Act I, Scene II" => "Act one, Scene two";
        roman_world_war: "World War II" => "World War two";
        roman_super_bowl: "Super Bowl LVII" => "Super Bowl fifty-seven";
        roman_henry: "Henry VIII" => "Henry the eighth";
        roman_louis: "Louis XIV" => "Louis the fourteenth";
        roman_elizabeth: "Elizabeth II" => "Elizabeth the second";
        roman_henry_v: "Henry V" => "Henry the fifth";
        roman_george_i_end: "George I." => "George the first.";
        roman_george_i_pronoun: "George I think so" => "George I think so";
        roman_possessive: "Henry VIII's wives" => "Henry the eighth's wives";
        roman_generic_king: "King Aldric III" => "King Aldric the third";
        roman_pronoun: "I think I can." => "I think I can.";
        roman_pronoun_contraction: "Then I'm done." => "Then I'm done.";
        roman_mix: "MIX" => "MIX";
        roman_civil: "CIVIL war" => "CIVIL war";
        roman_div: "the DIV tag" => "the DIV tag";
        roman_malcolm_x: "Malcolm X" => "Malcolm X";
        roman_all_caps_prev: "NATO II" => "NATO II";
        roman_lowercase_prev: "the VI" => "the VI";
    }

    // ---- abbreviations -----------------------------------------------------------------------

    cases! {
        abbr_mr: "Mr. Smith" => "Mister Smith";
        abbr_mrs: "Mrs. Smith" => "Missus Smith";
        abbr_ms: "Ms. Smith" => "Miz Smith";
        abbr_dr_title: "Dr. Smith" => "Doctor Smith";
        abbr_dr_title_mid: "I met Dr. Smith." => "I met Doctor Smith.";
        abbr_dr_drive: "on Mulholland Dr." => "on Mulholland Drive.";
        abbr_dr_drive_then: "Mulholland Dr. Then we left." => "Mulholland Drive. Then we left.";
        abbr_dr_after_verb: "Ask Dr. Lee." => "Ask Doctor Lee.";
        abbr_prof: "Prof. Plum" => "Professor Plum";
        abbr_rev: "Rev. Green" => "Reverend Green";
        abbr_gen: "Gen. Grant" => "General Grant";
        abbr_capt: "Capt. Hook" => "Captain Hook";
        abbr_lt: "Lt. Dan" => "Lieutenant Dan";
        abbr_sgt: "Sgt. Pepper" => "Sergeant Pepper";
        abbr_jr_mid: "Martin Luther King Jr. was born" => "Martin Luther King Junior was born";
        abbr_jr_end: "He met Bob Smith Jr." => "He met Bob Smith Junior.";
        abbr_st_saint: "St. Louis" => "Saint Louis";
        abbr_st_saint_possessive: "at St. Mary's" => "at Saint Mary's";
        abbr_st_street: "Baker St." => "Baker Street.";
        abbr_st_street_comma: "Baker St., London" => "Baker Street, London";
        abbr_st_street_then: "Baker St. Then left." => "Baker Street. Then left.";
        abbr_mt: "Mt. Everest" => "Mount Everest";
        abbr_ft_fort: "Ft. Knox" => "Fort Knox";
        abbr_ave: "5th Ave." => "fifth Avenue.";
        abbr_rd: "Abbey Rd. is famous." => "Abbey Road is famous.";
        abbr_blvd: "Sunset Blvd." => "Sunset Boulevard.";
        abbr_apt: "Apt. 4" => "Apartment four";
        abbr_no_number: "No. 9" => "number nine";
        abbr_no_word: "No. Never." => "No. Never.";
        abbr_hash_number: "#9" => "number nine";
        abbr_vs: "Lions vs. Tigers" => "Lions versus Tigers";
        abbr_v: "Roe v. Wade" => "Roe versus Wade";
        abbr_etc_mid: "apples, pears, etc. and more" => "apples, pears, et cetera and more";
        abbr_etc_end: "apples, pears, etc." => "apples, pears, et cetera.";
        abbr_etc_comma: "apples, etc., and pears" => "apples, et cetera, and pears";
        abbr_etc_then: "pears, etc. Then we ate." => "pears, et cetera. Then we ate.";
        abbr_eg: "e.g. Paris" => "for example Paris";
        abbr_eg_comma: "fruit, e.g., apples" => "fruit, for example, apples";
        abbr_ie: "i.e. England" => "that is England";
        abbr_cf: "cf. chapter two" => "compare chapter two";
        abbr_approx: "approx. 5 km" => "approximately five kilometers";
        abbr_approx_capital: "Approx. 5 km" => "Approximately five kilometers";
        abbr_est_number: "est. 1850" => "established eighteen fifty";
        abbr_dept: "the dept. head" => "the department head";
        abbr_inc_mid: "Apple Inc. CEO" => "Apple Incorporated CEO";
        abbr_inc_end: "He works at Apple Inc." => "He works at Apple Incorporated.";
        abbr_ltd: "Acme Ltd. sold it" => "Acme Limited sold it";
        abbr_co: "Smith & Co. sold it" => "Smith and Company sold it";
        abbr_bros: "Warner Bros. film" => "Warner Brothers film";
        abbr_am: "a.m." => "A M.";
        abbr_pp: "pp. 4" => "pages four";
        abbr_p: "p. 12" => "page twelve";
        abbr_p_word: "Plan p. Then" => "Plan p. Then";
        abbr_fig: "fig. 3" => "figure three";
        abbr_ch: "ch. 2" => "chapter two";
        abbr_vol: "vol. 2" => "volume two";
        abbr_ed: "2nd ed. of the book" => "second edition of the book";
        abbr_min_max: "min. and max. values" => "minimum and maximum values";
        abbr_month: "Jan. 5" => "January fifth";
        abbr_sept: "Sept. 30" => "September thirtieth";
        abbr_weekday_no_date: "the Sun. It shone." => "the Sun. It shone.";
        abbr_et_al: "Smith et al. found it" => "Smith et al found it";
        abbr_us: "the U.S. government" => "the U S government";
        abbr_us_end_starter: "in the U.S. The end." => "in the U S. The end.";
        abbr_us_end: "in the U.S." => "in the U S.";
        abbr_usa: "U.S.A." => "U S A.";
        abbr_uk: "the U.K. economy" => "the U K economy";
        abbr_nasa: "N.A.S.A. engineers" => "N A S A engineers";
        abbr_phd: "a Ph.D. student" => "a P H D student";
        abbr_undotted_acronym: "NATO, CIA and FBI" => "NATO, CIA and FBI";
        abbr_us_no_final_dot: "U.S citizens" => "U S citizens";
        abbr_initials: "J. R. R. Tolkien" => "J R R Tolkien";
        abbr_middle_initial: "John F. Kennedy" => "John F Kennedy";
        abbr_initial_end: "I got an A. Then I left." => "I got an A. Then I left.";
        abbr_plan_b_end: "Plan B." => "Plan B.";
        abbr_title_no_dot: "Mr Smith" => "Mister Smith";
        abbr_dr_no_dot: "Dr Jones" => "Doctor Jones";
        abbr_st_no_dot: "St Paul" => "Saint Paul";
        abbr_with: "coffee w/ milk" => "coffee with milk";
        abbr_without: "coffee w/o milk" => "coffee without milk";
        abbr_vs_no_dot: "us vs them" => "us versus them";
        abbr_aka: "Bob a.k.a. the Builder" => "Bob also known as the Builder";
        abbr_ordinary_end: "blah blah. blah blah" => "blah blah. blah blah";
        abbr_ordinary_word: "He left. Then" => "He left. Then";
    }

    // ---- symbols -----------------------------------------------------------------------------

    cases! {
        sym_ampersand: "salt & pepper" => "salt and pepper";
        sym_ampersand_glued: "AT&T" => "AT and T";
        sym_at: "@home" => "at home";
        sym_hash_number: "#1 fan" => "number one fan";
        sym_hashtag: "#blessed" => "blessed";
        sym_c_sharp: "C# code" => "C sharp code";
        sym_plus: "1+1" => "one plus one";
        sym_plus_spaced: "a + b" => "a plus b";
        sym_cpp: "C++" => "C plus plus";
        sym_equals: "x = 5" => "x equals five";
        sym_double_equals: "a == b" => "a equals b";
        sym_not_equals: "a != b" => "a does not equal b";
        sym_times: "3 × 4" => "three times four";
        sym_divide: "8 ÷ 2" => "eight divided by two";
        sym_plus_minus: "±2" => "plus or minus two";
        sym_tilde_about: "~5 km" => "about five kilometers";
        sym_approx: "≈ 3" => "approximately three";
        sym_less_than: "3 < 5" => "three less than five";
        sym_greater_than: "10 > 5" => "ten greater than five";
        sym_less_equal: "a <= b" => "a less than or equal to b";
        sym_arrow: "A -> B" => "A to B";
        sym_unicode_arrow: "A → B" => "A to B";
        sym_trademark: "Brand™" => "Brand";
        sym_registered: "Brand®" => "Brand";
        sym_copyright: "© 2026 Acme" => "copyright twenty twenty-six Acme";
        sym_section: "§ 5" => "section five";
        sym_degree_alone: "rotate ° by" => "rotate degrees by";
        sym_and_or: "and/or" => "and or";
        sym_slash_words: "yes/no" => "yes or no";
        sym_slash_acronyms: "TCP/IP" => "TCP slash IP";
        sym_power: "2^10" => "two to the power of ten";
        sym_star_times: "2 * 3" => "two times three";
        sym_underscore: "snake_case" => "snake case";
        sym_infinity: "∞" => "infinity";
    }

    // ---- URLs, emails, file names ------------------------------------------------------------

    cases! {
        url_https: "https://www.example.com/path" => "w w w dot example dot com slash path";
        url_query: "http://a.io/x?y=1" => "a dot io slash x question mark y equals one";
        url_trailing_period: "Visit https://example.com." => "Visit example dot com.";
        url_www: "www.rust-lang.org" => "w w w dot rust dash lang dot org";
        email: "john.doe@example.com" => "john dot doe at example dot com";
        email_end: "Mail me at a@b.org." => "Mail me at a at b dot org.";
        file_txt: "file.txt" => "file dot t x t";
        file_rs: "open main.rs now" => "open main dot r s now";
        domain: "example.com" => "example dot com";
        domain_path: "example.com/about" => "example dot com slash about";
        domain_end: "Go to example.com. Then wait." => "Go to example dot com. Then wait.";
        dotted_name: "Node.js" => "Node dot j s";
    }

    // ---- markdown and untouched prose --------------------------------------------------------

    cases! {
        md_bold: "**Bold** text" => "Bold text";
        md_italic: "*italic* text" => "italic text";
        md_underscore: "_under_ text" => "under text";
        md_heading: "# Chapter One" => "Chapter One";
        md_heading_deep: "### The End" => "The End";
        md_bullet: "- first item" => "first item";
        md_numbered: "1. Go north.\n2. Go east." => "Go north.\nGo east.";
        md_link: "[the docs](https://x.org)" => "the docs";
        md_code: "`cargo` runs" => "cargo runs";
        md_snake_case_kept: "snake_case_name" => "snake case name";
        md_math_star: "2*3*4" => "two times three times four";
        prose_unchanged: "The dragon's lair was dark—very dark." => "The dragon's lair was dark—very dark.";
        prose_quotes: "“Hello,” she said. ‘Hi.’" => "“Hello,” she said. ‘Hi.’";
        prose_contractions: "I can't, won't, shouldn't." => "I can't, won't, shouldn't.";
        prose_question: "Where? Here!" => "Where? Here!";
        prose_interrobang: "Really?!" => "Really?!";
        prose_colon: "Note: this." => "Note: this.";
        prose_ellipsis: "Wait... what?" => "Wait… what?";
        prose_ellipsis_char: "Wait… what?" => "Wait… what?";
        prose_capitals: "The NATO ALLIANCE met." => "The NATO ALLIANCE met.";
        prose_empty: "" => "";
        prose_newlines: "One.\n\nTwo." => "One.\n\nTwo.";
        prose_dot_space_lower: "end. and more" => "end. and more";
    }

    // ---- sentence_end ------------------------------------------------------------------------

    ends! {
        se_plain_end: "He left. Then", 7 => Some(true);
        se_plain_lowercase_next: "blah blah. blah blah", 9 => Some(true);
        se_plain_space_only: "He left. ", 7 => Some(true);
        se_last_char: "He left.", 7 => None;
        se_closer_last: "He said \"hi.\"", 11 => None;
        se_closer_then_space: "He said \"hi.\" Then", 11 => Some(true);
        se_decimal: "2.8 miles", 1 => Some(false);
        se_decimal_pending: "I walked 2.", 10 => None;
        se_leading_dot_decimal: "costs .5 now", 6 => Some(false);
        se_dr_title: "with Dr. Smith ", 7 => Some(false);
        se_dr_pending_word: "with Dr. Smi", 7 => None;
        se_dr_pending_space: "with Dr. ", 7 => None;
        se_mr_immediate: "Mr. ", 2 => Some(false);
        se_eg: "e.g. Paris", 3 => Some(false);
        se_eg_inner: "e.g. Paris", 1 => Some(false);
        se_us_inner: "U.S. Army", 1 => Some(false);
        se_us_name_next: "U.S. Army ", 3 => Some(false);
        se_us_starter_next: "the U.S. The end", 7 => Some(true);
        se_etc_lower: "etc. and", 3 => Some(false);
        se_etc_starter: "etc. Then ", 3 => Some(true);
        se_etc_comma: "etc., and", 3 => Some(false);
        se_etc_pending: "etc. Th", 3 => None;
        se_initial: "J. R. R. Tolkien", 1 => Some(false);
        se_initial_last: "J. R. R. Tolkien ", 7 => Some(false);
        se_no_number: "No. 9", 2 => Some(false);
        se_no_word: "No. Never", 2 => Some(true);
        se_st_saint: "at St. Mary's ", 5 => Some(false);
        se_st_street_end: "Baker St. Then ", 8 => Some(true);
        se_unit_lower: "2 tsp. salt", 5 => Some(false);
        se_unit_starter: "2 tsp. Then ", 5 => Some(true);
        se_file: "file.txt", 4 => Some(false);
        se_pm: "at 5 p.m. we", 8 => Some(false);
        se_pm_starter: "at 5 p.m. We ", 8 => Some(true);
        se_list_marker: "1. Go north", 1 => Some(false);
        se_number_end: "I have 2. Then", 8 => Some(true);
        se_question: "Why? Because", 3 => Some(true);
        se_question_lower: "\"Why?\" she asked", 4 => Some(false);
        se_question_pending: "Why?", 3 => None;
        se_question_space_pending: "Why? ", 3 => None;
        se_interrobang_first: "What?! No", 4 => Some(false);
        se_interrobang_last: "What?! No", 5 => Some(true);
        se_exclaim: "Stop! Now", 4 => Some(true);
        se_exclaim_glued: "Yahoo!Mail", 5 => Some(false);
        se_unicode_interrobang: "What‽ No", 4 => Some(true);
        se_ellipsis_upper: "Wait... Then", 6 => Some(true);
        se_ellipsis_inner: "Wait... Then", 4 => Some(false);
        se_ellipsis_lower: "Wait... then", 6 => Some(false);
        se_ellipsis_char_upper: "Wait… Then", 4 => Some(true);
        se_ellipsis_char_lower: "Wait… then", 4 => Some(false);
        se_ellipsis_char_pending: "Wait…", 4 => None;
        se_not_terminator: "Hello, world", 5 => Some(false);
        se_out_of_range: "Hi.", 10 => Some(false);
        se_not_char_boundary: "é.", 1 => Some(false);
        se_comma_after: "end., more", 3 => Some(false);
    }

    // ---- streaming and agreement -------------------------------------------------------------

    /// Every terminator decision on a prefix that is `Some` matches the decision on the full text.
    fn assert_stream_consistent(text: &str) {
        let full: Vec<(usize, bool)> = text
            .char_indices()
            .filter(|(_, c)| matches!(c, '.' | '!' | '?' | '‽' | '…'))
            .map(|(i, c)| {
                let rest = &text[i + c.len_utf8()..];
                let end = match c {
                    '.' => classify_dot(text, i, true).map(|d| d.ends),
                    '…' => ellipsis_ends(rest, true),
                    _ => mark_ends(rest, true),
                };
                (i, end.expect("complete text decides"))
            })
            .collect();
        let mut cuts: Vec<usize> = text.char_indices().map(|(i, _)| i).skip(1).collect();
        cuts.push(text.len());
        for cut in cuts {
            let prefix = &text[..cut];
            for &(i, end) in full.iter().filter(|(i, _)| *i < cut) {
                if let Some(got) = sentence_end(prefix, i) {
                    assert_eq!(got, end, "prefix {prefix:?} at {i} disagrees with the full text");
                }
            }
        }
    }

    #[test]
    fn stream_regression_sentences() {
        for text in SAMPLES {
            assert_stream_consistent(text);
        }
    }

    #[test]
    fn stream_decimal_and_title_never_true() {
        assert_stream_consistent("I walked 2.8 miles with Dr. Smith beside me. Then we rested.");
        assert_stream_consistent("Pay $3.50 at 4:45 p.m. on Jan. 5, e.g. at St. Mary's, U.S.A. Then go.");
    }

    /// Splits streamed pieces into chunks the way the engine's chunker does.
    fn chunk(pieces: &[&str]) -> Vec<String> {
        let mut chunks = Vec::new();
        let mut buf = String::new();
        let mut scanned = 0;
        for piece in pieces {
            buf.push_str(piece);
            let mut i = scanned;
            while i < buf.len() {
                let c = buf[i..].chars().next().unwrap();
                if matches!(c, '.' | '!' | '?' | '‽' | '…') {
                    match sentence_end(&buf, i) {
                        None => break,
                        Some(true) => {
                            let end = i + c.len_utf8();
                            chunks.push(buf[..end].trim().to_string());
                            buf = buf[end..].to_string();
                            i = 0;
                            continue;
                        }
                        Some(false) => {}
                    }
                }
                i += c.len_utf8();
            }
            scanned = i;
        }
        if !buf.trim().is_empty() {
            chunks.push(buf.trim().to_string());
        }
        chunks
    }

    #[test]
    fn stream_chunker_case() {
        let pieces = [
            "After the long and winding road through the hills, I walked 2",
            ".",
            "8 miles",
            " with Dr",
            ". Smith beside me. Then",
            " we rested.",
        ];
        let chunks = chunk(&pieces);
        assert_eq!(chunks.len(), 2, "{chunks:?}");
        assert!(chunks[0].ends_with("beside me."), "{chunks:?}");
        assert_eq!(chunks[1], "Then we rested.");
    }

    #[test]
    fn stream_char_by_char_chunks_match_whole() {
        for text in SAMPLES {
            let chars: Vec<String> = text.chars().map(String::from).collect();
            let pieces: Vec<&str> = chars.iter().map(String::as_str).collect();
            assert_eq!(chunk(&pieces), chunk(&[text]), "text: {text:?}");
        }
    }

    const SAMPLES: &[&str] = &[
        "Dr. Smith paid $3.50 for the map on 12/03/2026 at 4:45 p.m.",
        "The tower is 1,240 feet tall, roughly 378 m.",
        "In 1066, about 7,000 soldiers crossed the channel.",
        "The NATO briefing lasted 2.5 hours; the CIA report was 47 pages.",
        "Chapter IV begins on page 112, after the 3rd interlude.",
        "Turn left at St. Mary's, then walk 200 yards to No. 9 Baker St.",
        "It costs €1,299.99, or about 15% more than last year's model.",
        "Mix 2 tsp. salt with 1/2 cup of water at 70°F.",
        "I walked 2.8 miles.",
        "J. R. R. Tolkien lived in the U.S.A. and the U.K. for years. Then he left.",
        "Visit example.com or mail john.doe@example.com. It is free.",
        "Wait... what? Really?! \"Help!\" she cried. The end… Or is it?",
        "Apples, pears, etc. Then Mulholland Dr. We met at 5 p.m. John left.",
        "Henry VIII ruled England. Version 1.2.3 shipped on 2026-03-12. Then 15-20% left.",
        "- First item.\n- Second item.\n1. Go north.\n2. Go east.",
        "**Bold claim.** _Quiet aside._ # Heading",
        "blah blah. blah blah. Mr. and Mrs. Smith arrived. e.g. Paris, i.e. France.",
    ];

    // ---- invariants --------------------------------------------------------------------------

    /// Deterministic pseudo-random strings mixing digits, symbols, punctuation and multi-byte text.
    fn garbage(count: usize) -> Vec<String> {
        const ATOMS: &[&str] = &[
            "0", "1", "9", "12", "1,000", "3.14", ".", "..", "...", "…", ",", "$", "€", "£", "¥", "%", "‰",
            "/", "-", "−", "–", "—", ":", ";", "!", "?", "‽", "'", "’", "\"", "“", "(", ")", "[", "]", "*",
            "_", "#", "@", "&", "+", "=", "<", ">", "~", "^", "°", "²", "³", "½", "¾", "™", "©", "§", " ",
            "  ", "\n", "\t", "a", "A", "I", "IV", "Dr", "St", "No", "e.g", "U.S", "p.m", "km", "in", "m",
            "s", "tsp", "Jan", "March", "Mon", "BC", "x", "Henry", "Chapter", "the", "The", "Then", "😀",
            "日本語", "é", "ß", "Ω", "μ", "ﬁ", "\u{301}", "\u{a0}", "\u{200b}", "http://", "www.", "com",
            ".com", "@x", "1st", "90s", "'90s", "4:45", "12/03", "2026-03-12", "5'10\"", "$1.5", "bn",
        ];
        let mut state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        (0..count)
            .map(|_| {
                let len = (next() % 24) as usize;
                (0..len).map(|_| ATOMS[(next() % ATOMS.len() as u64) as usize]).collect()
            })
            .collect()
    }

    fn corpus() -> Vec<String> {
        let mut v: Vec<String> = SAMPLES.iter().map(|s| s.to_string()).collect();
        v.extend(garbage(3000));
        v.extend(["", " ", ".", "..", "…", "?", "!", "$", "%", "1", "-", "−", "1.", ".1", "😀", "日本語。"].map(String::from));
        v
    }

    #[test]
    fn invariant_never_panics() {
        for text in corpus() {
            let _ = normalize(&text);
        }
    }

    #[test]
    fn invariant_sentence_end_never_panics() {
        for text in corpus() {
            for i in 0..=text.len() + 1 {
                let _ = sentence_end(&text, i);
                if text.is_char_boundary(i.min(text.len())) {
                    let _ = sentence_end(&text[..i.min(text.len())], i.saturating_sub(1));
                }
            }
        }
    }

    #[test]
    fn invariant_no_ascii_digits() {
        for text in corpus() {
            let out = normalize(&text);
            assert!(!out.bytes().any(|b| b.is_ascii_digit()), "digits left in {out:?} from {text:?}");
        }
    }

    #[test]
    fn invariant_every_dot_ends_a_sentence() {
        for text in corpus() {
            let out = normalize(&text);
            for (i, _) in out.match_indices('.') {
                assert!(
                    classify_dot(&out, i, true).is_some_and(|d| d.ends),
                    "dot at {i} of {out:?} (from {text:?}) does not end a sentence"
                );
            }
        }
    }

    #[test]
    fn invariant_sentence_ends_survive() {
        // A `.` that ends a sentence in the input is still a `.` in the output, and no other is.
        for text in SAMPLES {
            let prepared = prepare(text);
            let ends = prepared
                .match_indices('.')
                .filter(|&(i, _)| classify_dot(&prepared, i, true).is_some_and(|d| d.ends))
                .count();
            let out = normalize(text);
            assert_eq!(out.matches('.').count(), ends, "{text:?} -> {out:?}");
        }
    }

    #[test]
    fn invariant_idempotent() {
        for text in SAMPLES {
            let once = normalize(text);
            assert_eq!(normalize(&once), once, "from {text:?}");
        }
    }

    // ---- number word helpers -----------------------------------------------------------------

    #[test]
    fn words_cardinal_scales() {
        assert_eq!(cardinal(0), "zero");
        assert_eq!(cardinal(1_000_001), "one million one");
        assert_eq!(cardinal(999_999), "nine hundred ninety-nine thousand nine hundred ninety-nine");
        assert_eq!(cardinal(u64::MAX).split(' ').next(), Some("eighteen"));
    }

    #[test]
    fn words_ordinals() {
        let cases = [(11, "eleventh"), (13, "thirteenth"), (30, "thirtieth"), (101, "one hundred first"), (1000, "one thousandth")];
        for (n, w) in cases {
            assert_eq!(ordinal(n), w);
        }
    }

    #[test]
    fn words_years() {
        let cases = [(1066, "ten sixty-six"), (1800, "eighteen hundred"), (2010, "twenty ten"), (1001, "ten oh one"), (999, "nine hundred ninety-nine")];
        for (n, w) in cases {
            assert_eq!(year_words(n), w);
        }
    }

    #[test]
    fn words_roman_values() {
        assert_eq!(roman_value("XIV"), Some(14));
        assert_eq!(roman_value("MCMXC"), Some(1990));
        assert_eq!(roman_value("IIII"), None);
        assert_eq!(roman_value("IC"), None);
        assert_eq!(roman_value("MIX"), Some(1009));
    }
}
