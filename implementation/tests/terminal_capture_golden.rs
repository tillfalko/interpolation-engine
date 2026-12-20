use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CaptureGolden {
    frames: Vec<FrameSnapshot>,
    final_screen: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FrameSnapshot {
    rows: usize,
    cols: usize,
    cursor: CursorSnapshot,
    cursor_hidden: bool,
    visible: bool,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CursorSnapshot {
    row: usize,
    col: usize,
}

struct Scenario {
    name: &'static str,
    program: &'static str,
    rows: u16,
    cols: u16,
    duration_s: &'static str,
    capture_interval_ms: u64,
    inputs: &'static [&'static str],
    resizes: &'static [&'static str],
}

#[test]
fn multiline_cursor_trace_matches_reference() {
    assert_scenario_matches(Scenario {
        name: "multiline_cursor",
        program: "tests/terminal_capture/programs/multiline_cursor.ie",
        rows: 12,
        cols: 50,
        duration_s: "2.4",
        capture_interval_ms: 20,
        inputs: &[
            "0.25:line1 I am typing on this line",
            "0.55:\u{1b}[13;2u",
            "0.85:line below",
            "1.15:\u{1b}[1;5A",
            "1.45:X",
            "1.65:Y",
            "1.85:Z",
        ],
        resizes: &[],
    });
}

#[test]
fn reverse_search_trace_matches_reference() {
    assert_scenario_matches(Scenario {
        name: "reverse_search",
        program: "tests/terminal_capture/programs/reverse_search.ie",
        rows: 12,
        cols: 40,
        duration_s: "2.4",
        capture_interval_ms: 20,
        inputs: &[
            "0.25:open door",
            "0.45:\r",
            "0.75:\u{12}",
            "0.95:do",
            "1.15:o",
            "1.35:\r",
            "1.55: please",
        ],
        resizes: &[],
    });
}

#[test]
fn resize_roundtrip_trace_matches_reference() {
    assert_scenario_matches(Scenario {
        name: "resize_roundtrip",
        program: "tests/terminal_capture/programs/resize_roundtrip.ie",
        rows: 12,
        cols: 50,
        duration_s: "2.2",
        capture_interval_ms: 20,
        inputs: &["1.30:quick brown fox"],
        resizes: &["0.50:10x30", "1.00:12x50"],
    });
}

#[test]
fn single_line_cursor_trace_matches_reference() {
    assert_scenario_matches(Scenario {
        name: "single_line_cursor",
        program: "tests/terminal_capture/programs/single_line_cursor.ie",
        rows: 12,
        cols: 50,
        duration_s: "2.6",
        capture_interval_ms: 20,
        inputs: &[
            "0.25:alpha beta gamma",
            "0.55:\u{01}",
            "0.75:\u{1b}[C",
            "0.87:\u{1b}[C",
            "0.99:\u{1b}[C",
            "1.11:\u{1b}[C",
            "1.23:\u{1b}[C",
            "1.35:\u{1b}[C",
            "1.47:\u{1b}[C",
            "1.59:\u{1b}[C",
            "1.71:\u{1b}[C",
            "1.83:\u{1b}[C",
            "1.95:\u{1b}[C",
            "2.07:\u{1b}[C",
        ],
        resizes: &[],
    });
}

fn assert_scenario_matches(scenario: Scenario) {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let terminal_capture = binary_path("terminal_capture", &manifest_dir);
    let engine = binary_path("interpolation-engine", &manifest_dir);
    let program = manifest_dir.join(scenario.program);
    let golden_path = manifest_dir
        .join("tests/terminal_capture/goldens")
        .join(format!("{}.json", scenario.name));
    let out_dir = unique_out_dir(scenario.name);

    let mut command = Command::new(&terminal_capture);
    command
        .arg(&program)
        .arg("--engine")
        .arg(&engine)
        .arg("--rows")
        .arg(scenario.rows.to_string())
        .arg("--cols")
        .arg(scenario.cols.to_string())
        .arg("--duration")
        .arg(scenario.duration_s)
        .arg("--capture-interval-ms")
        .arg(scenario.capture_interval_ms.to_string())
        .arg("--out-dir")
        .arg(&out_dir);
    for input in scenario.inputs {
        command.arg("--input").arg(input);
    }
    for resize in scenario.resizes {
        command.arg("--resize").arg(resize);
    }

    let output = command.output().expect("failed to run terminal_capture");
    if !output.status.success() {
        panic!(
            "terminal_capture failed for {}:\nstdout:\n{}\nstderr:\n{}",
            scenario.name,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    let expected: CaptureGolden =
        serde_json::from_slice(&fs::read(&golden_path).unwrap_or_else(|err| {
            panic!("failed to read golden {}: {err}", golden_path.display())
        }))
        .unwrap_or_else(|err| panic!("failed to parse golden {}: {err}", golden_path.display()));
    let actual = load_capture(&out_dir);

    if actual != expected {
        let actual_path = out_dir.join("actual_normalized.json");
        fs::write(
            &actual_path,
            serde_json::to_vec_pretty(&actual).expect("serialize actual capture"),
        )
        .expect("write actual normalized capture");
        panic_with_first_difference(&scenario, &expected, &actual, &actual_path);
    }

    fs::remove_dir_all(&out_dir).expect("remove capture output directory");
}

fn panic_with_first_difference(
    scenario: &Scenario,
    expected: &CaptureGolden,
    actual: &CaptureGolden,
    actual_path: &Path,
) -> ! {
    if expected.frames.len() != actual.frames.len() {
        panic!(
            "frame count mismatch for {}: expected {}, got {}. normalized capture: {}",
            scenario.name,
            expected.frames.len(),
            actual.frames.len(),
            actual_path.display()
        );
    }
    for (idx, (expected_frame, actual_frame)) in
        expected.frames.iter().zip(&actual.frames).enumerate()
    {
        if expected_frame != actual_frame {
            panic!(
                "frame {} mismatch for {}.\nexpected rows/cols/cursor/cursor_hidden/visible: {:?}\nactual rows/cols/cursor/cursor_hidden/visible: {:?}\nexpected text:\n{}\nactual text:\n{}\nnormalized capture: {}",
                idx,
                scenario.name,
                (
                    expected_frame.rows,
                    expected_frame.cols,
                    &expected_frame.cursor,
                    expected_frame.cursor_hidden,
                    expected_frame.visible
                ),
                (
                    actual_frame.rows,
                    actual_frame.cols,
                    &actual_frame.cursor,
                    actual_frame.cursor_hidden,
                    actual_frame.visible
                ),
                expected_frame.text,
                actual_frame.text,
                actual_path.display()
            );
        }
    }
    panic!(
        "final screen mismatch for {}.\nexpected:\n{}\nactual:\n{}\nnormalized capture: {}",
        scenario.name,
        expected.final_screen,
        actual.final_screen,
        actual_path.display()
    );
}

fn load_capture(out_dir: &Path) -> CaptureGolden {
    let events_path = out_dir.join("events.jsonl");
    let events = fs::read_to_string(&events_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", events_path.display()));
    let mut frames = Vec::new();
    for line in events.lines() {
        let event: Value = serde_json::from_str(line).unwrap_or_else(|err| {
            panic!(
                "failed to parse event line in {}: {err}",
                events_path.display()
            )
        });
        if event.get("type").and_then(Value::as_str) != Some("frame") {
            continue;
        }
        let text_rel = event["text"].as_str().unwrap_or_else(|| {
            panic!("frame event missing text path in {}", events_path.display())
        });
        let text_path = out_dir.join(text_rel);
        frames.push(FrameSnapshot {
            rows: event["rows"]
                .as_u64()
                .expect("frame rows")
                .try_into()
                .expect("rows fits usize"),
            cols: event["cols"]
                .as_u64()
                .expect("frame cols")
                .try_into()
                .expect("cols fits usize"),
            cursor: CursorSnapshot {
                row: event["cursor"]["row"]
                    .as_u64()
                    .expect("cursor row")
                    .try_into()
                    .expect("row fits usize"),
                col: event["cursor"]["col"]
                    .as_u64()
                    .expect("cursor col")
                    .try_into()
                    .expect("col fits usize"),
            },
            cursor_hidden: event["cursor_hidden"]
                .as_bool()
                .expect("frame cursor_hidden"),
            visible: event["visible"].as_bool().expect("frame visible"),
            text: fs::read_to_string(&text_path)
                .unwrap_or_else(|err| panic!("failed to read {}: {err}", text_path.display())),
        });
    }
    let final_path = out_dir.join("final_screen.txt");
    CaptureGolden {
        frames,
        final_screen: fs::read_to_string(&final_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", final_path.display())),
    }
}

fn binary_path(name: &str, manifest_dir: &Path) -> PathBuf {
    if let Some(path) = env::var_os(&format!("CARGO_BIN_EXE_{name}")) {
        return PathBuf::from(path);
    }
    let exe_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    manifest_dir.join("target").join("debug").join(exe_name)
}

fn unique_out_dir(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before unix epoch")
        .as_nanos();
    env::temp_dir().join(format!(
        "interpolation-engine-terminal-capture-{name}-{}-{stamp}",
        std::process::id()
    ))
}
