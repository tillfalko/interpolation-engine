use std::io::{self, Write};
use std::path::Path;

const HISTORY_RS: u8 = 0x1e;

pub fn append_history(path: &Path, text: &str) -> io::Result<()> {
    let mut history = load_history(path);
    promote_history_entry(&mut history, text);
    write_history(path, &history)
}

pub fn load_history(path: &Path) -> Vec<String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    if raw.as_bytes().contains(&HISTORY_RS) {
        let mut history = raw
            .split(HISTORY_RS as char)
            .map(|s| s.trim_matches('\n').to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        dedup_history_keep_latest(&mut history);
        history
    } else {
        let mut history = raw
            .lines()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        dedup_history_keep_latest(&mut history);
        history
    }
}

pub fn promote_history_entry(history: &mut Vec<String>, text: &str) {
    if text.is_empty() {
        return;
    }
    history.retain(|entry| entry != text);
    history.push(text.to_string());
}

fn dedup_history_keep_latest(history: &mut Vec<String>) {
    let mut unique = Vec::with_capacity(history.len());
    for entry in history.iter().rev() {
        if !unique.iter().any(|seen| seen == entry) {
            unique.push(entry.clone());
        }
    }
    unique.reverse();
    *history = unique;
}

fn write_history(path: &Path, history: &[String]) -> io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    for entry in history {
        file.write_all(entry.as_bytes())?;
        file.write_all(b"\n")?;
        file.write_all(&[HISTORY_RS])?;
        file.write_all(b"\n")?;
    }
    Ok(())
}

pub fn find_history_match(
    history: &[String],
    query: &str,
    start_from: Option<usize>,
) -> Option<usize> {
    if history.is_empty() {
        return None;
    }
    let mut idx = start_from.unwrap_or_else(|| history.len().saturating_sub(1));
    loop {
        if history[idx].contains(query) {
            return Some(idx);
        }
        if idx == 0 {
            break;
        }
        idx -= 1;
    }
    None
}

pub fn find_history_match_forward(
    history: &[String],
    query: &str,
    start_from: Option<usize>,
) -> Option<usize> {
    if history.is_empty() {
        return None;
    }
    let mut idx = start_from.unwrap_or(0);
    while idx < history.len() {
        if history[idx].contains(query) {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_history_match_respects_start_index() {
        let history = vec![
            "look".to_string(),
            "open door".to_string(),
            "open chest".to_string(),
        ];
        let found = find_history_match(&history, "open", Some(1));
        assert_eq!(found, Some(1));
    }

    #[test]
    fn find_history_match_forward_respects_start_index() {
        let history = vec![
            "look".to_string(),
            "open door".to_string(),
            "open chest".to_string(),
        ];
        let found = find_history_match_forward(&history, "open", Some(1));
        assert_eq!(found, Some(1));
    }

    #[test]
    fn load_history_supports_record_separator_format() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ie_history_rs_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));
        let raw = format!(
            "first\n{}\nsecond\n{}\n",
            HISTORY_RS as char, HISTORY_RS as char
        );
        std::fs::write(&path, raw).expect("write history file");
        let loaded = load_history(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded, vec!["first".to_string(), "second".to_string()]);
    }

    #[test]
    fn load_history_deduplicates_and_keeps_latest_position() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ie_history_dedup_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));
        let raw = format!(
            "look\n{}\nopen\n{}\nlook\n{}\n",
            HISTORY_RS as char, HISTORY_RS as char, HISTORY_RS as char
        );
        std::fs::write(&path, raw).expect("write history file");
        let loaded = load_history(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded, vec!["open".to_string(), "look".to_string()]);
    }

    #[test]
    fn append_history_promotes_existing_entry() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ie_history_promote_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));
        append_history(&path, "look").expect("append look");
        append_history(&path, "open").expect("append open");
        append_history(&path, "look").expect("promote look");
        let loaded = load_history(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded, vec!["open".to_string(), "look".to_string()]);
    }

    #[test]
    fn load_history_supports_legacy_line_format() {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ie_history_lines_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time")
                .as_nanos()
        ));
        std::fs::write(&path, "look\n\nopen door\n").expect("write history file");
        let loaded = load_history(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded, vec!["look".to_string(), "open door".to_string()]);
    }
}
