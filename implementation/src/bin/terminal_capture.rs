use anyhow::{Context, Result, anyhow};
use chrono::Utc;
use clap::Parser;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::libc;
use nix::pty::{Winsize, openpty};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use nix::unistd::{read as nix_read, write as nix_write};
use serde_json::json;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Parser, Debug)]
#[command(name = "terminal-capture")]
#[command(
    about = "Run interpolation-engine in a fixed-size PTY and capture exactly what appears on screen"
)]
struct Args {
    /// Path to the interpolation program (.ie)
    program: PathBuf,

    /// PTY rows
    #[arg(long, default_value_t = 20)]
    rows: u16,

    /// PTY columns
    #[arg(long, default_value_t = 50)]
    cols: u16,

    /// Initial terminal cursor as ROW:COL (1-based). Defaults to bottom-left (rows:1)
    #[arg(long, value_name = "ROW:COL")]
    initial_cursor: Option<String>,

    /// Stop capture after this many seconds (unless process exits earlier)
    #[arg(long, default_value_t = 30.0)]
    duration: f64,

    /// Capture cadence in milliseconds
    #[arg(long, default_value_t = 33)]
    capture_interval_ms: u64,

    /// Text to track in bottom rows (for flicker diagnostics)
    #[arg(long, default_value = "> ")]
    track_text: String,

    /// Number of bottom rows to scan for --track-text
    #[arg(long, default_value_t = 3)]
    track_bottom_rows: u16,

    /// Scheduled input in SEC:TEXT form. Escape sequences: \\n, \\r, \\t, \\e, \\xHH.
    #[arg(long = "input", value_name = "SEC:TEXT")]
    inputs: Vec<String>,

    /// Scheduled terminal resize in SEC:ROWSxCOLS form (e.g. 2.5:30x100)
    #[arg(long = "resize", value_name = "SEC:ROWSxCOLS")]
    resizes: Vec<String>,

    /// Explicit interpolation-engine binary path
    #[arg(long)]
    engine: Option<PathBuf>,

    /// TERM value for child process
    #[arg(long, default_value = "xterm-256color")]
    term: String,

    /// Optional output directory. Default: captures/terminal_capture_<timestamp>
    #[arg(long)]
    out_dir: Option<PathBuf>,

    /// Additional args passed to interpolation-engine (use `--` separator)
    #[arg(last = true)]
    engine_args: Vec<String>,
}

#[derive(Debug)]
struct ScheduledInput {
    at: Duration,
    bytes: Vec<u8>,
    spec: String,
}

#[derive(Debug)]
struct ScheduledResize {
    at: Duration,
    rows: u16,
    cols: u16,
    spec: String,
}

#[derive(Debug, Default)]
struct DeviceStatusQueryDetector {
    index: usize,
}

#[derive(Debug, Clone, Copy)]
struct CursorPos {
    row: u16,
    col: u16,
}

fn main() -> Result<()> {
    let args = Args::parse();
    if args.rows == 0 || args.cols == 0 {
        return Err(anyhow!("rows and cols must be > 0"));
    }
    if args.duration <= 0.0 {
        return Err(anyhow!("duration must be > 0"));
    }
    let initial_cursor =
        parse_initial_cursor(args.initial_cursor.as_deref(), args.rows, args.cols)?;

    let engine = args.engine.clone().unwrap_or_else(default_engine_path);

    if !engine.exists() {
        return Err(anyhow!(
            "engine binary not found at {} (pass --engine)",
            engine.display()
        ));
    }
    if !args.program.exists() {
        return Err(anyhow!("program not found: {}", args.program.display()));
    }

    let out_dir = args.out_dir.clone().unwrap_or_else(default_output_dir);
    let frames_dir = out_dir.join("frames");
    if out_dir.exists() {
        return Err(anyhow!(
            "output directory already exists: {} (use a fresh --out-dir)",
            out_dir.display()
        ));
    }
    fs::create_dir_all(&frames_dir)
        .with_context(|| format!("failed to create {}", frames_dir.display()))?;

    let mut inputs = parse_inputs(&args.inputs)?;
    inputs.sort_by_key(|i| i.at);
    let mut resizes = parse_resizes(&args.resizes)?;
    resizes.sort_by_key(|r| r.at);

    let ws = Winsize {
        ws_row: args.rows,
        ws_col: args.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(Some(&ws), None).context("openpty failed")?;
    let master = pty.master;
    let slave = pty.slave;

    set_nonblocking(&master)?;

    let mut child = spawn_child(&engine, &args.program, &args.engine_args, &args.term, slave)?;

    let mut parser = vt100::Parser::new(args.rows, args.cols, 10_000);
    initialize_parser_cursor(&mut parser, initial_cursor);
    let mut raw =
        File::create(out_dir.join("raw_output.bin")).context("failed to create raw_output.bin")?;
    let mut events =
        File::create(out_dir.join("events.jsonl")).context("failed to create events.jsonl")?;

    writeln!(
        events,
        "{}",
        json!({
            "type": "start",
            "rows": args.rows,
            "cols": args.cols,
            "program": args.program,
            "engine": engine,
            "term": args.term,
            "capture_interval_ms": args.capture_interval_ms,
            "track_text": args.track_text,
            "track_bottom_rows": args.track_bottom_rows,
            "inputs": args.inputs,
            "resizes": args.resizes,
            "initial_cursor": {
                "row": initial_cursor.row,
                "col": initial_cursor.col,
            }
        })
    )?;

    let mut next_capture = Instant::now();
    let capture_interval = Duration::from_millis(args.capture_interval_ms.max(1));
    let start = Instant::now();
    let deadline = start + Duration::from_secs_f64(args.duration);

    let mut frame_index: u64 = 0;
    let mut transition_count: u64 = 0;
    let mut prev_visible: Option<bool> = None;
    let mut last_snapshot = String::new();
    let mut last_cursor: Option<(u16, u16)> = None;
    let mut last_frame_visible: Option<bool> = None;
    let mut last_cursor_hidden: Option<bool> = None;
    let mut dsr_detector = DeviceStatusQueryDetector::default();
    let mut current_rows = args.rows;
    let mut current_cols = args.cols;

    maybe_capture_frame(
        &mut parser,
        &frames_dir,
        &mut events,
        &mut frame_index,
        0,
        &args.track_text,
        args.track_bottom_rows,
        current_rows,
        current_cols,
        &mut prev_visible,
        &mut transition_count,
        &mut last_snapshot,
        &mut last_cursor,
        &mut last_frame_visible,
        &mut last_cursor_hidden,
    )?;

    let mut input_cursor = 0usize;
    let mut resize_cursor = 0usize;
    let mut applied_resize_count = 0usize;
    let mut eof = false;

    while Instant::now() < deadline {
        let elapsed = Instant::now().saturating_duration_since(start);
        let mut any_resize = false;

        while resize_cursor < resizes.len() && resizes[resize_cursor].at <= elapsed {
            let item = &resizes[resize_cursor];
            apply_pty_resize(master.as_fd(), item.rows, item.cols).with_context(|| {
                format!(
                    "failed applying scheduled resize '{}' to {}x{}",
                    item.spec, item.rows, item.cols
                )
            })?;
            current_rows = item.rows;
            current_cols = item.cols;
            parser.screen_mut().set_size(current_rows, current_cols);
            let mut sigwinch_delivered = false;
            let mut sigwinch_error = None;
            match kill(Pid::from_raw(child.id() as i32), Signal::SIGWINCH) {
                Ok(()) => sigwinch_delivered = true,
                Err(err) if err == nix::errno::Errno::ESRCH => {}
                Err(err) => sigwinch_error = Some(err.to_string()),
            }
            writeln!(
                events,
                "{}",
                json!({
                    "type": "resize_applied",
                    "t_ms": elapsed.as_millis(),
                    "spec": item.spec,
                    "rows": item.rows,
                    "cols": item.cols,
                    "sigwinch_delivered": sigwinch_delivered,
                    "sigwinch_error": sigwinch_error,
                })
            )?;
            maybe_capture_frame(
                &mut parser,
                &frames_dir,
                &mut events,
                &mut frame_index,
                elapsed.as_millis() as u64,
                &args.track_text,
                args.track_bottom_rows,
                current_rows,
                current_cols,
                &mut prev_visible,
                &mut transition_count,
                &mut last_snapshot,
                &mut last_cursor,
                &mut last_frame_visible,
                &mut last_cursor_hidden,
            )?;
            resize_cursor += 1;
            applied_resize_count += 1;
            any_resize = true;
        }

        while input_cursor < inputs.len() && inputs[input_cursor].at <= elapsed {
            let item = &inputs[input_cursor];
            write_all_nonblocking(
                master.as_fd(),
                &item.bytes,
                &format!("failed writing scheduled input '{}'", item.spec),
            )?;
            writeln!(
                events,
                "{}",
                json!({
                    "type": "input_sent",
                    "t_ms": elapsed.as_millis(),
                    "spec": item.spec,
                    "bytes_len": item.bytes.len(),
                })
            )?;
            input_cursor += 1;
        }

        let mut any_read = false;
        loop {
            let mut buf = [0u8; 8192];
            match nix_read(master.as_fd(), &mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    any_read = true;
                    raw.write_all(&buf[..n])?;
                    for byte in &buf[..n] {
                        parser.process(std::slice::from_ref(byte));
                        if dsr_detector.feed(*byte) {
                            let (row, col) = parser.screen().cursor_position();
                            let response =
                                format!("\x1b[{};{}R", u32::from(row) + 1, u32::from(col) + 1);
                            write_all_nonblocking(
                                master.as_fd(),
                                response.as_bytes(),
                                "failed writing automatic CPR response",
                            )?;
                            writeln!(
                                events,
                                "{}",
                                json!({
                                    "type": "auto_cpr_response",
                                    "t_ms": Instant::now().saturating_duration_since(start).as_millis(),
                                    "response": response,
                                })
                            )?;
                        }
                        maybe_capture_frame(
                            &mut parser,
                            &frames_dir,
                            &mut events,
                            &mut frame_index,
                            Instant::now().saturating_duration_since(start).as_millis() as u64,
                            &args.track_text,
                            args.track_bottom_rows,
                            current_rows,
                            current_cols,
                            &mut prev_visible,
                            &mut transition_count,
                            &mut last_snapshot,
                            &mut last_cursor,
                            &mut last_frame_visible,
                            &mut last_cursor_hidden,
                        )?;
                    }
                }
                Err(err) if err == nix::errno::Errno::EAGAIN || err == nix::errno::Errno::EINTR => {
                    break;
                }
                Err(err) if err == nix::errno::Errno::EIO => {
                    eof = true;
                    break;
                }
                Err(err) => return Err(anyhow!("pty read error: {err}")),
            }
        }

        if any_read || any_resize || Instant::now() >= next_capture {
            let t_ms = Instant::now().saturating_duration_since(start).as_millis() as u64;
            maybe_capture_frame(
                &mut parser,
                &frames_dir,
                &mut events,
                &mut frame_index,
                t_ms,
                &args.track_text,
                args.track_bottom_rows,
                current_rows,
                current_cols,
                &mut prev_visible,
                &mut transition_count,
                &mut last_snapshot,
                &mut last_cursor,
                &mut last_frame_visible,
                &mut last_cursor_hidden,
            )?;
            while next_capture <= Instant::now() {
                next_capture += capture_interval;
            }
        }

        if let Some(status) = child.try_wait().context("child wait failed")? {
            writeln!(
                events,
                "{}",
                json!({"type": "child_exit", "code": status.code(), "success": status.success()})
            )?;
            if eof {
                break;
            }
        }

        std::thread::sleep(Duration::from_millis(2));
    }

    if child.try_wait()?.is_none() {
        let _ = child.kill();
        let _ = child.wait();
        writeln!(events, "{}", json!({"type": "killed_on_timeout"}))?;
    }

    // Final frame
    let final_ms = Instant::now().saturating_duration_since(start).as_millis() as u64;
    maybe_capture_frame(
        &mut parser,
        &frames_dir,
        &mut events,
        &mut frame_index,
        final_ms,
        &args.track_text,
        args.track_bottom_rows,
        current_rows,
        current_cols,
        &mut prev_visible,
        &mut transition_count,
        &mut last_snapshot,
        &mut last_cursor,
        &mut last_frame_visible,
        &mut last_cursor_hidden,
    )?;

    fs::write(
        out_dir.join("final_screen.txt"),
        render_screen_grid(parser.screen(), current_rows, current_cols),
    )?;
    fs::write(
        out_dir.join("final_screen.ansi"),
        parser.screen().contents_formatted(),
    )?;

    fs::write(
        out_dir.join("summary.json"),
        serde_json::to_vec_pretty(&json!({
            "rows": args.rows,
            "cols": args.cols,
            "final_rows": current_rows,
            "final_cols": current_cols,
            "duration_s": args.duration,
            "frames_written": frame_index,
            "prompt_visibility_transitions": transition_count,
            "track_text": args.track_text,
            "track_bottom_rows": args.track_bottom_rows,
            "resizes_requested": resizes.len(),
            "resizes_applied": applied_resize_count,
        }))?,
    )?;

    println!("Capture written to {}", out_dir.display());
    println!("  - {}", out_dir.join("summary.json").display());
    println!("  - {}", out_dir.join("final_screen.txt").display());
    println!("  - {}", out_dir.join("final_screen.ansi").display());
    println!("  - {}", out_dir.join("events.jsonl").display());
    println!("  - {}", out_dir.join("raw_output.bin").display());

    Ok(())
}

fn spawn_child(
    engine: &Path,
    program: &Path,
    engine_args: &[String],
    term: &str,
    slave: OwnedFd,
) -> Result<std::process::Child> {
    let slave_file: File = slave.into();
    let stdin = Stdio::from(slave_file.try_clone()?);
    let stdout = Stdio::from(slave_file.try_clone()?);
    let stderr = Stdio::from(slave_file);

    let mut cmd = Command::new(engine);
    cmd.arg(program)
        .args(engine_args)
        .env("TERM", term)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr);

    cmd.spawn().with_context(|| {
        format!(
            "failed to spawn child: {} {}",
            engine.display(),
            program.display()
        )
    })
}

fn set_nonblocking(fd: &OwnedFd) -> Result<()> {
    let flags = OFlag::from_bits_truncate(fcntl(fd.as_fd(), FcntlArg::F_GETFL)?);
    fcntl(fd.as_fd(), FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn maybe_capture_frame(
    parser: &mut vt100::Parser,
    frames_dir: &Path,
    events: &mut File,
    frame_index: &mut u64,
    t_ms: u64,
    track_text: &str,
    track_bottom_rows: u16,
    rows: u16,
    cols: u16,
    prev_visible: &mut Option<bool>,
    transition_count: &mut u64,
    last_snapshot: &mut String,
    last_cursor: &mut Option<(u16, u16)>,
    last_frame_visible: &mut Option<bool>,
    last_cursor_hidden: &mut Option<bool>,
) -> Result<bool> {
    let screen = parser.screen();
    let plain = render_screen_grid(screen, rows, cols);
    let cursor = screen.cursor_position();
    let cursor_hidden = screen.hide_cursor();
    let visible = track_visible(
        &plain,
        rows as usize,
        track_text,
        track_bottom_rows as usize,
    );

    if let Some(prev) = *prev_visible {
        if prev != visible {
            *transition_count += 1;
            writeln!(
                events,
                "{}",
                json!({
                    "type": "track_visibility",
                    "t_ms": t_ms,
                    "old": prev,
                    "new": visible,
                })
            )?;
        }
    }
    *prev_visible = Some(visible);

    let changed = plain != *last_snapshot
        || *last_cursor != Some(cursor)
        || *last_frame_visible != Some(visible)
        || *last_cursor_hidden != Some(cursor_hidden);
    if changed {
        *frame_index += 1;
        let ansi_name = format!("frame_{frame_index:06}.ansi");
        let txt_name = format!("frame_{frame_index:06}.txt");
        fs::write(frames_dir.join(&ansi_name), screen.contents_formatted())?;
        fs::write(frames_dir.join(&txt_name), plain.as_bytes())?;
        writeln!(
            events,
            "{}",
            json!({
                "type": "frame",
                "index": frame_index,
                "t_ms": t_ms,
                "visible": visible,
                "rows": rows,
                "cols": cols,
                "ansi": format!("frames/{ansi_name}"),
                "text": format!("frames/{txt_name}"),
                "cursor": {
                    "row": cursor.0,
                    "col": cursor.1,
                },
                "cursor_hidden": cursor_hidden,
            })
        )?;
        *last_snapshot = plain;
        *last_cursor = Some(cursor);
        *last_frame_visible = Some(visible);
        *last_cursor_hidden = Some(cursor_hidden);
        return Ok(true);
    }
    Ok(false)
}

fn render_screen_grid(screen: &vt100::Screen, rows: u16, cols: u16) -> String {
    let row_capacity = usize::from(cols).saturating_add(1);
    let mut out = String::with_capacity(usize::from(rows).saturating_mul(row_capacity));
    for row in 0..rows {
        for col in 0..cols {
            let ch = screen
                .cell(row, col)
                .and_then(|cell| {
                    if cell.is_wide_continuation() || !cell.has_contents() {
                        None
                    } else {
                        cell.contents().chars().next()
                    }
                })
                .unwrap_or(' ');
            out.push(ch);
        }
        if row + 1 < rows {
            out.push('\n');
        }
    }
    out
}

fn track_visible(plain: &str, rows: usize, token: &str, bottom_rows: usize) -> bool {
    if token.is_empty() {
        return false;
    }
    let mut lines: Vec<&str> = plain.lines().collect();
    while lines.len() < rows {
        lines.push("");
    }
    if lines.is_empty() {
        return false;
    }
    let start = rows.saturating_sub(bottom_rows.max(1));
    lines
        .iter()
        .skip(start)
        .take(rows.saturating_sub(start))
        .any(|line| line.contains(token))
}

fn parse_inputs(specs: &[String]) -> Result<Vec<ScheduledInput>> {
    specs
        .iter()
        .map(|spec| {
            let (left, right) = spec
                .split_once(':')
                .ok_or_else(|| anyhow!("invalid input spec '{spec}', expected SEC:TEXT"))?;
            let secs: f64 = left
                .parse()
                .with_context(|| format!("invalid seconds in input spec '{spec}'"))?;
            if secs < 0.0 {
                return Err(anyhow!("negative input time in '{spec}'"));
            }
            Ok(ScheduledInput {
                at: Duration::from_secs_f64(secs),
                bytes: decode_escaped(right)?,
                spec: spec.clone(),
            })
        })
        .collect()
}

fn parse_resizes(specs: &[String]) -> Result<Vec<ScheduledResize>> {
    specs
        .iter()
        .map(|spec| {
            let (left, right) = spec
                .split_once(':')
                .ok_or_else(|| anyhow!("invalid resize spec '{spec}', expected SEC:ROWSxCOLS"))?;
            let secs: f64 = left
                .parse()
                .with_context(|| format!("invalid seconds in resize spec '{spec}'"))?;
            if secs < 0.0 {
                return Err(anyhow!("negative resize time in '{spec}'"));
            }
            let (rows_raw, cols_raw) = right
                .split_once('x')
                .or_else(|| right.split_once('X'))
                .ok_or_else(|| {
                    anyhow!("invalid resize dimensions in '{spec}', expected ROWSxCOLS")
                })?;
            let rows: u16 = rows_raw
                .parse()
                .with_context(|| format!("invalid rows in resize spec '{spec}'"))?;
            let cols: u16 = cols_raw
                .parse()
                .with_context(|| format!("invalid cols in resize spec '{spec}'"))?;
            if rows == 0 || cols == 0 {
                return Err(anyhow!("resize rows/cols must be > 0 in '{spec}'"));
            }
            Ok(ScheduledResize {
                at: Duration::from_secs_f64(secs),
                rows,
                cols,
                spec: spec.clone(),
            })
        })
        .collect()
}

fn apply_pty_resize(fd: BorrowedFd<'_>, rows: u16, cols: u16) -> Result<()> {
    let mut ws = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            libc::TIOCSWINSZ,
            &mut ws as *mut libc::winsize,
        )
    };
    if rc == -1 {
        return Err(anyhow!("TIOCSWINSZ failed: {}", io::Error::last_os_error()));
    }
    Ok(())
}

fn write_all_nonblocking(fd: BorrowedFd<'_>, mut bytes: &[u8], context: &str) -> Result<()> {
    while !bytes.is_empty() {
        match nix_write(fd, bytes) {
            Ok(written) if written > 0 => bytes = &bytes[written..],
            Ok(_) => break,
            Err(err) if err == nix::errno::Errno::EAGAIN || err == nix::errno::Errno::EINTR => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(err) => return Err(anyhow!("{context}: {err}")),
        }
    }
    Ok(())
}

fn decode_escaped(src: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut it = src.chars().peekable();
    while let Some(ch) = it.next() {
        if ch != '\\' {
            let mut buf = [0u8; 4];
            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        let esc = it
            .next()
            .ok_or_else(|| anyhow!("dangling escape at end of input text"))?;
        match esc {
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'e' => out.push(0x1b),
            '\\' => out.push(b'\\'),
            'x' => {
                let h1 = it.next().ok_or_else(|| anyhow!("incomplete \\x escape"))?;
                let h2 = it.next().ok_or_else(|| anyhow!("incomplete \\x escape"))?;
                let hex = format!("{h1}{h2}");
                let byte = u8::from_str_radix(&hex, 16)
                    .with_context(|| format!("invalid hex escape \\x{hex}"))?;
                out.push(byte);
            }
            other => return Err(anyhow!("unsupported escape \\{other}")),
        }
    }
    Ok(out)
}

fn default_output_dir() -> PathBuf {
    let stamp = Utc::now().format("%Y%m%d_%H%M%S").to_string();
    PathBuf::from("captures").join(format!("terminal_capture_{stamp}"))
}

fn default_engine_path() -> PathBuf {
    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(parent) = current_exe.parent() {
            return parent.join("interpolation-engine");
        }
    }
    PathBuf::from("target/debug/interpolation-engine")
}

fn initialize_parser_cursor(parser: &mut vt100::Parser, cursor: CursorPos) {
    // The child learns terminal cursor location through CSI 6n responses.
    // Seeding the parser cursor lets captures mirror the intended starting
    // terminal context instead of always assuming a fresh 1:1 screen.
    let sequence = format!("\x1b[{};{}H", cursor.row, cursor.col);
    parser.process(sequence.as_bytes());
}

fn parse_initial_cursor(spec: Option<&str>, rows: u16, cols: u16) -> Result<CursorPos> {
    match spec {
        None => Ok(CursorPos { row: rows, col: 1 }),
        Some(raw) => {
            let (row_raw, col_raw) = raw
                .split_once(':')
                .ok_or_else(|| anyhow!("invalid --initial-cursor '{raw}', expected ROW:COL"))?;
            let row: u16 = row_raw
                .parse()
                .with_context(|| format!("invalid row in --initial-cursor '{raw}'"))?;
            let col: u16 = col_raw
                .parse()
                .with_context(|| format!("invalid col in --initial-cursor '{raw}'"))?;
            if row == 0 || row > rows {
                return Err(anyhow!(
                    "--initial-cursor row must be in 1..={rows}, got {row}"
                ));
            }
            if col == 0 || col > cols {
                return Err(anyhow!(
                    "--initial-cursor col must be in 1..={cols}, got {col}"
                ));
            }
            Ok(CursorPos { row, col })
        }
    }
}

impl DeviceStatusQueryDetector {
    fn feed(&mut self, byte: u8) -> bool {
        const QUERY: &[u8] = b"\x1b[6n";
        if byte == QUERY[self.index] {
            self.index += 1;
            if self.index == QUERY.len() {
                self.index = 0;
                return true;
            }
            return false;
        }
        self.index = if byte == QUERY[0] { 1 } else { 0 };
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_screen_grid_always_matches_requested_shape() {
        let mut parser = vt100::Parser::new(3, 5, 0);
        parser.process(b"abc");
        let grid = render_screen_grid(parser.screen(), 3, 5);
        let lines: Vec<&str> = grid.split('\n').collect();
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| line.chars().count() == 5));
    }

    #[test]
    fn render_screen_grid_represents_wrapped_cells() {
        let mut parser = vt100::Parser::new(2, 5, 0);
        parser.process(b"abcdef");
        let grid = render_screen_grid(parser.screen(), 2, 5);
        let lines: Vec<&str> = grid.split('\n').collect();
        assert_eq!(lines, vec!["abcde", "f    "]);
    }

    #[test]
    fn dsr_detector_finds_query_across_stream() {
        let mut detector = DeviceStatusQueryDetector::default();
        let bytes = b"abc\x1b[6nxyz";
        let mut hits = 0;
        for byte in bytes {
            if detector.feed(*byte) {
                hits += 1;
            }
        }
        assert_eq!(hits, 1);
    }

    #[test]
    fn parse_initial_cursor_defaults_to_bottom_left() {
        let cursor = parse_initial_cursor(None, 20, 50).expect("default cursor");
        assert_eq!(cursor.row, 20);
        assert_eq!(cursor.col, 1);
    }

    #[test]
    fn parse_initial_cursor_validates_bounds() {
        let err = parse_initial_cursor(Some("21:1"), 20, 50).expect_err("row out of bounds");
        assert!(err.to_string().contains("row must be in 1..=20"));
        let err = parse_initial_cursor(Some("1:51"), 20, 50).expect_err("col out of bounds");
        assert!(err.to_string().contains("col must be in 1..=50"));
    }

    #[test]
    fn parse_resizes_accepts_seconds_and_dimensions() {
        let specs = vec!["0.5:30x120".to_string(), "2:20X50".to_string()];
        let parsed = parse_resizes(&specs).expect("valid resize specs");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].at, Duration::from_millis(500));
        assert_eq!(parsed[0].rows, 30);
        assert_eq!(parsed[0].cols, 120);
        assert_eq!(parsed[1].rows, 20);
        assert_eq!(parsed[1].cols, 50);
    }

    #[test]
    fn parse_resizes_rejects_invalid_dimensions() {
        let err = parse_resizes(&["1:0x50".to_string()]).expect_err("rows must be positive");
        assert!(err.to_string().contains("rows/cols must be > 0"));
        let err = parse_resizes(&["1:20-50".to_string()]).expect_err("bad separator");
        assert!(err.to_string().contains("expected ROWSxCOLS"));
    }
}
