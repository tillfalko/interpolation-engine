//! Color parsing for the `print` `color` field. Accepts a `#rgb`/`#rrggbb` hex code or a CSS
//! named color (the web standard set), resolving either to an RGB triple. Both the analyzer (to
//! reject a misspelled literal) and the runtime (to emit the escape) parse through here so they
//! agree on what is a valid color.

/// Parses a color into its RGB components, or `None` if it is neither a valid hex code nor a
/// known name. Names are matched case-insensitively; hex requires a leading `#`.
pub fn parse_color(spec: &str) -> Option<(u8, u8, u8)> {
    let spec = spec.trim();
    if let Some(hex) = spec.strip_prefix('#') {
        return parse_hex(hex);
    }
    named_color(&spec.to_ascii_lowercase())
}

fn parse_hex(hex: &str) -> Option<(u8, u8, u8)> {
    let bytes = hex.as_bytes();
    match bytes.len() {
        // #rgb shorthand: each digit is doubled, so `f` becomes `ff`.
        3 => {
            let d = |i: usize| -> Option<u8> {
                let n = (bytes[i] as char).to_digit(16)? as u8;
                Some(n << 4 | n)
            };
            Some((d(0)?, d(1)?, d(2)?))
        }
        6 => {
            let p = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
            Some((p(0)?, p(2)?, p(4)?))
        }
        _ => None,
    }
}

/// Wraps `text` in an ANSI truecolor foreground escape, resetting afterwards. The terminal
/// already renders other escape sequences (inline images), so SGR color is safe to emit.
pub fn colorize(text: &str, rgb: (u8, u8, u8)) -> String {
    let (r, g, b) = rgb;
    format!("\x1b[38;2;{r};{g};{b}m{text}\x1b[0m")
}

/// The ANSI "reset all attributes" escape. Appended implicitly at the end of every printed string
/// so a trailing style never bleeds into the next one.
pub const RESET: &str = "\x1b[0m";

/// Maps a *style* interpolation key to its ANSI escape, or `None` if `key` is not a style keyword
/// (so the caller treats it as an ordinary insert). A style key is a text attribute (`BOLD`,
/// `UNDERLINE`, …), a named foreground color (`RED`, `CYAN`, …), `RESET`, or an upper-case hex code
/// (`#FFAA00`). Names and hex are UPPER-CASE only, matching the other special keys (`ARG1`,
/// `HH:MM`); a lower-case `red` stays a normal key. Named colors use the 16-color SGR codes so they
/// follow the terminal theme; hex uses truecolor.
pub fn style_ansi(key: &str) -> Option<String> {
    let code: &str = match key {
        "RESET" => "0",
        "BOLD" => "1",
        "DIM" => "2",
        "ITALIC" => "3",
        "UNDERLINE" => "4",
        "BLINK" => "5",
        "REVERSE" => "7",
        "STRIKE" => "9",
        "BLACK" => "30",
        "RED" => "31",
        "GREEN" => "32",
        "YELLOW" => "33",
        "BLUE" => "34",
        "MAGENTA" => "35",
        "CYAN" => "36",
        "WHITE" => "37",
        "GRAY" | "GREY" => "90",
        _ => {
            // Upper-case hex (`#FFAA00` / `#FA0`) -> truecolor foreground. A lower-case letter
            // disqualifies it, so it falls through to an ordinary key lookup.
            let hex = key.strip_prefix('#')?;
            if hex.is_empty() || hex.chars().any(|c| !c.is_ascii_hexdigit() || c.is_ascii_lowercase())
            {
                return None;
            }
            let (r, g, b) = parse_hex(hex)?;
            return Some(format!("\x1b[38;2;{r};{g};{b}m"));
        }
    };
    Some(format!("\x1b[{code}m"))
}

/// Whether `key` names a style (see [`style_ansi`]).
pub fn is_style_key(key: &str) -> bool {
    style_ansi(key).is_some()
}

/// Removes ANSI SGR escape sequences (`ESC [ … m`) from `text` — the form [`style_ansi`] and
/// [`colorize`] emit. Used to drop styling from text bound for the OpenAI API, which has no rich
/// text, while leaving the visible characters intact.
pub fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        // ESC: drop a following `[ … m` CSI sequence; a lone ESC is dropped too.
        let mut lookahead = chars.clone();
        if lookahead.next() == Some('[') {
            for term in lookahead.by_ref() {
                if term == 'm' {
                    break;
                }
            }
            chars = lookahead;
        }
    }
    out
}

/// The CSS named colors (Color Module Level 4), the de-facto standard list for UI work. Includes
/// the `gray`/`grey` spelling pairs and the `aqua`/`cyan`, `fuchsia`/`magenta` synonyms.
fn named_color(name: &str) -> Option<(u8, u8, u8)> {
    let rgb = |c: u32| ((c >> 16) as u8, (c >> 8) as u8, c as u8);
    Some(rgb(match name {
        "aliceblue" => 0xF0F8FF,
        "antiquewhite" => 0xFAEBD7,
        "aqua" | "cyan" => 0x00FFFF,
        "aquamarine" => 0x7FFFD4,
        "azure" => 0xF0FFFF,
        "beige" => 0xF5F5DC,
        "bisque" => 0xFFE4C4,
        "black" => 0x000000,
        "blanchedalmond" => 0xFFEBCD,
        "blue" => 0x0000FF,
        "blueviolet" => 0x8A2BE2,
        "brown" => 0xA52A2A,
        "burlywood" => 0xDEB887,
        "cadetblue" => 0x5F9EA0,
        "chartreuse" => 0x7FFF00,
        "chocolate" => 0xD2691E,
        "coral" => 0xFF7F50,
        "cornflowerblue" => 0x6495ED,
        "cornsilk" => 0xFFF8DC,
        "crimson" => 0xDC143C,
        "darkblue" => 0x00008B,
        "darkcyan" => 0x008B8B,
        "darkgoldenrod" => 0xB8860B,
        "darkgray" | "darkgrey" => 0xA9A9A9,
        "darkgreen" => 0x006400,
        "darkkhaki" => 0xBDB76B,
        "darkmagenta" => 0x8B008B,
        "darkolivegreen" => 0x556B2F,
        "darkorange" => 0xFF8C00,
        "darkorchid" => 0x9932CC,
        "darkred" => 0x8B0000,
        "darksalmon" => 0xE9967A,
        "darkseagreen" => 0x8FBC8F,
        "darkslateblue" => 0x483D8B,
        "darkslategray" | "darkslategrey" => 0x2F4F4F,
        "darkturquoise" => 0x00CED1,
        "darkviolet" => 0x9400D3,
        "deeppink" => 0xFF1493,
        "deepskyblue" => 0x00BFFF,
        "dimgray" | "dimgrey" => 0x696969,
        "dodgerblue" => 0x1E90FF,
        "firebrick" => 0xB22222,
        "floralwhite" => 0xFFFAF0,
        "forestgreen" => 0x228B22,
        "fuchsia" | "magenta" => 0xFF00FF,
        "gainsboro" => 0xDCDCDC,
        "ghostwhite" => 0xF8F8FF,
        "gold" => 0xFFD700,
        "goldenrod" => 0xDAA520,
        "gray" | "grey" => 0x808080,
        "green" => 0x008000,
        "greenyellow" => 0xADFF2F,
        "honeydew" => 0xF0FFF0,
        "hotpink" => 0xFF69B4,
        "indianred" => 0xCD5C5C,
        "indigo" => 0x4B0082,
        "ivory" => 0xFFFFF0,
        "khaki" => 0xF0E68C,
        "lavender" => 0xE6E6FA,
        "lavenderblush" => 0xFFF0F5,
        "lawngreen" => 0x7CFC00,
        "lemonchiffon" => 0xFFFACD,
        "lightblue" => 0xADD8E6,
        "lightcoral" => 0xF08080,
        "lightcyan" => 0xE0FFFF,
        "lightgoldenrodyellow" => 0xFAFAD2,
        "lightgray" | "lightgrey" => 0xD3D3D3,
        "lightgreen" => 0x90EE90,
        "lightpink" => 0xFFB6C1,
        "lightsalmon" => 0xFFA07A,
        "lightseagreen" => 0x20B2AA,
        "lightskyblue" => 0x87CEFA,
        "lightslategray" | "lightslategrey" => 0x778899,
        "lightsteelblue" => 0xB0C4DE,
        "lightyellow" => 0xFFFFE0,
        "lime" => 0x00FF00,
        "limegreen" => 0x32CD32,
        "linen" => 0xFAF0E6,
        "maroon" => 0x800000,
        "mediumaquamarine" => 0x66CDAA,
        "mediumblue" => 0x0000CD,
        "mediumorchid" => 0xBA55D3,
        "mediumpurple" => 0x9370DB,
        "mediumseagreen" => 0x3CB371,
        "mediumslateblue" => 0x7B68EE,
        "mediumspringgreen" => 0x00FA9A,
        "mediumturquoise" => 0x48D1CC,
        "mediumvioletred" => 0xC71585,
        "midnightblue" => 0x191970,
        "mintcream" => 0xF5FFFA,
        "mistyrose" => 0xFFE4E1,
        "moccasin" => 0xFFE4B5,
        "navajowhite" => 0xFFDEAD,
        "navy" => 0x000080,
        "oldlace" => 0xFDF5E6,
        "olive" => 0x808000,
        "olivedrab" => 0x6B8E23,
        "orange" => 0xFFA500,
        "orangered" => 0xFF4500,
        "orchid" => 0xDA70D6,
        "palegoldenrod" => 0xEEE8AA,
        "palegreen" => 0x98FB98,
        "paleturquoise" => 0xAFEEEE,
        "palevioletred" => 0xDB7093,
        "papayawhip" => 0xFFEFD5,
        "peachpuff" => 0xFFDAB9,
        "peru" => 0xCD853F,
        "pink" => 0xFFC0CB,
        "plum" => 0xDDA0DD,
        "powderblue" => 0xB0E0E6,
        "purple" => 0x800080,
        "rebeccapurple" => 0x663399,
        "red" => 0xFF0000,
        "rosybrown" => 0xBC8F8F,
        "royalblue" => 0x4169E1,
        "saddlebrown" => 0x8B4513,
        "salmon" => 0xFA8072,
        "sandybrown" => 0xF4A460,
        "seagreen" => 0x2E8B57,
        "seashell" => 0xFFF5EE,
        "sienna" => 0xA0522D,
        "silver" => 0xC0C0C0,
        "skyblue" => 0x87CEEB,
        "slateblue" => 0x6A5ACD,
        "slategray" | "slategrey" => 0x708090,
        "snow" => 0xFFFAFA,
        "springgreen" => 0x00FF7F,
        "steelblue" => 0x4682B4,
        "tan" => 0xD2B48C,
        "teal" => 0x008080,
        "thistle" => 0xD8BFD8,
        "tomato" => 0xFF6347,
        "turquoise" => 0x40E0D0,
        "violet" => 0xEE82EE,
        "wheat" => 0xF5DEB3,
        "white" => 0xFFFFFF,
        "whitesmoke" => 0xF5F5F5,
        "yellow" => 0xFFFF00,
        "yellowgreen" => 0x9ACD32,
        _ => return None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_named_colors_case_insensitively() {
        assert_eq!(parse_color("red"), Some((0xFF, 0x00, 0x00)));
        assert_eq!(parse_color("  RebeccaPurple "), Some((0x66, 0x33, 0x99)));
        assert_eq!(parse_color("grey"), parse_color("gray"));
        assert_eq!(parse_color("cyan"), parse_color("aqua"));
    }

    #[test]
    fn parses_hex_long_and_short() {
        assert_eq!(parse_color("#ff8800"), Some((0xFF, 0x88, 0x00)));
        assert_eq!(parse_color("#f80"), Some((0xFF, 0x88, 0x00)));
    }

    #[test]
    fn rejects_unknown_and_malformed() {
        assert_eq!(parse_color("notacolor"), None);
        assert_eq!(parse_color("#gg0000"), None);
        assert_eq!(parse_color("#ff00"), None);
        assert_eq!(parse_color("ff0000"), None); // hex needs a leading '#'
    }

    #[test]
    fn style_keys_resolve_to_ansi() {
        assert_eq!(style_ansi("RED").as_deref(), Some("\x1b[31m"));
        assert_eq!(style_ansi("BOLD").as_deref(), Some("\x1b[1m"));
        assert_eq!(style_ansi("RESET").as_deref(), Some("\x1b[0m"));
        assert_eq!(style_ansi("UNDERLINE").as_deref(), Some("\x1b[4m"));
        assert_eq!(style_ansi("#FFAA00").as_deref(), Some("\x1b[38;2;255;170;0m"));
        assert_eq!(style_ansi("#FA0").as_deref(), Some("\x1b[38;2;255;170;0m"));
    }

    #[test]
    fn style_keys_are_uppercase_only() {
        // Lower-case names/hex are NOT styles — they stay ordinary keys.
        assert_eq!(style_ansi("red"), None);
        assert_eq!(style_ansi("bold"), None);
        assert_eq!(style_ansi("#ffaa00"), None);
        assert_eq!(style_ansi("#FFaa00"), None); // any lower-case digit disqualifies
        // Non-style upper-case keys are not captured.
        assert_eq!(style_ansi("TOTAL"), None);
        assert_eq!(style_ansi("ARG1"), None);
    }

    #[test]
    fn strip_ansi_removes_sgr_only() {
        assert_eq!(
            strip_ansi("a\x1b[31mb\x1b[0mc\x1b[38;2;1;2;3md"),
            "abcd"
        );
        assert_eq!(strip_ansi("plain text"), "plain text");
    }
}
