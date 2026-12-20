//! Typed blob references.
//!
//! A blob is a typed handle to non-text content (an image, pdf, …). `open` reads the bytes
//! eagerly and stores them inline (base64) in [`Ref::data`], so the blob is self-contained: its
//! `uri` is then only an origin label, and using or saving it never re-reads the source. This is
//! also the first concrete step of moving the runtime value off raw `serde_json::Value`: logic
//! works with the typed [`Ref`] struct and the reserved-key object form is only the serialization
//! boundary.
//!
//! Encoding inside a `Value`: `{"__ref__": {"uri": "...", "mime": "...", "data": "<base64>"}}`. The
//! `mime` field is optional and is only an *override* — a missing `mime` is inferred from the
//! extension (local) or the server `Content-Type` (remote). A stored `mime` lets us route a value
//! (text vs image) and the analyzer validate it *without* decoding the bytes, and lets a program
//! force a type.

use serde_json::{Map, Value};

/// Reserved object key that tags a blob reference.
pub const REF_KEY: &str = "__ref__";

/// A lazy reference to external content (local path or URL).
#[derive(Clone, Debug, PartialEq)]
pub struct Ref {
    pub uri: String,
    /// Optional MIME override. `None` means "infer from the uri / Content-Type".
    pub mime: Option<String>,
    /// Optional display size from an interpolation modifier (`{img@50%}`). This is a *site*
    /// property, not part of the stored value — it is only attached to the transient blob a
    /// display command consumes, and a blob produced by `open` never carries one.
    pub width: Option<String>,
    /// The content's bytes, base64-encoded. `open` loads these eagerly so the blob is
    /// self-contained: its `uri` is then only an origin label, and using or saving the blob no
    /// longer touches the file system or network — a moved/deleted source can't make it fail. The
    /// bytes ride along in save state. `None` only for a blob built without reading its source.
    pub data: Option<String>,
}

/// Coarse content class that decides where a value may be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MimeClass {
    /// Behaves like text; `open` returns these as plain strings, not blobs.
    Text,
    /// An image; usable in a `chat` message or an image-capable display command.
    Image,
    /// Any other binary payload (pdf, audio, …); blob-only, not text-embeddable.
    Other,
}

impl Ref {
    pub fn new(uri: impl Into<String>, mime: Option<String>) -> Self {
        Ref { uri: uri.into(), mime, width: None, data: None }
    }

    /// A blob carrying its content inline (base64): `open`'s eager form.
    pub fn embedded(uri: impl Into<String>, mime: Option<String>, data: String) -> Self {
        Ref { uri: uri.into(), mime, width: None, data: Some(data) }
    }

    /// Encode to the reserved-key object form held inside the inserts / save state.
    pub fn to_value(&self) -> Value {
        let mut inner = Map::new();
        inner.insert("uri".to_string(), Value::String(self.uri.clone()));
        if let Some(mime) = &self.mime {
            inner.insert("mime".to_string(), Value::String(mime.clone()));
        }
        if let Some(width) = &self.width {
            inner.insert("width".to_string(), Value::String(width.clone()));
        }
        if let Some(data) = &self.data {
            inner.insert("data".to_string(), Value::String(data.clone()));
        }
        let mut outer = Map::new();
        outer.insert(REF_KEY.to_string(), Value::Object(inner));
        Value::Object(outer)
    }

    /// Decode from a `Value`, returning `None` if it is not a blob reference.
    pub fn from_value(value: &Value) -> Option<Ref> {
        let obj = value.as_object()?;
        // A blob object holds exactly the reserved key, so it can never be confused with a
        // task object (those carry `cmd`) or any user-built structure.
        if obj.len() != 1 {
            return None;
        }
        let inner = obj.get(REF_KEY)?.as_object()?;
        let uri = inner.get("uri")?.as_str()?.to_string();
        let mime = inner.get("mime").and_then(Value::as_str).map(str::to_string);
        let width = inner.get("width").and_then(Value::as_str).map(str::to_string);
        let data = inner.get("data").and_then(Value::as_str).map(str::to_string);
        Some(Ref { uri, mime, width, data })
    }

    /// The MIME type to use: the explicit override if set, else inferred from the uri.
    pub fn effective_mime(&self) -> Option<String> {
        self.mime
            .clone()
            .or_else(|| infer_mime_from_uri(&self.uri))
    }

    /// The content class, used for routing and validation. Unknown types are `Other`.
    pub fn class(&self) -> MimeClass {
        match self.effective_mime() {
            Some(m) => classify_mime(&m),
            None => MimeClass::Other,
        }
    }

    /// Whether this blob is audio — what `speak` can play. Audio is `Other`-class (blob-only),
    /// so the mime type is the only thing that tells it apart from a pdf.
    pub fn is_audio(&self) -> bool {
        self.effective_mime()
            .is_some_and(|m| m.trim().to_ascii_lowercase().starts_with("audio/"))
    }

    pub fn is_remote(&self) -> bool {
        is_remote_uri(&self.uri)
    }
}

/// Whether a `Value` is a blob reference.
pub fn is_ref(value: &Value) -> bool {
    Ref::from_value(value).is_some()
}

pub fn is_remote_uri(uri: &str) -> bool {
    let u = uri.trim_start();
    u.starts_with("http://") || u.starts_with("https://")
}

/// Guess a MIME type from a uri/path extension. `None` when the extension is unknown or
/// absent (e.g. a query-string URL), in which case the type must come from elsewhere.
pub fn infer_mime_from_uri(uri: &str) -> Option<String> {
    // Strip any query/fragment before looking at the extension.
    let path = uri.split(['?', '#']).next().unwrap_or(uri);
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        // text-class
        "txt" | "text" | "log" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "yaml" | "yml" => "text/yaml",
        "toml" => "text/toml",
        "ie" | "rs" | "py" | "js" | "ts" | "c" | "h" | "cpp" | "hpp" | "go" | "sh" | "rb"
        | "java" | "lua" | "sql" | "ini" | "cfg" | "conf" => "text/plain",
        // images
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "tiff" | "tif" => "image/tiff",
        "svg" => "image/svg+xml",
        // other binary
        "pdf" => "application/pdf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        _ => return None,
    };
    Some(mime.to_string())
}

/// Whether a head-of-file byte sample looks binary rather than textual. A NUL byte is the classic,
/// reliable signal: text — ASCII or UTF-8 — never contains one, while images, executables, and the
/// like carry them early. Full UTF-8 validity is confirmed separately by actually decoding the file,
/// so this only has to reject the obviously-binary case cheaply (from the head, keeping blobs lazy).
pub fn head_looks_binary(head: &[u8]) -> bool {
    head.contains(&0)
}

/// Detect a concrete MIME type from a file's leading bytes (magic numbers), independent of its name
/// or extension. Returns `None` when no known binary signature matches — which includes all plain
/// text, since text is identified by decoding it as UTF-8, not by a signature. This is the reliable
/// way to tell what a file actually *is*: an HTML page saved as `foo.png` has no PNG signature, so
/// it is never mistaken for an image.
pub fn sniff_mime(bytes: &[u8]) -> Option<String> {
    let b = bytes;
    let mime = if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        "image/png"
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        "image/gif"
    } else if b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WEBP" {
        "image/webp"
    } else if b.len() >= 12 && b.starts_with(b"RIFF") && &b[8..12] == b"WAVE" {
        "audio/wav"
    } else if b.starts_with(&[0x49, 0x49, 0x2A, 0x00]) || b.starts_with(&[0x4D, 0x4D, 0x00, 0x2A]) {
        "image/tiff"
    } else if b.starts_with(b"BM") && b.len() >= 10 && b[6..10] == [0, 0, 0, 0] {
        // "BM" alone is too weak (it is also the start of plenty of text); require the 4 reserved
        // header bytes to be zero, as they are in a real BMP, so we don't misread prose as an image.
        "image/bmp"
    } else if b.starts_with(b"%PDF-") {
        "application/pdf"
    } else if b.starts_with(b"OggS") {
        "audio/ogg"
    } else if b.starts_with(b"ID3") || (b.len() >= 2 && b[0] == 0xFF && b[1] & 0xE0 == 0xE0) {
        // ID3-tagged or a raw MPEG-audio frame sync (11 set bits).
        "audio/mpeg"
    } else if b.len() >= 8 && &b[4..8] == b"ftyp" {
        "video/mp4"
    } else if b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        // EBML header — Matroska / WebM.
        "video/webm"
    } else {
        return None;
    };
    Some(mime.to_string())
}

/// Classify a concrete MIME string into a [`MimeClass`].
pub fn classify_mime(mime: &str) -> MimeClass {
    let m = mime.trim().to_ascii_lowercase();
    if m.starts_with("image/") {
        return MimeClass::Image;
    }
    if m.starts_with("text/") {
        return MimeClass::Text;
    }
    // A few application/* types are really text.
    if matches!(
        m.as_str(),
        "application/json" | "application/xml" | "application/javascript" | "application/x-sh"
    ) {
        return MimeClass::Text;
    }
    MimeClass::Other
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ref_round_trips_through_value() {
        let r = Ref::new("/tmp/a.png", Some("image/png".to_string()));
        let v = r.to_value();
        assert_eq!(v, json!({"__ref__": {"uri": "/tmp/a.png", "mime": "image/png"}}));
        assert_eq!(Ref::from_value(&v), Some(r));
    }

    #[test]
    fn sniff_mime_identifies_by_content_not_name() {
        assert_eq!(
            sniff_mime(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2]),
            Some("image/png".to_string())
        );
        assert_eq!(sniff_mime(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg".to_string()));
        assert_eq!(sniff_mime(b"GIF89a..."), Some("image/gif".to_string()));
        assert_eq!(sniff_mime(b"%PDF-1.7\n"), Some("application/pdf".to_string()));
        let mut webp = b"RIFF\x00\x00\x00\x00WEBP".to_vec();
        webp.push(0);
        assert_eq!(sniff_mime(&webp), Some("image/webp".to_string()));
        // The crash case: an HTML error page that happens to be named `.png` has no image
        // signature, so it is not detected as one (and will be handled as text).
        assert_eq!(sniff_mime(b"<!DOCTYPE html><title>oops</title>"), None);
        // "BM"-leading prose is not a BMP (reserved bytes are not zero).
        assert_eq!(sniff_mime(b"BMW is a car company"), None);
        assert_eq!(sniff_mime(b""), None);
    }

    #[test]
    fn head_looks_binary_keys_on_nul() {
        assert!(!head_looks_binary(b"plain text, no nul"));
        assert!(!head_looks_binary(b""));
        assert!(head_looks_binary(b"PNG\x00\x01"));
    }

    #[test]
    fn ref_without_mime_round_trips() {
        let r = Ref::new("notes.md", None);
        assert_eq!(Ref::from_value(&r.to_value()), Some(r));
    }

    #[test]
    fn plain_values_are_not_refs() {
        assert!(!is_ref(&json!("hello")));
        assert!(!is_ref(&json!(["a", "b"])));
        assert!(!is_ref(&json!({"cmd": "print"})));
        assert!(!is_ref(&json!({"__ref__": {"uri": "x"}, "extra": 1})));
    }

    #[test]
    fn extension_inference_and_class() {
        assert_eq!(Ref::new("a.md", None).class(), MimeClass::Text);
        assert_eq!(Ref::new("a.png", None).class(), MimeClass::Image);
        assert_eq!(Ref::new("a.pdf", None).class(), MimeClass::Other);
        // Override wins over extension.
        assert_eq!(
            Ref::new("a.png", Some("text/plain".to_string())).class(),
            MimeClass::Text
        );
        // No extension, no override -> Other (must be resolved elsewhere).
        assert_eq!(Ref::new("https://x/img?id=5", None).class(), MimeClass::Other);
    }

    #[test]
    fn remote_detection() {
        assert!(Ref::new("https://x/y.png", None).is_remote());
        assert!(!Ref::new("/tmp/y.png", None).is_remote());
    }
}
