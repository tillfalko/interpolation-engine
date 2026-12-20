//! Rendering image blobs to the terminal via the kitty graphics protocol.
//!
//! Supported terminals (kitty, ghostty) accept an image as an `APC _G ... ST` escape carrying
//! base64 image data. We transcode any input format to PNG first (so JPEG/WebP/GIF all work)
//! and transmit with `f=100`. On terminals without graphics support, callers fall back to a
//! text placeholder, so output is always legible.

use anyhow::{Result, anyhow};
use base64::Engine;
use std::sync::atomic::{AtomicU32, Ordering};

/// Per-process counter handing out a unique kitty client image id to each rendered image, so the
/// image's bytes can be transmitted once (`a=t,i=<id>`) and then displayed cheaply by id on every
/// redraw (`a=p,i=<id>`) instead of re-sending the whole base64 payload each time.
static NEXT_IMAGE_ID: AtomicU32 = AtomicU32::new(1);

/// Assumed cell width in pixels when the terminal does not report its cell size, used only to bound
/// a downscale so a raw-pixel payload stays reasonable.
const DEFAULT_CELL_W: u32 = 10;

/// Hard cap on transmitted pixel width when neither the cell size nor the column count is known.
const FALLBACK_MAX_WIDTH: u32 = 1280;

fn next_image_id() -> u32 {
    NEXT_IMAGE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Whether the current terminal advertises kitty-graphics support. Detection is env-based
/// (no runtime query), which is enough for kitty and ghostty.
pub fn supports_graphics() -> bool {
    if std::env::var("KITTY_WINDOW_ID").is_ok() {
        return true;
    }
    if let Ok(tp) = std::env::var("TERM_PROGRAM") {
        let tp = tp.to_ascii_lowercase();
        if tp == "ghostty" || tp == "kitty" {
            return true;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
        if term.contains("kitty") || term.contains("ghostty") {
            return true;
        }
    }
    false
}

/// Terminal width in cells, if queryable.
fn terminal_cols() -> Option<u32> {
    crossterm::terminal::size().ok().map(|(c, _)| c as u32)
}

/// Pixel size of one cell `(width, height)`, derived from the terminal's reported pixel size.
/// `None` when the terminal does not report pixel dimensions.
fn cell_pixel_size() -> Option<(f32, f32)> {
    let ws = crossterm::terminal::window_size().ok()?;
    if ws.width == 0 || ws.height == 0 || ws.columns == 0 || ws.rows == 0 {
        return None;
    }
    Some((
        ws.width as f32 / ws.columns as f32,
        ws.height as f32 / ws.rows as f32,
    ))
}

/// The image's display height in cells for a given column width, from the image aspect ratio and
/// the cell aspect ratio (cells are taller than wide, so a square image spans fewer rows than
/// columns). Falls back to a 1:2 cell ratio when the terminal does not report pixel size.
fn target_rows(cols: u32, img_w_px: u32, img_h_px: u32) -> u32 {
    let cell_ratio = match cell_pixel_size() {
        Some((cw, ch)) => cw / ch,
        None => 0.5,
    };
    let rows = cols as f32 * (img_h_px as f32 / img_w_px as f32) * cell_ratio;
    rows.round().max(1.0) as u32
}

/// The image's display width in cells. `width_spec` honors `"N%"` (percent of terminal width)
/// and a bare `"N"` (explicit column count), both taken at the user's word. With no spec, the
/// default is the image's natural width capped at the terminal width, so it fits horizontally
/// instead of overflowing (see `default_cols`). `None` means "let kitty use the native size" — the
/// cursor can't then be advanced precisely, so inline text-flow falls back to kitty's default.
fn target_cols(img_w_px: u32, width_spec: Option<&str>) -> Option<u32> {
    if let Some(spec) = width_spec {
        let s = spec.trim();
        if let Some(pct) = s.strip_suffix('%') {
            let p: f32 = pct.trim().parse().ok()?;
            let cols = terminal_cols()? as f32 * (p / 100.0);
            return Some(cols.round().max(1.0) as u32);
        }
        return s.parse::<u32>().ok().map(|n| n.max(1));
    }
    let (cell_w, _) = cell_pixel_size()?;
    Some(default_cols(img_w_px, cell_w, terminal_cols()))
}

/// The default on-screen width in cells: the image's natural width (its pixel width divided by the
/// cell pixel width), capped at the terminal width so a large image fits horizontally rather than
/// spilling past the right edge. A small image keeps its natural size. Aspect ratio is preserved
/// because the row count is derived from whatever width this returns.
fn default_cols(img_w_px: u32, cell_w: f32, term_cols: Option<u32>) -> u32 {
    let natural = (img_w_px as f32 / cell_w).round().max(1.0) as u32;
    match term_cols {
        Some(max) if max > 0 => natural.min(max),
        _ => natural,
    }
}

/// The kitty image placeholder character (Supplementary PUA-B). A run of these cells, tagged with
/// the image id (via foreground colour) and per-cell row/column diacritics, tells the terminal to
/// paint the corresponding part of a virtual image placement there. Because the image then lives in
/// the text grid, the terminal scrolls and redraws it natively — no re-transmit, no vanishing.
const PLACEHOLDER: char = '\u{10EEEE}';

/// kitty's `rowcolumn_diacritics`: the combining mark at index `n` encodes the number `n` for a
/// placeholder cell's row (or column). Order is significant and defined by the protocol — do not
/// sort or dedupe. We only ever index rows `0..rows`, so this covers any image taller than a
/// terminal will ever be; columns use auto-increment and need only index 0.
const DIACRITICS: &[u32] = &[
    0x0305, 0x030D, 0x030E, 0x0310, 0x0312, 0x033D, 0x033E, 0x033F, 0x0346, 0x034A, 0x034B, 0x034C,
    0x0350, 0x0351, 0x0352, 0x0357, 0x035B, 0x0363, 0x0364, 0x0365, 0x0366, 0x0367, 0x0368, 0x0369,
    0x036A, 0x036B, 0x036C, 0x036D, 0x036E, 0x036F, 0x0483, 0x0484, 0x0485, 0x0486, 0x0487, 0x0592,
    0x0593, 0x0594, 0x0595, 0x0597, 0x0598, 0x0599, 0x059C, 0x059D, 0x059E, 0x059F, 0x05A0, 0x05A1,
    0x05A8, 0x05A9, 0x05AB, 0x05AC, 0x05AF, 0x05C4, 0x0610, 0x0611, 0x0612, 0x0613, 0x0614, 0x0615,
    0x0616, 0x0617, 0x0657, 0x0658, 0x0659, 0x065A, 0x065B, 0x065D, 0x065E, 0x06D6, 0x06D7, 0x06D8,
    0x06D9, 0x06DA, 0x06DB, 0x06DC, 0x06DF, 0x06E0, 0x06E1, 0x06E2, 0x06E4, 0x06E7, 0x06E8, 0x06EB,
    0x06EC, 0x0730, 0x0732, 0x0733, 0x0735, 0x0736, 0x073A, 0x073D, 0x073F, 0x0740, 0x0741, 0x0743,
    0x0745, 0x0747, 0x0749, 0x074A, 0x07EB, 0x07EC, 0x07ED, 0x07EE, 0x07EF, 0x07F0, 0x07F1, 0x07F3,
    0x0816, 0x0817, 0x0818, 0x0819, 0x081B, 0x081C, 0x081D, 0x081E, 0x081F, 0x0820, 0x0821, 0x0822,
    0x0823, 0x0825, 0x0826, 0x0827, 0x0829, 0x082A, 0x082B, 0x082C, 0x082D, 0x0951, 0x0953, 0x0954,
    0x0F82, 0x0F83, 0x0F86, 0x0F87, 0x135D, 0x135E, 0x135F, 0x17DD, 0x193A, 0x1A17, 0x1A75, 0x1A76,
    0x1A77, 0x1A78, 0x1A79, 0x1A7A, 0x1A7B, 0x1A7C, 0x1B6B, 0x1B6D, 0x1B6E, 0x1B6F, 0x1B70, 0x1B71,
    0x1B72, 0x1B73, 0x1CD0, 0x1CD1, 0x1CD2, 0x1CDA, 0x1CDB, 0x1CE0, 0x1DC0, 0x1DC1, 0x1DC3, 0x1DC4,
    0x1DC5, 0x1DC6, 0x1DC7, 0x1DC8, 0x1DC9, 0x1DCB, 0x1DCC, 0x1DD1, 0x1DD2, 0x1DD3, 0x1DD4, 0x1DD5,
    0x1DD6, 0x1DD7, 0x1DD8, 0x1DD9, 0x1DDA, 0x1DDB, 0x1DDC, 0x1DDD, 0x1DDE, 0x1DDF, 0x1DE0, 0x1DE1,
    0x1DE2, 0x1DE3, 0x1DE4, 0x1DE5, 0x1DE6, 0x1DE7, 0x1DE8, 0x1DE9, 0x1DEA, 0x1DEB, 0x1DEC, 0x1DED,
    0x1DEE, 0x1DEF, 0x1DF0, 0x1DF1, 0x1DF2, 0x1DF3, 0x1DF4, 0x1DF5, 0x20D0, 0x20D1, 0x20D4, 0x20D5,
    0x20D6, 0x20D7, 0x20DB, 0x20DC, 0x20E1, 0x20E7, 0x20E9, 0x20F0, 0x2CEF, 0x2CF0, 0x2CF1, 0x2DE0,
    0x2DE1, 0x2DE2, 0x2DE3, 0x2DE4, 0x2DE5, 0x2DE6, 0x2DE7, 0x2DE8, 0x2DE9, 0x2DEA, 0x2DEB, 0x2DEC,
    0x2DED, 0x2DEE, 0x2DEF, 0x2DF0, 0x2DF1, 0x2DF2, 0x2DF3, 0x2DF4, 0x2DF5, 0x2DF6, 0x2DF7, 0x2DF8,
    0x2DF9, 0x2DFA, 0x2DFB, 0x2DFC, 0x2DFD, 0x2DFE, 0x2DFF,
];

fn diacritic(n: usize) -> char {
    char::from_u32(DIACRITICS[n.min(DIACRITICS.len() - 1)]).unwrap_or(PLACEHOLDER)
}

/// The block of placeholder cells that displays virtual image `id` across a `rows`×`cols` cell grid.
/// Each row is one screen line: the foreground colour carries the image id, the first cell names its
/// row and column 0 explicitly, and the remaining cells rely on kitty's column auto-increment. Every
/// line ends in a real newline, so the block reserves exactly `rows` rows of the transcript and the
/// following output flows beneath it. `rows` is clamped to the diacritic table (far beyond any real
/// terminal height).
fn placeholder_block(id: u32, cols: u32, rows: u32) -> String {
    let rows = rows.max(1).min(DIACRITICS.len() as u32);
    let cols = cols.max(1);
    let (r, g, b) = ((id >> 16) & 0xFF, (id >> 8) & 0xFF, id & 0xFF);
    let mut out = String::new();
    for row in 0..rows {
        out.push_str(&format!("\x1b[38;2;{r};{g};{b}m"));
        out.push(PLACEHOLDER);
        out.push(diacritic(row as usize));
        out.push(diacritic(0));
        for _ in 1..cols {
            out.push(PLACEHOLDER);
        }
        // Reset only the foreground so surrounding text colour is undisturbed.
        out.push_str("\x1b[39m\n");
    }
    out
}

/// Build the kitty graphics escape that displays an image given as `raw` pixels (`format` 24 for
/// RGB, 32 for RGBA; `px_w`×`px_h`) as a `cols`×`rows` grid of Unicode placeholder cells.
///
/// The pixels are *transmitted* once under a fresh client id (`a=t,i=<id>`), chunked into the
/// 4096-byte base64 payloads the protocol requires. A *virtual* placement (`a=p,U=1`) then binds
/// that id to a `cols`×`rows` cell box without drawing anything. The image is finally shown by the
/// [`placeholder_block`] written into the transcript text: because those cells live in the text grid,
/// the terminal scrolls and redraws the image natively — the transmit and placement are one-time
/// setup that never needs replaying on scroll, resize, or a menu overlay. The UI layer separates the
/// one-time `\x1b_G` setup from the reflowable placeholder text; a non-interactive sink writes the
/// whole string once, which also works.
fn kitty_image_escape(raw: &[u8], format: u8, px_w: u32, px_h: u32, cols: u32, rows: u32) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let id = next_image_id();
    // Transmit the raw pixels under `id` (a=t), chunked into the protocol's 4096-byte base64
    // payloads. `f=<24|32>` with `s`/`v` means no PNG — the terminal blits the pixels directly,
    // sparing both our encode and its decode (q=2 suppresses the acknowledgement we never read).
    let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    let mut out = String::new();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let payload = std::str::from_utf8(chunk).unwrap_or("");
        if i == 0 {
            out.push_str(&format!(
                "\x1b_Gi={id},a=t,f={format},s={px_w},v={px_h},q=2,m={more};{payload}\x1b\\"
            ));
        } else {
            out.push_str(&format!("\x1b_Gm={more};{payload}\x1b\\"));
        }
    }
    // Virtual placement (U=1): bind the stored image to a cols×rows cell box. It draws nothing on its
    // own — the placeholder cells below reference it by id.
    out.push_str(&format!("\x1b_Ga=p,U=1,i={id},c={cols},r={rows},q=2\x1b\\"));
    out.push_str(&placeholder_block(id, cols, rows));
    out
}

/// Decodes `bytes`, downscales to the on-screen size, and produces the kitty escape that displays it
/// as a grid of Unicode placeholder cells — transmitting *raw* pixels (no PNG) the way fast viewers
/// do, so neither we nor the terminal pay a codec. The image always occupies a whole `rows`×`cols`
/// block that reserves its own vertical space; following output flows beneath it.
pub fn render_image(bytes: &[u8], width_spec: Option<&str>) -> Result<String> {
    let img =
        image::load_from_memory(bytes).map_err(|e| anyhow!("could not decode image: {e}"))?;
    let (img_w, img_h) = (img.width(), img.height());
    // A virtual placement must state its cell size, so always resolve concrete cols/rows: honour an
    // explicit width, else the natural size from the cell dimensions, else a cell-size-agnostic
    // estimate capped at the terminal width.
    let cols = target_cols(img_w, width_spec).unwrap_or_else(|| fallback_cols(img_w));
    let rows = target_rows(cols, img_w, img_h);

    // Ship display-resolution pixels, not the full source. The target width is the on-screen width
    // in pixels when the terminal reports its cell size; otherwise an estimate from the column count
    // (or a hard cap) so a raw payload never balloons. Only ever shrinks — never upscales.
    let target_w = match cell_pixel_size() {
        Some((cell_w, _)) => (cols as f32 * cell_w).round().max(1.0) as u32,
        None => terminal_cols()
            .map(|tc| tc * DEFAULT_CELL_W)
            .unwrap_or(FALLBACK_MAX_WIDTH),
    };
    let display = if img_w > target_w {
        let target_h = (img_h as f32 * (target_w as f32 / img_w as f32)).round().max(1.0) as u32;
        // `thumbnail` preserves aspect ratio with a fast algorithm; ample quality at terminal sizes.
        img.thumbnail(target_w, target_h)
    } else {
        img
    };

    // Raw pixels: RGB when opaque (3 bytes/px), RGBA when the image carries an alpha channel.
    let (px_w, px_h) = (display.width(), display.height());
    let (raw, format) = if display.color().has_alpha() {
        (display.into_rgba8().into_raw(), 32u8)
    } else {
        (display.into_rgb8().into_raw(), 24u8)
    };
    Ok(kitty_image_escape(&raw, format, px_w, px_h, cols, rows))
}

/// On-screen width in cells when the terminal reports no cell pixel size: estimate the natural width
/// with an assumed cell width and cap it at the terminal width so a large image still fits.
fn fallback_cols(img_w_px: u32) -> u32 {
    default_cols(img_w_px, DEFAULT_CELL_W as f32, terminal_cols())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1x1 red pixel as raw RGB — `kitty_image_escape` transmits raw pixels, not an encoded file.
    fn raw_rgb() -> (Vec<u8>, u8, u32, u32) {
        (vec![255, 0, 0], 24, 1, 1)
    }

    /// Pull the `\x1b_Gi=<n>` transmit id out of an escape.
    fn id_of(s: &str) -> u32 {
        let start = s.find("\x1b_Gi=").unwrap() + 5;
        let rest = &s[start..];
        rest[..rest.find(',').unwrap()].parse().unwrap()
    }

    #[test]
    fn escape_transmits_places_virtually_and_tiles_placeholders() {
        let (raw, fmt, w, h) = raw_rgb();
        let esc = kitty_image_escape(&raw, fmt, w, h, 20, 8);
        // Transmit (raw pixels), then a virtual placement carrying the cell geometry.
        assert!(esc.starts_with("\x1b_Gi="));
        assert!(esc.contains(",a=t,f=24,s=1,v=1"));
        assert!(esc.contains(&format!("\x1b_Ga=p,U=1,i={},c=20,r=8,q=2\x1b\\", id_of(&esc))));
        // One transcript line per image row, each reserving vertical space with a real newline.
        assert_eq!(esc.matches('\n').count(), 8, "one newline per image row");
        // 8 rows × 20 cols of placeholder cells.
        assert_eq!(esc.matches(PLACEHOLDER).count(), 8 * 20);
        // The image id rides in the foreground colour of every row (id 1 -> 0;0;1).
        let id = id_of(&esc);
        let (r, g, b) = ((id >> 16) & 0xFF, (id >> 8) & 0xFF, id & 0xFF);
        assert_eq!(esc.matches(&format!("\x1b[38;2;{r};{g};{b}m")).count(), 8);
    }

    #[test]
    fn first_cell_of_each_row_carries_row_and_column_diacritics() {
        let (raw, fmt, w, h) = raw_rgb();
        let esc = kitty_image_escape(&raw, fmt, w, h, 3, 2);
        // Row 0 first cell: placeholder + diacritic(0) + diacritic(0).
        let row0 = format!("{PLACEHOLDER}{}{}", diacritic(0), diacritic(0));
        // Row 1 first cell: placeholder + diacritic(1) + diacritic(0).
        let row1 = format!("{PLACEHOLDER}{}{}", diacritic(1), diacritic(0));
        assert!(esc.contains(&row0));
        assert!(esc.contains(&row1));
    }

    #[test]
    fn each_render_gets_a_distinct_image_id() {
        let (raw, fmt, w, h) = raw_rgb();
        let a = kitty_image_escape(&raw, fmt, w, h, 4, 2);
        let b = kitty_image_escape(&raw, fmt, w, h, 4, 2);
        assert_ne!(id_of(&a), id_of(&b), "ids must be unique so transmits don't collide");
    }

    #[test]
    fn diacritic_table_is_monotonic_and_indexable() {
        // Guards against a transcription slip: the protocol requires distinct marks in a fixed order.
        for w in DIACRITICS.windows(2) {
            assert!(w[0] < w[1], "diacritics must be strictly increasing: {:04X}", w[0]);
        }
        assert_eq!(diacritic(0) as u32, 0x0305);
    }

    #[test]
    fn target_cols_parses_percent_and_explicit() {
        // Bare column count is honored regardless of terminal.
        assert_eq!(target_cols(1000, Some("40")), Some(40));
        // Garbage spec -> None (native).
        assert_eq!(target_cols(1000, Some("huge")), None);
    }

    #[test]
    fn default_cols_caps_at_terminal_width() {
        // 1000px / 10px-per-cell = 100 cells natural.
        // Wider than the terminal -> clamped to fit horizontally.
        assert_eq!(default_cols(1000, 10.0, Some(80)), 80);
        // Fits already -> natural size kept.
        assert_eq!(default_cols(300, 10.0, Some(80)), 30);
        // No terminal width known -> natural size, uncapped.
        assert_eq!(default_cols(1000, 10.0, None), 100);
    }
}
