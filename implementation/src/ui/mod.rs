mod history;
mod scheduler;
mod terminal_model;

use anyhow::Result;
use crossterm::{
    cursor::{Hide, MoveDown, MoveTo, MoveToColumn, Show},
    event::{
        self, Event, KeyCode, KeyEvent, KeyModifiers, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{Clear, ClearType, disable_raw_mode, enable_raw_mode},
};
use nix::libc;
use std::fs;
use std::io::{self, Stdout, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use self::history::{
    append_history, find_history_match, find_history_match_forward, load_history,
    promote_history_entry,
};
use self::scheduler::{FrameRequest, FrameScheduler};
use self::terminal_model::{
    CursorState, FirstOutputAction, WordWrapStream, advance_output_cursor, extract_image_transmits,
    first_output_action, layout_text_wordwise,
};
use std::borrow::Cow;

#[derive(Debug)]
pub enum UiEvent {
    ToggleMenu,
    Quit,
}

#[derive(Debug)]
enum UiCommand {
    Write {
        epoch: u64,
        text: String,
    },
    FlushOutput {
        epoch: u64,
    },
    Clear {
        epoch: u64,
    },
    SetOutput {
        epoch: u64,
        text: String,
    },
    BeginInput {
        id: u64,
        prompt: String,
        default: String,
        allow_menu_toggle: bool,
        respond_to: oneshot::Sender<String>,
    },
    BeginChoice {
        id: u64,
        options: Vec<String>,
        description: Option<String>,
        allow_menu_toggle: bool,
        respond_to: oneshot::Sender<usize>,
    },
    EditText {
        text: String,
        respond_to: oneshot::Sender<Result<String, String>>,
    },
    /// Cancel one specific stacked widget (by id), wherever it sits in the stack. Sent by a widget
    /// future's drop guard when its `user_input`/`user_choice` call is cancelled (e.g. it lost a
    /// race). If it was the visible one, the next stacked widget becomes visible.
    CancelWidget {
        id: u64,
    },
    /// Drop every interactive widget (visible and stacked) and return to idle — used when the menu
    /// takes over.
    CancelInput,
    Shutdown,
}

#[derive(Clone)]
pub struct UiCommandHandle {
    cmd_tx: Sender<UiCommand>,
    output_epoch: Arc<AtomicU64>,
    // Monotonic id handed to each interactive widget so it can be cancelled individually even when
    // several are stacked (concurrent `user_input`/`user_choice` calls).
    widget_seq: Arc<AtomicU64>,
}

/// Cancels a stacked widget if its future is dropped before the user answers (e.g. it lost a race).
/// Disarmed once the widget resolves, since a resolved widget already removed itself from the stack.
struct WidgetCancelGuard {
    cmd_tx: Sender<UiCommand>,
    id: u64,
    armed: bool,
}

impl Drop for WidgetCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.cmd_tx.send(UiCommand::CancelWidget { id: self.id });
        }
    }
}

pub fn start_ui(
    history_path: Option<PathBuf>,
) -> (
    UiCommandHandle,
    tokio::sync::mpsc::UnboundedReceiver<UiEvent>,
    JoinHandle<()>,
) {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let handle = spawn_ui_thread(cmd_rx, event_tx, history_path);
    (
        UiCommandHandle {
            cmd_tx,
            output_epoch: Arc::new(AtomicU64::new(0)),
            widget_seq: Arc::new(AtomicU64::new(0)),
        },
        event_rx,
        handle,
    )
}

impl UiCommandHandle {
    pub fn write(&self, text: String) {
        let _ = self.cmd_tx.send(UiCommand::Write {
            epoch: self.output_epoch.load(Ordering::SeqCst),
            text,
        });
    }

    pub fn flush_output(&self) {
        let _ = self.cmd_tx.send(UiCommand::FlushOutput {
            epoch: self.output_epoch.load(Ordering::SeqCst),
        });
    }

    pub fn clear(&self) {
        let epoch = self.output_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.cmd_tx.send(UiCommand::Clear { epoch });
    }

    pub fn set_output(&self, text: String) {
        let epoch = self.output_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.cmd_tx.send(UiCommand::SetOutput { epoch, text });
    }

    pub async fn user_input(
        &self,
        prompt: String,
        default: String,
        allow_menu_toggle: bool,
    ) -> Result<String> {
        let id = self.widget_seq.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        let _ = self.cmd_tx.send(UiCommand::BeginInput {
            id,
            prompt,
            default,
            allow_menu_toggle,
            respond_to: tx,
        });
        let mut guard = WidgetCancelGuard { cmd_tx: self.cmd_tx.clone(), id, armed: true };
        let res = rx.await;
        guard.armed = false;
        res.map_err(|_| anyhow::anyhow!("cancelled"))
    }

    pub async fn select_index(
        &self,
        options: Vec<String>,
        description: Option<String>,
        allow_menu_toggle: bool,
    ) -> Result<usize> {
        let id = self.widget_seq.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        let _ = self.cmd_tx.send(UiCommand::BeginChoice {
            id,
            options,
            description,
            allow_menu_toggle,
            respond_to: tx,
        });
        let mut guard = WidgetCancelGuard { cmd_tx: self.cmd_tx.clone(), id, armed: true };
        let res = rx.await;
        guard.armed = false;
        res.map_err(|_| anyhow::anyhow!("cancelled"))
    }

    pub async fn user_edit(&self, text: String) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        let _ = self.cmd_tx.send(UiCommand::EditText {
            text,
            respond_to: tx,
        });
        rx.await
            .map_err(|_| anyhow::anyhow!("cancelled"))?
            .map_err(anyhow::Error::msg)
    }

    pub fn cancel_input(&self) {
        let _ = self.cmd_tx.send(UiCommand::CancelInput);
    }

    pub fn shutdown(&self) {
        let _ = self.cmd_tx.send(UiCommand::Shutdown);
    }
}

#[derive(Debug)]
enum Mode {
    Idle,
    Input(InputMode),
    Search(SearchMode),
    Choice(ChoiceMode),
}

#[derive(Debug)]
enum InputHistoryNav {
    Typing,
    Browsing { index: usize, stash: String },
}

#[derive(Debug)]
struct InputMode {
    id: u64,
    prompt_outline: String,
    prompt_inline: String,
    buffer: String,
    cursor: usize,
    history_nav: InputHistoryNav,
    allow_menu_toggle: bool,
    respond_to: oneshot::Sender<String>,
}

#[derive(Debug)]
struct SearchMode {
    id: u64,
    prompt_outline: String,
    prompt_inline: String,
    buffer: String,
    allow_menu_toggle: bool,
    respond_to: oneshot::Sender<String>,
    query: String,
    query_cursor: usize,
    original: String,
    match_index: Option<usize>,
}

#[derive(Debug)]
struct ChoiceMode {
    id: u64,
    description: Option<String>,
    options: Vec<String>,
    keys: Vec<String>,
    allow_menu_toggle: bool,
    respond_to: oneshot::Sender<usize>,
}

#[derive(Debug, Clone, Copy)]
struct Overlay {
    top_row: u16,
    rows: usize,
    cursor_row: usize,
    return_row: u16,
    return_col: u16,
    return_wrap_pending: bool,
}

impl Overlay {
    fn new(
        top_row: u16,
        rows: usize,
        cursor_row: usize,
        return_row: u16,
        return_col: u16,
        return_wrap_pending: bool,
    ) -> Self {
        let rows = rows.max(1);
        let cursor_row = cursor_row.min(rows.saturating_sub(1));
        Self {
            top_row,
            rows,
            cursor_row,
            return_row,
            return_col,
            return_wrap_pending,
        }
    }
}

struct UiState {
    output_raw: String,
    // Every image-transmit escape (the base64 bytes) emitted for the transcript, kept so a full
    // repaint can re-send them. The terminal can free an image once its on-screen placements are
    // gone (e.g. after a resize `Clear`, or via kitty's storage quota), which would otherwise leave
    // the replayed placements pointing at missing data — the "images vanish on resize" bug.
    output_transmits: String,
    output: String,
    output_stream: WordWrapStream,
    output_active_style: String,
    output_row: usize,
    output_col: usize,
    mode: Mode,
    // Interactive widgets invoked while another was already visible, newest last. Only `mode` is
    // drawn; when it goes away the top of this stack instantly takes its place. Lets concurrent
    // `user_input`/`user_choice` calls coexist instead of cancelling one another.
    suspended: Vec<Mode>,
    overlay: Option<Overlay>,
    history_path: Option<PathBuf>,
    history: Vec<String>,
    output_wrap_pending: bool,
    interactive_dirty: bool,
    cursor_hidden: bool,
    output_epoch: u64,
}

#[derive(Default)]
struct UiEffects {
    clear_interactive: bool,
    cursor_hidden: Option<bool>,
    terminal_writes: Vec<String>,
    events: Vec<UiEvent>,
}

/// Whether the UI holds the terminal (raw mode, keyboard enhancement, hidden cursor).
static TERMINAL_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Gives the terminal back to the shell from any thread, while the process dies: cursor shown,
/// keyboard enhancement popped, raw mode left, on a fresh line. Writes to the descriptor directly,
/// since the UI thread may be holding `stdout`'s lock. Does nothing when the UI does not hold it.
pub fn restore_terminal() {
    if !TERMINAL_HELD.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let _ = nix::unistd::write(io::stdout(), b"\x1b[?25h\x1b[<u\r\n");
    let _ = disable_raw_mode();
}

fn spawn_ui_thread(
    cmd_rx: Receiver<UiCommand>,
    event_tx: UnboundedSender<UiEvent>,
    history_path: Option<PathBuf>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        if enable_raw_mode().is_err() {
            return;
        }
        TERMINAL_HELD.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut stdout = io::stdout();
        let _ = execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
        let _ = stdout.flush();
        let initial_row = terminal_bottom_row();
        let _ = execute!(stdout, MoveTo(0, initial_row as u16));
        let _ = stdout.flush();
        let mut frame_scheduler = FrameScheduler::default();
        let mut state = UiState {
            output_raw: String::new(),
            output_transmits: String::new(),
            output: String::new(),
            output_stream: WordWrapStream::default(),
            output_active_style: String::new(),
            output_row: initial_row,
            output_col: 0,
            mode: Mode::Idle,
            suspended: Vec::new(),
            overlay: None,
            history_path,
            history: Vec::new(),
            output_wrap_pending: false,
            interactive_dirty: false,
            cursor_hidden: false,
            output_epoch: 0,
        };
        if let Some(path) = &state.history_path {
            state.history = load_history(path);
        }

        loop {
            let wait_timeout = frame_scheduler.wait_timeout(Instant::now());
            if event::poll(wait_timeout).unwrap_or(false) {
                loop {
                    match event::read() {
                        Ok(Event::Key(key)) => {
                            if handle_key(
                                key,
                                &mut state,
                                &event_tx,
                                &mut stdout,
                                &mut frame_scheduler,
                            ) {
                                let _ = finalize_terminal(&mut stdout, &mut state);
                                return;
                            }
                        }
                        Ok(Event::Resize(cols, rows)) => {
                            let _ = handle_resize(
                                &mut state,
                                &mut stdout,
                                &mut frame_scheduler,
                                rows,
                                cols,
                            );
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                    if !event::poll(Duration::from_millis(0)).unwrap_or(false) {
                        break;
                    }
                }
            }

            loop {
                match cmd_rx.try_recv() {
                    Ok(cmd) => {
                        if matches!(cmd, UiCommand::Shutdown) {
                            let _ = finalize_terminal(&mut stdout, &mut state);
                            return;
                        }
                        let _ = handle_command(cmd, &mut state, &mut stdout, &mut frame_scheduler);
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        let _ = finalize_terminal(&mut stdout, &mut state);
                        return;
                    }
                }
            }

            let _ = draw_interactive_if_due(&mut stdout, &mut state, &mut frame_scheduler);
        }
    })
}

fn finalize_terminal(stdout: &mut Stdout, state: &mut UiState) -> io::Result<()> {
    clear_interactive(stdout, state)?;
    // Images are Unicode placeholder cells embedded in the transcript, so they stay as scrollback
    // history alongside the printed text (which is also deliberately kept) instead of being deleted.
    set_cursor_hidden(stdout, state, false)?;
    // Leave the shell prompt on a fresh line even when program output did not
    // end with a newline.
    write_terminal_text(stdout, "\n")?;
    execute!(stdout, PopKeyboardEnhancementFlags)?;
    stdout.flush()?;
    let _ = disable_raw_mode();
    TERMINAL_HELD.store(false, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

fn is_ctrl_r(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('r') | KeyCode::Char('R'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
}

fn is_ctrl_shift_r(key: &KeyEvent) -> bool {
    is_ctrl_r(key) && key.modifiers.contains(KeyModifiers::SHIFT)
}

fn handle_command(
    cmd: UiCommand,
    state: &mut UiState,
    stdout: &mut Stdout,
    frame_scheduler: &mut FrameScheduler,
) -> io::Result<()> {
    match cmd {
        UiCommand::Write { epoch, text } => {
            if epoch == state.output_epoch {
                write_output(stdout, state, frame_scheduler, &text)?;
            }
        }
        UiCommand::FlushOutput { epoch } => {
            if epoch != state.output_epoch {
                return Ok(());
            }
            flush_output(stdout, state)?;
            request_interactive_redraw(state, frame_scheduler, FrameRequest::Immediate);
        }
        UiCommand::Clear { epoch } => {
            if epoch < state.output_epoch {
                return Ok(());
            }
            state.output_epoch = epoch;
            clear_interactive(stdout, state)?;
            set_cursor_hidden(stdout, state, false)?;
            state.output_raw.clear();
            state.output_transmits.clear();
            state.output.clear();
            state.output_stream = WordWrapStream::default();
            state.output_active_style.clear();
            state.output_row = terminal_bottom_row();
            state.output_col = 0;
            state.output_wrap_pending = false;
            state.interactive_dirty = false;
            execute!(
                stdout,
                Clear(ClearType::All),
                MoveTo(0, state.output_row as u16)
            )?;
            stdout.flush()?;
        }
        UiCommand::SetOutput { epoch, text } => {
            if epoch < state.output_epoch {
                return Ok(());
            }
            state.output_epoch = epoch;
            // Compute the committed transcript this asks for (its retained image bytes and the
            // visible placement/text form) without emitting anything yet.
            let mut new_transmits = String::new();
            let new_output_raw = keep_transmits(&text, &mut new_transmits).into_owned();
            // The menu is just an interactive overlay (a `user_choice`/`user_input`), and clearing an
            // overlay already restores the transcript underneath it untouched — images and all. So a
            // full-screen Clear + image re-upload + redraw is only needed when the committed transcript
            // actually differs from what is on screen: uncommitted streamed chat text left by an
            // interrupt (which lives in `output_raw` but not `text`), or a save/reload that swapped the
            // output. When nothing changed, opening/closing the menu just draws/clears the overlay,
            // which is what makes it feel as smooth as any other widget instead of re-uploading every
            // image on each toggle.
            let unchanged =
                new_output_raw == state.output_raw && new_transmits == state.output_transmits;
            clear_interactive(stdout, state)?;
            set_cursor_hidden(stdout, state, false)?;
            if !unchanged {
                state.output_transmits = new_transmits;
                state.output_raw = new_output_raw;
                redraw_output(stdout, state, true)?;
            }
            request_interactive_redraw(state, frame_scheduler, FrameRequest::Immediate);
        }
        UiCommand::BeginInput {
            id,
            prompt,
            default,
            allow_menu_toggle,
            respond_to,
        } => {
            let prompt = send_image_transmits(stdout, &prompt)?.into_owned();
            let (outline, inline) = split_prompt(&prompt);
            set_cursor_hidden(stdout, state, false)?;
            clear_interactive(stdout, state)?;
            suspend_current(state);
            set_mode_and_redraw(
                state,
                frame_scheduler,
                Mode::Input(InputMode {
                    id,
                    prompt_outline: outline,
                    prompt_inline: inline,
                    buffer: default.clone(),
                    cursor: default.len(),
                    history_nav: InputHistoryNav::Typing,
                    allow_menu_toggle,
                    respond_to,
                }),
                FrameRequest::Immediate,
            );
        }
        UiCommand::BeginChoice {
            id,
            options,
            description,
            allow_menu_toggle,
            respond_to,
        } => {
            set_cursor_hidden(stdout, state, true)?;
            clear_interactive(stdout, state)?;
            suspend_current(state);
            // Upload each option's (and the description's) image once; the placements that remain
            // are cheap to redraw on every keypress while navigating the choice.
            let description = match description {
                Some(d) => Some(send_image_transmits(stdout, &d)?.into_owned()),
                None => None,
            };
            let options = options
                .into_iter()
                .map(|o| send_image_transmits(stdout, &o).map(Cow::into_owned))
                .collect::<io::Result<Vec<_>>>()?;
            let keys = build_choice_keys(options.len());
            set_mode_and_redraw(
                state,
                frame_scheduler,
                Mode::Choice(ChoiceMode {
                    id,
                    description,
                    options,
                    keys,
                    allow_menu_toggle,
                    respond_to,
                }),
                FrameRequest::Immediate,
            );
        }
        UiCommand::CancelWidget { id } => {
            if mode_id(&state.mode) == Some(id) {
                // The visible widget was cancelled: clear it and reveal the next stacked one.
                clear_interactive(stdout, state)?;
                restore_suspended(stdout, state, frame_scheduler)?;
            } else {
                // A hidden widget was cancelled: just drop it from the stack, screen unchanged.
                state.suspended.retain(|m| mode_id(m) != Some(id));
            }
        }
        UiCommand::CancelInput => {
            clear_interactive(stdout, state)?;
            set_cursor_hidden(stdout, state, false)?;
            state.mode = Mode::Idle;
            state.suspended.clear();
            state.interactive_dirty = false;
        }
        UiCommand::EditText { text, respond_to } => {
            let result = edit_text_with_external_editor(stdout, state, &text);
            let result = result.map_err(|err| err.to_string());
            let _ = respond_to.send(result);
            redraw_output(stdout, state, true)?;
            request_interactive_redraw(state, frame_scheduler, FrameRequest::Immediate);
        }
        UiCommand::Shutdown => {}
    }
    Ok(())
}

fn handle_key(
    key: KeyEvent,
    state: &mut UiState,
    event_tx: &UnboundedSender<UiEvent>,
    stdout: &mut Stdout,
    frame_scheduler: &mut FrameScheduler,
) -> bool {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        let _ = event_tx.send(UiEvent::Quit);
        return true;
    }

    let mut effects = UiEffects::default();
    match std::mem::replace(&mut state.mode, Mode::Idle) {
        Mode::Idle => {
            if key.code == KeyCode::Esc {
                effects.cursor_hidden = Some(true);
                effects.clear_interactive = true;
                effects.events.push(UiEvent::ToggleMenu);
            }
            state.mode = Mode::Idle;
        }
        Mode::Search(mut search) => match key.code {
            KeyCode::Esc => {
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Input(InputMode {
                        id: search.id,
                        prompt_outline: search.prompt_outline,
                        prompt_inline: search.prompt_inline,
                        cursor: search.original.len(),
                        buffer: search.original,
                        history_nav: InputHistoryNav::Typing,
                        allow_menu_toggle: search.allow_menu_toggle,
                        respond_to: search.respond_to,
                    }),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Enter => {
                let cursor = search.buffer.len();
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Input(InputMode {
                        id: search.id,
                        prompt_outline: search.prompt_outline,
                        prompt_inline: search.prompt_inline,
                        buffer: search.buffer,
                        cursor,
                        history_nav: InputHistoryNav::Typing,
                        allow_menu_toggle: search.allow_menu_toggle,
                        respond_to: search.respond_to,
                    }),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Backspace => {
                let new_cursor = prev_char_index(&search.query, search.query_cursor);
                if new_cursor < search.query_cursor {
                    search
                        .query
                        .replace_range(new_cursor..search.query_cursor, "");
                    search.query_cursor = new_cursor;
                    refresh_search_match(&mut search, &state.history);
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Delete if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let next_cursor = next_word_index(&search.query, search.query_cursor);
                if next_cursor > search.query_cursor {
                    search
                        .query
                        .replace_range(search.query_cursor..next_cursor, "");
                    refresh_search_match(&mut search, &state.history);
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Delete => {
                let next_cursor = next_char_index(&search.query, search.query_cursor);
                if next_cursor > search.query_cursor {
                    search
                        .query
                        .replace_range(search.query_cursor..next_cursor, "");
                    refresh_search_match(&mut search, &state.history);
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Left => {
                search.query_cursor = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    prev_word_index(&search.query, search.query_cursor)
                } else {
                    prev_char_index(&search.query, search.query_cursor)
                };
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Right => {
                search.query_cursor = if key.modifiers.contains(KeyModifiers::CONTROL) {
                    next_word_index(&search.query, search.query_cursor)
                } else {
                    next_char_index(&search.query, search.query_cursor)
                };
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Home | KeyCode::Char('a')
                if key.code == KeyCode::Home || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                search.query_cursor = 0;
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::End | KeyCode::Char('e')
                if key.code == KeyCode::End || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                search.query_cursor = search.query.len();
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let new_cursor = prev_word_index(&search.query, search.query_cursor);
                if new_cursor < search.query_cursor {
                    search
                        .query
                        .replace_range(new_cursor..search.query_cursor, "");
                    search.query_cursor = new_cursor;
                    refresh_search_match(&mut search, &state.history);
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if search.query_cursor > 0 {
                    search.query.replace_range(0..search.query_cursor, "");
                    search.query_cursor = 0;
                    refresh_search_match(&mut search, &state.history);
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            _ if is_ctrl_shift_r(&key) => {
                let start = search
                    .match_index
                    .and_then(|i| i.checked_add(1))
                    .filter(|i| *i < state.history.len());
                search.match_index =
                    find_history_match_forward(&state.history, &search.query, start);
                if let Some(i) = search.match_index {
                    if let Some(entry) = state.history.get(i).cloned() {
                        search.buffer = entry;
                    }
                } else {
                    search.buffer = search.original.clone();
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            _ if is_ctrl_r(&key) => {
                let start = search.match_index.and_then(|i| i.checked_sub(1));
                search.match_index = find_history_match(&state.history, &search.query, start);
                if let Some(i) = search.match_index {
                    if let Some(entry) = state.history.get(i).cloned() {
                        search.buffer = entry;
                    }
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::PageUp => {
                let start = search.match_index.and_then(|i| i.checked_sub(1));
                search.match_index = find_history_match(&state.history, &search.query, start);
                if let Some(i) = search.match_index {
                    if let Some(entry) = state.history.get(i).cloned() {
                        search.buffer = entry;
                    }
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::PageDown => {
                let start = search
                    .match_index
                    .and_then(|i| i.checked_add(1))
                    .filter(|i| *i < state.history.len());
                search.match_index =
                    find_history_match_forward(&state.history, &search.query, start);
                if let Some(i) = search.match_index {
                    if let Some(entry) = state.history.get(i).cloned() {
                        search.buffer = entry;
                    }
                } else {
                    search.buffer = search.original.clone();
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                search.query.insert(search.query_cursor, c);
                search.query_cursor += c.len_utf8();
                refresh_search_match(&mut search, &state.history);
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Search(search),
                    FrameRequest::Immediate,
                );
            }
            _ => {
                state.mode = Mode::Search(search);
            }
        },
        Mode::Choice(choice) => {
            if key.code == KeyCode::Esc {
                effects.clear_interactive = true;
                if choice.allow_menu_toggle {
                    effects.events.push(UiEvent::ToggleMenu);
                }
                state.mode = Mode::Idle;
                let _ = apply_effects(stdout, state, event_tx, effects);
                return false;
            }
            if choice.options.is_empty() {
                state.mode = Mode::Choice(choice);
                let _ = apply_effects(stdout, state, event_tx, effects);
                return false;
            }
            if let KeyCode::Char(c) = key.code {
                let key_str = c.to_string();
                let selected = choice
                    .keys
                    .iter()
                    .position(|k| k == &key_str)
                    .or_else(|| choice.options.iter().position(|o| o == &key_str));
                if let Some(idx) = selected {
                    // Tear the widget off the screen BEFORE handing the answer back to the program.
                    // `respond_to.send` unblocks the runtime task (on another thread), which then runs
                    // the next task; if we sent first, that task (a `speak`, an output write, anything)
                    // could begin while this choice is still drawn. Clearing first guarantees nothing
                    // runs in the gap between "answered" and "no longer showing".
                    state.mode = Mode::Idle;
                    let _ = apply_effects(stdout, state, event_tx, effects);
                    let _ = clear_interactive(stdout, state);
                    let _ = restore_suspended(stdout, state, frame_scheduler);
                    let _ = choice.respond_to.send(idx);
                    return false;
                }
            }
            state.mode = Mode::Choice(choice);
        }
        Mode::Input(mut input) => {
            if key.code == KeyCode::Esc {
                // Escape throws the draft away and the task restarts from its `default`, so the
                // text is recorded as if submitted: Up then recovers a long input dismissed by
                // accident. Whitespace-only drafts are not worth a history slot.
                let draft = input.buffer.clone();
                if !draft.trim().is_empty() {
                    if let Some(path) = &state.history_path {
                        let _ = append_history(path, &draft);
                    }
                    promote_history_entry(&mut state.history, &draft);
                }
                if input.allow_menu_toggle {
                    effects.cursor_hidden = Some(true);
                }
                effects.clear_interactive = true;
                if input.allow_menu_toggle {
                    effects.events.push(UiEvent::ToggleMenu);
                }
                state.mode = Mode::Idle;
                let _ = apply_effects(stdout, state, event_tx, effects);
                return false;
            }

            let mut changed = false;
            let mut enter_typing = false;
            let mut cursor_only = false;
            match key.code {
                KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                    input.buffer.insert(input.cursor, '\n');
                    input.cursor += 1;
                    changed = true;
                    enter_typing = true;
                }
                KeyCode::Enter => {
                    let text = input.buffer.clone();
                    if let Some(path) = &state.history_path {
                        let _ = append_history(path, &text);
                    }
                    promote_history_entry(&mut state.history, &text);
                    // Clear the widget off the screen before unblocking the runtime (see the choice
                    // path above): the answer must not reach the program while the input is still
                    // drawn, or the next task could run over it.
                    effects.clear_interactive = true;
                    state.mode = Mode::Idle;
                    let _ = apply_effects(stdout, state, event_tx, effects);
                    let _ = restore_suspended(stdout, state, frame_scheduler);
                    let _ = input.respond_to.send(text);
                    return false;
                }
                KeyCode::Backspace => {
                    let new_cursor = prev_char_index(&input.buffer, input.cursor);
                    if new_cursor < input.cursor {
                        input.buffer.replace_range(new_cursor..input.cursor, "");
                        input.cursor = new_cursor;
                        changed = true;
                        enter_typing = true;
                    }
                }
                KeyCode::Delete if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let next = next_word_index(&input.buffer, input.cursor);
                    if next > input.cursor {
                        input.buffer.replace_range(input.cursor..next, "");
                        changed = true;
                        enter_typing = true;
                    }
                }
                KeyCode::Delete => {
                    let next = next_char_index(&input.buffer, input.cursor);
                    if next > input.cursor {
                        input.buffer.replace_range(input.cursor..next, "");
                        changed = true;
                        enter_typing = true;
                    }
                }
                KeyCode::Left => {
                    let new_cursor = if key.modifiers.contains(KeyModifiers::CONTROL) {
                        prev_word_index(&input.buffer, input.cursor)
                    } else {
                        prev_char_index(&input.buffer, input.cursor)
                    };
                    if new_cursor != input.cursor {
                        input.cursor = new_cursor;
                        changed = true;
                        cursor_only = true;
                    }
                }
                KeyCode::Right => {
                    let new_cursor = if key.modifiers.contains(KeyModifiers::CONTROL) {
                        next_word_index(&input.buffer, input.cursor)
                    } else {
                        next_char_index(&input.buffer, input.cursor)
                    };
                    if new_cursor != input.cursor {
                        input.cursor = new_cursor;
                        changed = true;
                        cursor_only = true;
                    }
                }
                KeyCode::Home => {
                    if input.cursor != 0 {
                        input.cursor = 0;
                        changed = true;
                        cursor_only = true;
                    }
                }
                KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let new_cursor = line_start_index(&input.buffer, input.cursor);
                    if input.cursor != new_cursor {
                        input.cursor = new_cursor;
                        changed = true;
                        cursor_only = true;
                    }
                }
                KeyCode::End => {
                    let new_cursor = input.buffer.len();
                    if input.cursor != new_cursor {
                        input.cursor = new_cursor;
                        changed = true;
                        cursor_only = true;
                    }
                }
                KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let new_cursor = line_end_index(
                        &input.buffer,
                        line_start_index(&input.buffer, input.cursor),
                    );
                    if input.cursor != new_cursor {
                        input.cursor = new_cursor;
                        changed = true;
                        cursor_only = true;
                    }
                }
                KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let new_cursor = prev_word_index(&input.buffer, input.cursor);
                    if new_cursor < input.cursor {
                        input.buffer.replace_range(new_cursor..input.cursor, "");
                        input.cursor = new_cursor;
                        changed = true;
                        enter_typing = true;
                    }
                }
                KeyCode::Up if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let new_cursor = move_cursor_vertical(&input.buffer, input.cursor, -1);
                    if new_cursor != input.cursor {
                        input.cursor = new_cursor;
                        changed = true;
                        cursor_only = true;
                    }
                }
                KeyCode::Up => {
                    if !state.history.is_empty() {
                        let (idx, stash) = match &input.history_nav {
                            InputHistoryNav::Typing => {
                                (state.history.len().saturating_sub(1), input.buffer.clone())
                            }
                            InputHistoryNav::Browsing { index, stash } => {
                                (index.saturating_sub(1), stash.clone())
                            }
                        };
                        if let Some(entry) = state.history.get(idx).cloned() {
                            input.buffer = entry;
                            input.cursor = input.buffer.len();
                            input.history_nav = InputHistoryNav::Browsing { index: idx, stash };
                            changed = true;
                        }
                    }
                }
                KeyCode::PageUp => {
                    if !state.history.is_empty() {
                        let (idx, stash) = match &input.history_nav {
                            InputHistoryNav::Typing => {
                                (state.history.len().saturating_sub(1), input.buffer.clone())
                            }
                            InputHistoryNav::Browsing { index, stash } => {
                                (index.saturating_sub(1), stash.clone())
                            }
                        };
                        if let Some(entry) = state.history.get(idx).cloned() {
                            input.buffer = entry;
                            input.cursor = input.buffer.len();
                            input.history_nav = InputHistoryNav::Browsing { index: idx, stash };
                            changed = true;
                        }
                    }
                }
                KeyCode::Down if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let new_cursor = move_cursor_vertical(&input.buffer, input.cursor, 1);
                    if new_cursor != input.cursor {
                        input.cursor = new_cursor;
                        changed = true;
                        cursor_only = true;
                    }
                }
                KeyCode::Down => {
                    let nav = std::mem::replace(&mut input.history_nav, InputHistoryNav::Typing);
                    match nav {
                        InputHistoryNav::Typing => {}
                        InputHistoryNav::Browsing { index, stash } => {
                            if index + 1 < state.history.len() {
                                let next_index = index + 1;
                                if let Some(entry) = state.history.get(next_index).cloned() {
                                    input.buffer = entry;
                                    input.cursor = input.buffer.len();
                                    input.history_nav = InputHistoryNav::Browsing {
                                        index: next_index,
                                        stash,
                                    };
                                    changed = true;
                                }
                            } else {
                                input.buffer = stash;
                                input.cursor = input.buffer.len();
                                changed = true;
                            }
                        }
                    }
                }
                KeyCode::PageDown => {
                    let nav = std::mem::replace(&mut input.history_nav, InputHistoryNav::Typing);
                    match nav {
                        InputHistoryNav::Typing => {}
                        InputHistoryNav::Browsing { index, stash } => {
                            if index + 1 < state.history.len() {
                                let next_index = index + 1;
                                if let Some(entry) = state.history.get(next_index).cloned() {
                                    input.buffer = entry;
                                    input.cursor = input.buffer.len();
                                    input.history_nav = InputHistoryNav::Browsing {
                                        index: next_index,
                                        stash,
                                    };
                                    changed = true;
                                }
                            } else {
                                input.buffer = stash;
                                input.cursor = input.buffer.len();
                                changed = true;
                            }
                        }
                    }
                }
                KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let original = input.buffer.clone();
                    let match_index = find_history_match(&state.history, "", None);
                    let buffer = match_index
                        .and_then(|i| state.history.get(i).cloned())
                        .unwrap_or_else(|| original.clone());
                    set_mode_and_redraw(
                        state,
                        frame_scheduler,
                        Mode::Search(SearchMode {
                            id: input.id,
                            prompt_outline: input.prompt_outline,
                            prompt_inline: input.prompt_inline,
                            buffer,
                            allow_menu_toggle: input.allow_menu_toggle,
                            respond_to: input.respond_to,
                            query: String::new(),
                            query_cursor: 0,
                            original,
                            match_index,
                        }),
                        FrameRequest::Immediate,
                    );
                    let _ = apply_effects(stdout, state, event_tx, effects);
                    return false;
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    input.buffer.insert(input.cursor, c);
                    input.cursor += c.len_utf8();
                    changed = true;
                    enter_typing = true;
                }
                _ => {}
            }
            if changed {
                if cursor_only {
                    state.mode = Mode::Input(input);
                    if try_move_active_cursor_only(stdout, state).unwrap_or(false) {
                        let _ = apply_effects(stdout, state, event_tx, effects);
                        return false;
                    }
                    request_interactive_redraw(state, frame_scheduler, FrameRequest::Immediate);
                    let _ = apply_effects(stdout, state, event_tx, effects);
                    return false;
                }
                if enter_typing {
                    input.history_nav = InputHistoryNav::Typing;
                }
                set_mode_and_redraw(
                    state,
                    frame_scheduler,
                    Mode::Input(input),
                    FrameRequest::Immediate,
                );
                let _ = apply_effects(stdout, state, event_tx, effects);
                return false;
            }
            state.mode = Mode::Input(input);
        }
    }
    let _ = apply_effects(stdout, state, event_tx, effects);
    false
}

/// Upload any image payloads in `text` to the terminal exactly once, returning the text with those
/// payloads stripped so only the cheap by-id placement escapes remain. Storing/replaying the
/// returned text (on resize, scroll, or every interactive frame) re-emits just the placement, not
/// the base64 — the image bytes are transmitted a single time. Borrows `text` unchanged when it
/// holds no graphics escape (the common path).
fn send_image_transmits<'a>(stdout: &mut Stdout, text: &'a str) -> io::Result<Cow<'a, str>> {
    match extract_image_transmits(text) {
        Some((transmit, visible)) => {
            if !transmit.is_empty() {
                write!(stdout, "{transmit}")?;
                stdout.flush()?;
            }
            Ok(Cow::Owned(visible))
        }
        None => Ok(Cow::Borrowed(text)),
    }
}

/// Extract a text's image transmits into `keep` (the transcript's retained image bytes) *without*
/// sending them now, returning the visible (placement + text) part. Used by a full repaint, which
/// clears the screen first and so must re-send the transmits *after* the clear (in `redraw_output`)
/// — sending them before would upload bytes the clear then frees, blanking the image.
fn keep_transmits<'a>(text: &'a str, keep: &mut String) -> Cow<'a, str> {
    match extract_image_transmits(text) {
        Some((transmit, visible)) => {
            if !transmit.is_empty() {
                keep.push_str(&transmit);
            }
            Cow::Owned(visible)
        }
        None => Cow::Borrowed(text),
    }
}

/// Like [`send_image_transmits`], but also appends the transmit to `keep` (the transcript's retained
/// image bytes) so a full repaint can re-send it. Used for transcript output, whose images are
/// transmitted once and would otherwise be lost when the terminal frees them (see `handle_resize`).
fn send_and_keep_transmits<'a>(
    stdout: &mut Stdout,
    text: &'a str,
    keep: &mut String,
) -> io::Result<Cow<'a, str>> {
    match extract_image_transmits(text) {
        Some((transmit, visible)) => {
            if !transmit.is_empty() {
                write!(stdout, "{transmit}")?;
                stdout.flush()?;
                keep.push_str(&transmit);
            }
            Ok(Cow::Owned(visible))
        }
        None => Ok(Cow::Borrowed(text)),
    }
}

fn write_output(
    stdout: &mut Stdout,
    state: &mut UiState,
    frame_scheduler: &mut FrameScheduler,
    text: &str,
) -> io::Result<()> {
    let text = send_and_keep_transmits(stdout, text, &mut state.output_transmits)?;
    let text = text.as_ref();
    state.output_raw.push_str(text);
    // Transcript invariant: output is append-only.
    // We only write output at the terminal cursor after clearing interactive rows,
    // never by moving to an arbitrary previously used cell.
    clear_interactive(stdout, state)?;
    append_wrapped_output(stdout, state, text)?;
    stdout.flush()?;
    request_interactive_redraw(state, frame_scheduler, FrameRequest::Coalesced);
    Ok(())
}

fn rebuild_wrapped_output(raw: &str, width: usize, stream: &mut WordWrapStream) -> String {
    *stream = WordWrapStream::default();
    let mut rendered = stream.push(raw, width);
    rendered.push_str(&stream.flush(width));
    rendered
}

/// Reprint the whole transcript with its last line anchored to the very bottom of the screen.
/// `resend_images` re-sends the images' one-time setup (pixel transmit + virtual placement) after
/// the `Clear`; pass `true` when the on-screen image data may be stale (a load/reload swapped the
/// output, or an external editor took over the screen), `false` for a cheap reposition where kitty
/// still holds the stored data behind the reprinted placeholder cells (no base64 re-upload).
fn redraw_output(stdout: &mut Stdout, state: &mut UiState, resend_images: bool) -> io::Result<()> {
    let width = terminal_width();
    let height = terminal_height();
    state.output = rebuild_wrapped_output(&state.output_raw, width, &mut state.output_stream);
    state.output_active_style = active_sgr_style(&state.output);
    state.output_row = terminal_bottom_row();
    state.output_col = 0;
    state.output_wrap_pending = false;
    execute!(
        stdout,
        Clear(ClearType::All),
        MoveTo(0, state.output_row as u16)
    )?;
    if resend_images && !state.output_transmits.is_empty() {
        write_terminal_text(stdout, &state.output_transmits)?;
    }
    write_terminal_text(stdout, &state.output)?;
    let end = advance_output_cursor(
        CursorState {
            row: state.output_row,
            col: 0,
            wrap_pending: false,
        },
        &state.output,
        width,
        height.saturating_sub(1),
    );
    state.output_row = end.row;
    state.output_col = end.col;
    state.output_wrap_pending = end.wrap_pending;
    stdout.flush()?;
    Ok(())
}

fn edit_text_with_external_editor(
    stdout: &mut Stdout,
    state: &mut UiState,
    text: &str,
) -> io::Result<String> {
    clear_interactive(stdout, state)?;
    set_cursor_hidden(stdout, state, false)?;
    execute!(stdout, PopKeyboardEnhancementFlags)?;
    stdout.flush()?;
    disable_raw_mode()?;

    let path = temp_edit_path();
    let result = (|| -> io::Result<String> {
        fs::write(&path, text)?;
        run_editor(&path)?;
        fs::read_to_string(&path)
    })();
    let _ = fs::remove_file(&path);

    let raw_result = enable_raw_mode();
    let _ = execute!(
        stdout,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    let _ = stdout.flush();
    raw_result?;
    result
}

fn temp_edit_path() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "interpolation-engine-edit-{}-{}.txt",
        std::process::id(),
        nonce
    ))
}

fn editor_commands() -> Vec<String> {
    let mut commands = Vec::new();
    for var in ["VISUAL", "EDITOR"] {
        if let Ok(value) = std::env::var(var) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                commands.push(trimmed.to_string());
            }
        }
    }
    commands.extend(["editor", "nano", "vi"].into_iter().map(str::to_string));
    commands
}

fn run_editor(path: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    for editor in editor_commands() {
        let status = Command::new("sh")
            .arg("-c")
            .arg(format!("exec {editor} \"$1\""))
            .arg("interpolation-engine-editor")
            .arg(path)
            .status();
        match status {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) if status.code() == Some(127) => missing.push(editor),
            Ok(status) => {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("editor command '{editor}' exited with {status}"),
                ));
            }
            Err(err) => {
                missing.push(format!("{editor} ({err})"));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("no editor found; tried {}", missing.join(", ")),
    ))
}

fn append_wrapped_output(stdout: &mut Stdout, state: &mut UiState, raw: &str) -> io::Result<()> {
    let width = terminal_width();
    let rendered = state.output_stream.push(raw, width);
    if !rendered.is_empty() {
        state.output.push_str(&rendered);
        append_terminal_text(stdout, state, &rendered)?;
    }
    Ok(())
}

fn flush_output(stdout: &mut Stdout, state: &mut UiState) -> io::Result<()> {
    let width = terminal_width();
    let rendered = state.output_stream.flush(width);
    if rendered.is_empty() {
        return Ok(());
    }
    clear_interactive(stdout, state)?;
    state.output.push_str(&rendered);
    append_terminal_text(stdout, state, &rendered)?;
    stdout.flush()?;
    Ok(())
}

fn refresh_search_match(search: &mut SearchMode, history: &[String]) {
    search.match_index = find_history_match(history, &search.query, None);
    if let Some(i) = search.match_index {
        if let Some(entry) = history.get(i).cloned() {
            search.buffer = entry;
        }
    } else {
        search.buffer = search.original.clone();
    }
}

fn handle_resize(
    state: &mut UiState,
    stdout: &mut Stdout,
    frame_scheduler: &mut FrameScheduler,
    rows: u16,
    cols: u16,
) -> io::Result<()> {
    let width = usize::from(cols).max(1);
    let height = usize::from(rows).max(1);
    let bottom_row = height.saturating_sub(1);

    // Resize invalidates terminal wrapping and previously painted overlay geometry.
    // Rebuild from the append-only transcript so output/input remain anchored and
    // deterministic regardless of where the terminal cursor moved during resize.
    state.overlay = None;
    state.output_row = bottom_row;
    state.output_col = 0;
    state.output_wrap_pending = false;

    execute!(stdout, Clear(ClearType::All), MoveTo(0, bottom_row as u16))?;

    if !state.output_raw.is_empty() {
        // Re-transmit the transcript's image bytes before replaying their placements: the `Clear`
        // above removed the on-screen placements, and the terminal may have freed the image data
        // once nothing referenced it, so a placement-only redraw would show blanks.
        if !state.output_transmits.is_empty() {
            write_terminal_text(stdout, &state.output_transmits)?;
        }
        state.output = rebuild_wrapped_output(&state.output_raw, width, &mut state.output_stream);
        state.output_active_style = active_sgr_style(&state.output);
        write_terminal_text(stdout, &state.output)?;
        let end = advance_output_cursor(
            CursorState {
                row: bottom_row,
                col: 0,
                wrap_pending: false,
            },
            &state.output,
            width,
            bottom_row,
        );
        state.output_row = end.row;
        state.output_col = end.col;
        state.output_wrap_pending = end.wrap_pending;
    }

    let hide_cursor = matches!(state.mode, Mode::Choice(_));
    set_cursor_hidden(stdout, state, hide_cursor)?;
    stdout.flush()?;
    request_interactive_redraw(state, frame_scheduler, FrameRequest::Immediate);
    Ok(())
}

fn request_interactive_redraw(
    state: &mut UiState,
    frame_scheduler: &mut FrameScheduler,
    request: FrameRequest,
) {
    if matches!(state.mode, Mode::Idle) {
        return;
    }
    state.interactive_dirty = true;
    frame_scheduler.request(request);
}

fn set_mode_and_redraw(
    state: &mut UiState,
    frame_scheduler: &mut FrameScheduler,
    mode: Mode,
    request: FrameRequest,
) {
    state.mode = mode;
    request_interactive_redraw(state, frame_scheduler, request);
}

/// The widget id of the visible interactive mode, if any.
fn mode_id(mode: &Mode) -> Option<u64> {
    match mode {
        Mode::Input(m) => Some(m.id),
        Mode::Search(m) => Some(m.id),
        Mode::Choice(m) => Some(m.id),
        Mode::Idle => None,
    }
}

/// Push the visible interactive widget onto the suspend stack so a newly-invoked one can take the
/// screen without cancelling it. A no-op when nothing interactive is visible.
fn suspend_current(state: &mut UiState) {
    let current = std::mem::replace(&mut state.mode, Mode::Idle);
    if !matches!(current, Mode::Idle) {
        state.suspended.push(current);
    }
}

/// Make the most-recently-suspended widget visible again (or go idle if the stack is empty). The
/// caller is responsible for having cleared the departing widget's overlay first.
fn restore_suspended(
    stdout: &mut Stdout,
    state: &mut UiState,
    frame_scheduler: &mut FrameScheduler,
) -> io::Result<()> {
    match state.suspended.pop() {
        Some(mode) => {
            set_cursor_hidden(stdout, state, matches!(mode, Mode::Choice(_)))?;
            set_mode_and_redraw(state, frame_scheduler, mode, FrameRequest::Immediate);
        }
        None => {
            // Nothing left to show: go idle, leaving the cursor as the departing widget left it
            // (matches the pre-stacking resolve behaviour).
            state.mode = Mode::Idle;
            state.interactive_dirty = false;
        }
    }
    Ok(())
}

fn set_cursor_hidden(stdout: &mut Stdout, state: &mut UiState, hidden: bool) -> io::Result<()> {
    if state.cursor_hidden == hidden {
        return Ok(());
    }
    if hidden {
        execute!(stdout, Hide)?;
    } else {
        execute!(stdout, Show)?;
    }
    state.cursor_hidden = hidden;
    Ok(())
}

fn apply_effects(
    stdout: &mut Stdout,
    state: &mut UiState,
    event_tx: &UnboundedSender<UiEvent>,
    effects: UiEffects,
) -> io::Result<()> {
    if let Some(hidden) = effects.cursor_hidden {
        set_cursor_hidden(stdout, state, hidden)?;
    }
    if effects.clear_interactive {
        clear_interactive(stdout, state)?;
    }
    let mut wrote_terminal = false;
    for text in effects.terminal_writes {
        append_terminal_text(stdout, state, &text)?;
        wrote_terminal = true;
    }
    if wrote_terminal {
        stdout.flush()?;
    }
    for event in effects.events {
        let _ = event_tx.send(event);
    }
    Ok(())
}

fn append_terminal_text(stdout: &mut Stdout, state: &mut UiState, text: &str) -> io::Result<()> {
    let width = terminal_width();
    let height = terminal_height();
    apply_pending_wrap_before_output_write(stdout, state, text)?;
    write_terminal_text(stdout, text)?;
    update_active_sgr_style(&mut state.output_active_style, text);
    let end = advance_output_cursor(
        CursorState {
            row: state.output_row,
            col: state.output_col,
            wrap_pending: state.output_wrap_pending,
        },
        text,
        width,
        height.saturating_sub(1),
    );
    state.output_row = end.row;
    state.output_col = end.col;
    state.output_wrap_pending = end.wrap_pending;
    Ok(())
}

fn draw_interactive_if_due(
    stdout: &mut Stdout,
    state: &mut UiState,
    frame_scheduler: &mut FrameScheduler,
) -> io::Result<()> {
    if !state.interactive_dirty {
        return Ok(());
    }
    let now = Instant::now();
    if !frame_scheduler.should_draw(now) {
        return Ok(());
    }

    // Codex-style rule: mutate state in handlers, render from one place.
    // This avoids interleaving direct drawing from multiple call paths.
    match &state.mode {
        Mode::Input(_) | Mode::Search(_) => render_input(stdout, state)?,
        Mode::Choice(_) => render_choice(stdout, state)?,
        Mode::Idle => {
            state.interactive_dirty = false;
            frame_scheduler.mark_emitted(now);
            return Ok(());
        }
    }
    state.interactive_dirty = false;
    frame_scheduler.mark_emitted(now);
    Ok(())
}

fn apply_pending_wrap_before_output_write(
    stdout: &mut Stdout,
    state: &mut UiState,
    text: &str,
) -> io::Result<()> {
    if !state.output_wrap_pending {
        return Ok(());
    }
    // Correctness rule: if output previously ended in terminal autowrap-pending state,
    // then the next printable grapheme must start on the following line. Drawing and
    // clearing overlays loses that terminal-internal pending bit, so we materialize the
    // same effect once before the next printable byte sequence.
    match first_output_action(text) {
        FirstOutputAction::Printable => {
            write_terminal_text(stdout, "\n")?;
            let bottom_row = terminal_height().saturating_sub(1);
            state.output_row = state.output_row.saturating_add(1).min(bottom_row);
            state.output_col = 0;
            state.output_wrap_pending = false;
        }
        FirstOutputAction::NewlineOrCarriageReturn => {
            state.output_wrap_pending = false;
        }
        FirstOutputAction::None => {}
    }
    Ok(())
}

fn clear_interactive(stdout: &mut Stdout, state: &mut UiState) -> io::Result<()> {
    let Some(overlay) = state.overlay.take() else {
        return Ok(());
    };
    debug_assert!(overlay.rows > 0);
    debug_assert!(overlay.cursor_row < overlay.rows);
    execute!(stdout, MoveTo(0, overlay.top_row))?;
    for row in 0..overlay.rows {
        execute!(stdout, Clear(ClearType::CurrentLine))?;
        if row + 1 < overlay.rows {
            execute!(stdout, MoveDown(1), MoveToColumn(0))?;
        }
    }
    execute!(stdout, MoveTo(overlay.return_col, overlay.return_row))?;
    state.output_row = overlay.return_row as usize;
    state.output_col = overlay.return_col as usize;
    state.output_wrap_pending = overlay.return_wrap_pending;
    if !state.output_active_style.is_empty() {
        write_terminal_text(stdout, &state.output_active_style)?;
    }
    stdout.flush()?;
    Ok(())
}

fn clear_overlay_rows(stdout: &mut Stdout, top_row: u16, rows: usize) -> io::Result<()> {
    execute!(stdout, MoveTo(0, top_row))?;
    for row in 0..rows {
        execute!(stdout, Clear(ClearType::CurrentLine))?;
        if row + 1 < rows {
            execute!(stdout, MoveDown(1), MoveToColumn(0))?;
        }
    }
    execute!(stdout, MoveTo(0, top_row))?;
    Ok(())
}

/// The row a bottom-anchored widget of `rows` lines starts on: the widget always occupies the last
/// `rows` rows of the screen, so its output must sit at `top_row - 1` and above.
fn widget_top_row(rows: usize, height: usize) -> u16 {
    height.saturating_sub(rows) as u16
}

/// Scroll the transcript up by `shift` rows using real bottom-row linefeeds. Correctness rule: never
/// move transcript by synthetic scroll sequences because those do not consistently become terminal
/// scrollback; forcing linefeeds on the bottom row hands scrolled-off lines to the terminal's native
/// history. Updates `output_row` to match.
fn scroll_output_up(stdout: &mut Stdout, state: &mut UiState, shift: usize, height: usize) -> io::Result<()> {
    if shift == 0 {
        return Ok(());
    }
    let bottom_row = height.saturating_sub(1) as u16;
    execute!(stdout, MoveTo(0, bottom_row))?;
    for _ in 0..shift {
        write_terminal_text(stdout, "\n")?;
    }
    state.output_row = state.output_row.saturating_sub(shift);
    Ok(())
}

/// Position the transcript for a bottom-anchored widget `rows` tall, returning the widget's
/// `(top_row, return_row, return_col, return_wrap_pending)`. Invariant: the widget occupies the last
/// `rows` rows and the transcript's last line sits immediately above it (or at the very bottom when
/// `rows == 0`). If the transcript currently sits too low (a previous, taller widget overlapped less)
/// it scrolls up; if it sits too high (a taller widget just shrank, leaving a gap) it is reprinted
/// at the bottom and scrolled up so it comes back *down* to meet the widget — the case a plain
/// scroll can't handle since a terminal can't un-scroll.
fn overlay_anchor(
    stdout: &mut Stdout,
    state: &mut UiState,
    rows: usize,
    width: usize,
    height: usize,
) -> io::Result<(u16, u16, u16, bool)> {
    let top_row = widget_top_row(rows, height);
    let target = top_row as i64 - 1; // row the transcript's last line should land on
    let cur = state.output_row as i64;
    if cur > target {
        scroll_output_up(stdout, state, (cur - target) as usize, height)?;
    } else if cur < target {
        // Bring the transcript back down. Reprint it anchored to the very bottom (no image re-upload:
        // kitty keeps the stored data behind the reprinted placeholder cells), then scroll it up by
        // the widget height so its last line lands on `target`.
        redraw_output(stdout, state, false)?;
        scroll_output_up(stdout, state, rows, height)?;
    }
    let return_col = state.output_col.min(width.saturating_sub(1)) as u16;
    let return_row = state.output_row as u16;
    execute!(stdout, MoveTo(return_col, return_row))?;
    Ok((top_row, return_row, return_col, state.output_wrap_pending))
}

fn terminal_bottom_row() -> usize {
    terminal_height().saturating_sub(1)
}

fn terminal_size() -> (usize, usize) {
    let stdout = io::stdout();
    let fd = stdout.as_raw_fd();
    let mut winsize = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // PTY sizing needs to match the actual terminal buffer, not crossterm's cached idea
    // of it. Querying TIOCGWINSZ directly keeps wrapping and bottom anchoring aligned
    // with what the terminal will really display.
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut winsize) } == 0;
    if ok && winsize.ws_col > 0 && winsize.ws_row > 0 {
        (winsize.ws_col as usize, winsize.ws_row as usize)
    } else {
        (80, 24)
    }
}

fn terminal_width() -> usize {
    terminal_size().0.max(1)
}

fn terminal_height() -> usize {
    terminal_size().1.max(1)
}

fn render_input(stdout: &mut Stdout, state: &mut UiState) -> io::Result<()> {
    let (
        prompt_outline,
        prompt_inline,
        buffer,
        cursor,
        info_text,
        info_cursor_text,
        allow_row_update,
        cursor_in_info,
    ) = match &state.mode {
        Mode::Input(input) => (
            input.prompt_outline.clone(),
            input.prompt_inline.clone(),
            input.buffer.clone(),
            input.cursor,
            String::new(),
            String::new(),
            true,
            false,
        ),
        Mode::Search(search) => {
            let query_cursor = search.query_cursor.min(search.query.len());
            (
                search.prompt_outline.clone(),
                search.prompt_inline.clone(),
                search.buffer.clone(),
                query_cursor,
                format!("reverse-i-search: {}", search.query),
                format!("reverse-i-search: {}", &search.query[..query_cursor]),
                false,
                true,
            )
        }
        _ => return Ok(()),
    };
    if allow_row_update
        && try_update_input_row(
            stdout,
            state,
            &prompt_outline,
            &prompt_inline,
            &buffer,
            cursor,
        )?
    {
        return Ok(());
    }
    set_cursor_hidden(stdout, state, true)?;
    clear_interactive(stdout, state)?;
    let width = terminal_width();
    let height = terminal_height();
    let mut raw = String::new();
    if !info_text.is_empty() {
        raw.push_str(&info_text);
        raw.push('\n');
    }
    if !prompt_outline.is_empty() {
        raw.push_str(&prompt_outline);
        raw.push('\n');
    }
    let cursor_index = if cursor_in_info {
        info_cursor_text.len()
    } else {
        raw.len() + prompt_inline.len() + cursor.min(buffer.len())
    };
    raw.push_str(&prompt_inline);
    raw.push_str(&buffer);
    let layout = layout_text_wordwise(&raw, width);
    let (cursor_row, cursor_col) = layout.cursor_position(cursor_index);
    let rows = layout.rows().max(1);
    let (top_row, return_row, return_col, return_wrap_pending) =
        overlay_anchor(stdout, state, rows, width, height)?;

    // The overlay sits directly below the transcript; clearing and redrawing always
    // touches the same terminal rows while output continues above it.
    clear_overlay_rows(stdout, top_row, rows)?;
    execute!(stdout, MoveTo(0, top_row))?;
    write_terminal_text(
        stdout,
        &format!("{}{}{}", ansi_yellow(), layout.rendered(), ansi_reset()),
    )?;
    execute!(
        stdout,
        MoveTo(cursor_col as u16, top_row.saturating_add(cursor_row as u16))
    )?;
    set_cursor_hidden(stdout, state, false)?;
    state.overlay = Some(Overlay::new(
        top_row,
        rows,
        cursor_row,
        return_row,
        return_col,
        return_wrap_pending,
    ));
    stdout.flush()?;
    Ok(())
}

fn try_move_active_cursor_only(stdout: &mut Stdout, state: &mut UiState) -> io::Result<bool> {
    let (
        prompt_outline,
        prompt_inline,
        buffer,
        cursor,
        info_text,
        info_cursor_text,
        cursor_in_info,
    ) = match &state.mode {
        Mode::Input(input) => (
            input.prompt_outline.clone(),
            input.prompt_inline.clone(),
            input.buffer.clone(),
            input.cursor,
            String::new(),
            String::new(),
            false,
        ),
        Mode::Search(search) => {
            let query_cursor = search.query_cursor.min(search.query.len());
            (
                search.prompt_outline.clone(),
                search.prompt_inline.clone(),
                search.buffer.clone(),
                query_cursor,
                format!("reverse-i-search: {}", search.query),
                format!("reverse-i-search: {}", &search.query[..query_cursor]),
                true,
            )
        }
        _ => return Ok(false),
    };

    let Some(overlay) = state.overlay.as_ref() else {
        return Ok(false);
    };
    let overlay_rows = overlay.rows;
    let overlay_top_row = overlay.top_row;

    let width = terminal_width();
    let height = terminal_height();
    let mut raw = String::new();
    if !info_text.is_empty() {
        raw.push_str(&info_text);
        raw.push('\n');
    }
    if !prompt_outline.is_empty() {
        raw.push_str(&prompt_outline);
        raw.push('\n');
    }
    let cursor_index = if cursor_in_info {
        info_cursor_text.len()
    } else {
        raw.len() + prompt_inline.len() + cursor.min(buffer.len())
    };
    raw.push_str(&prompt_inline);
    raw.push_str(&buffer);

    let layout = layout_text_wordwise(&raw, width);
    let (cursor_row, cursor_col) = layout.cursor_position(cursor_index);
    let rows = layout.rows().max(1);
    let top_row = widget_top_row(rows, height);
    if overlay_rows != rows || overlay_top_row != top_row {
        return Ok(false);
    }

    execute!(
        stdout,
        MoveTo(cursor_col as u16, top_row.saturating_add(cursor_row as u16))
    )?;
    set_cursor_hidden(stdout, state, false)?;
    if let Some(overlay) = state.overlay.as_mut() {
        overlay.cursor_row = cursor_row;
    }
    stdout.flush()?;
    Ok(true)
}

fn try_update_input_row(
    stdout: &mut Stdout,
    state: &mut UiState,
    prompt_outline: &str,
    prompt_inline: &str,
    buffer: &str,
    cursor: usize,
) -> io::Result<bool> {
    let Some(overlay) = state.overlay.as_ref() else {
        return Ok(false);
    };
    let overlay_rows = overlay.rows;
    let overlay_top_row = overlay.top_row;
    let width = terminal_width();
    let term_height = terminal_height() as u16;
    let prefix = if prompt_outline.is_empty() {
        String::new()
    } else {
        format!("{prompt_outline}\n")
    };
    let prefix_layout = layout_text_wordwise(&prefix, width);
    let (edit_row, edit_col) = prefix_layout.cursor_position(prefix.len());
    if edit_col != 0 {
        return Ok(false);
    }
    let editable_text = format!("{prompt_inline}{buffer}");
    let editable_layout = layout_text_wordwise(&editable_text, width);
    let line_rows = editable_layout.rows().saturating_sub(1);
    let (_, end_col) = editable_layout.cursor_position(editable_text.len());
    let (cursor_rows, cursor_col) =
        editable_layout.cursor_position(prompt_inline.len() + cursor.min(buffer.len()));
    let total_rows = edit_row.saturating_add(editable_layout.rows());
    if overlay_rows != total_rows {
        return Ok(false);
    }
    let y = overlay_top_row.saturating_add(edit_row as u16);
    let cursor_abs_row = edit_row.saturating_add(cursor_rows);
    let cursor_y = overlay_top_row.saturating_add(cursor_abs_row as u16);

    // Fast path is valid when the overlay height is unchanged. In that case the output
    // area above it is untouched, so rewriting only the editable block is equivalent to a
    // full redraw but avoids repainting the whole visible output tail.
    if y.saturating_add(line_rows as u16) >= term_height {
        return Ok(false);
    }
    if y.saturating_add(line_rows as u16) == term_height.saturating_sub(1) && end_col == 0 {
        // Avoid the bottom-edge exact-fit case in incremental mode. A full redraw keeps
        // the wrapped cursor position deterministic when the editable block lands there.
        return Ok(false);
    }

    set_cursor_hidden(stdout, state, true)?;
    for row in 0..=line_rows {
        execute!(stdout, MoveTo(0, y.saturating_add(row as u16)))?;
        execute!(stdout, Clear(ClearType::CurrentLine))?;
    }
    execute!(stdout, MoveTo(0, y))?;
    write_terminal_text(
        stdout,
        &format!(
            "{}{}{}",
            ansi_yellow(),
            editable_layout.rendered(),
            ansi_reset()
        ),
    )?;
    execute!(stdout, MoveTo(cursor_col as u16, cursor_y))?;
    if let Some(overlay) = state.overlay.as_mut() {
        overlay.cursor_row = cursor_abs_row;
    }
    set_cursor_hidden(stdout, state, false)?;
    stdout.flush()?;
    Ok(true)
}

fn render_choice(stdout: &mut Stdout, state: &mut UiState) -> io::Result<()> {
    let (description, options, keys) = match &state.mode {
        Mode::Choice(choice) => (
            choice.description.clone(),
            choice.options.clone(),
            choice.keys.clone(),
        ),
        _ => return Ok(()),
    };

    set_cursor_hidden(stdout, state, true)?;
    clear_interactive(stdout, state)?;
    let width = terminal_width();
    let height = terminal_height();
    let lines = choice_lines(description.as_deref(), &options, &keys);
    let plain = lines.join("\n");
    let layout = layout_text_wordwise(&plain, width);
    let rows = layout.rows().max(1);
    let (top_row, return_row, return_col, return_wrap_pending) =
        overlay_anchor(stdout, state, rows, width, height)?;
    clear_overlay_rows(stdout, top_row, rows)?;
    execute!(stdout, MoveTo(0, top_row))?;
    if !plain.is_empty() {
        write_terminal_text(
            stdout,
            &format!("{}{}{}", ansi_yellow(), layout.rendered(), ansi_reset()),
        )?;
    }
    stdout.flush()?;
    let cursor_row = rows.saturating_sub(1);
    state.overlay = Some(Overlay::new(
        top_row,
        rows,
        cursor_row,
        return_row,
        return_col,
        return_wrap_pending,
    ));
    Ok(())
}

fn split_prompt(prompt: &str) -> (String, String) {
    if let Some((left, right)) = prompt.rsplit_once('\n') {
        (left.to_string(), right.to_string())
    } else {
        (String::new(), prompt.to_string())
    }
}

fn choice_lines(description: Option<&str>, options: &[String], keys: &[String]) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(desc) = description.filter(|s| !s.is_empty()) {
        lines.push(desc.to_string());
    }
    for (i, option) in options.iter().enumerate() {
        if let Some(key) = keys.get(i) {
            lines.push(format!("({key}) {option}"));
        }
    }
    lines
}

fn build_choice_keys(n: usize) -> Vec<String> {
    let mut keys = Vec::new();
    if n <= 9 {
        for i in 1..=n {
            keys.push(i.to_string());
        }
    } else {
        for i in 0..n {
            keys.push(((b'a' + i as u8) as char).to_string());
        }
    }
    keys
}

fn prev_char_index(text: &str, cursor: usize) -> usize {
    if cursor == 0 {
        return 0;
    }
    let mut prev = 0;
    for (i, _) in text.char_indices() {
        if i >= cursor {
            break;
        }
        prev = i;
    }
    prev
}

fn next_char_index(text: &str, cursor: usize) -> usize {
    for (i, _) in text.char_indices() {
        if i > cursor {
            return i;
        }
    }
    text.len()
}

fn prev_word_index(text: &str, cursor: usize) -> usize {
    if cursor == 0 {
        return 0;
    }
    let mut i = cursor;
    while i > 0 {
        let p = prev_char_index(text, i);
        if !char_at(text, p).is_whitespace() {
            break;
        }
        i = p;
    }
    if i == 0 {
        return 0;
    }
    let p = prev_char_index(text, i);
    let word = is_word_char(char_at(text, p));
    while i > 0 {
        let prev = prev_char_index(text, i);
        let ch = char_at(text, prev);
        if word && !is_word_char(ch) {
            break;
        }
        if !word && ch.is_whitespace() {
            break;
        }
        i = prev;
    }
    i
}

fn next_word_index(text: &str, cursor: usize) -> usize {
    let mut i = cursor;
    if i >= text.len() {
        return text.len();
    }
    while i < text.len() {
        let ch = char_at(text, i);
        if !ch.is_whitespace() {
            break;
        }
        i = next_char_index(text, i);
    }
    if i >= text.len() {
        return text.len();
    }
    let word = is_word_char(char_at(text, i));
    while i < text.len() {
        let ch = char_at(text, i);
        if word && !is_word_char(ch) {
            break;
        }
        if !word && ch.is_whitespace() {
            break;
        }
        i = next_char_index(text, i);
    }
    i
}

fn move_cursor_vertical(text: &str, cursor: usize, delta: isize) -> usize {
    let current_start = line_start_index(text, cursor);
    let current_end = line_end_index(text, current_start);
    let desired_col = text[current_start..cursor.min(current_end)].chars().count();

    let target_start = if delta < 0 {
        if current_start == 0 {
            return cursor;
        }
        let prev_line_end = current_start.saturating_sub(1);
        line_start_index(text, prev_line_end)
    } else {
        if current_end >= text.len() {
            return cursor;
        }
        current_end.saturating_add(1)
    };
    let target_end = line_end_index(text, target_start);
    byte_index_at_char_column(text, target_start, target_end, desired_col)
}

fn line_start_index(text: &str, cursor: usize) -> usize {
    let cursor = cursor.min(text.len());
    text[..cursor].rfind('\n').map(|idx| idx + 1).unwrap_or(0)
}

fn line_end_index(text: &str, line_start: usize) -> usize {
    text[line_start..]
        .find('\n')
        .map(|offset| line_start + offset)
        .unwrap_or(text.len())
}

fn byte_index_at_char_column(text: &str, start: usize, end: usize, column: usize) -> usize {
    let mut byte_index = start;
    let mut remaining = column;
    for ch in text[start..end].chars() {
        if remaining == 0 {
            break;
        }
        byte_index += ch.len_utf8();
        remaining -= 1;
    }
    byte_index
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn char_at(text: &str, idx: usize) -> char {
    text[idx..].chars().next().unwrap_or('\0')
}

fn ansi_yellow() -> &'static str {
    "\x1b[33m"
}

fn ansi_reset() -> &'static str {
    "\x1b[0m"
}

fn active_sgr_style(text: &str) -> String {
    let mut active = String::new();
    update_active_sgr_style(&mut active, text);
    active
}

fn update_active_sgr_style(active: &mut String, text: &str) {
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            continue;
        }
        let Some('[') = chars.next() else {
            continue;
        };
        let mut seq = String::from("\x1b[");
        let mut final_byte = None;
        while let Some(next) = chars.next() {
            seq.push(next);
            if ('@'..='~').contains(&next) {
                final_byte = Some(next);
                break;
            }
        }
        if final_byte != Some('m') {
            continue;
        }
        if sgr_resets_all_attributes(&seq) {
            active.clear();
        } else {
            active.push_str(&seq);
        }
    }
}

fn sgr_resets_all_attributes(seq: &str) -> bool {
    let Some(body) = seq.strip_prefix("\x1b[").and_then(|s| s.strip_suffix('m')) else {
        return false;
    };
    body.is_empty() || body.split(';').all(|part| part.is_empty() || part == "0")
}

fn write_terminal_text(stdout: &mut Stdout, text: &str) -> io::Result<()> {
    let mut normalized = String::with_capacity(text.len() + 8);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if matches!(chars.peek(), Some('\n')) {
                    chars.next();
                }
                normalized.push('\r');
                normalized.push('\n');
            }
            '\n' => {
                normalized.push('\r');
                normalized.push('\n');
            }
            _ => normalized.push(ch),
        }
    }
    write!(stdout, "{normalized}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tokio::sync::mpsc::unbounded_channel;
    use tokio::sync::oneshot;

    fn make_state(mode: Mode) -> UiState {
        UiState {
            output_raw: String::new(),
            output_transmits: String::new(),
            output: String::new(),
            output_stream: WordWrapStream::default(),
            output_active_style: String::new(),
            output_row: 0,
            output_col: 0,
            mode,
            suspended: Vec::new(),
            overlay: None,
            history_path: None,
            history: vec!["go north".to_string(), "open door".to_string()],
            output_wrap_pending: false,
            interactive_dirty: false,
            cursor_hidden: false,
            output_epoch: 0,
        }
    }

    fn make_input_mode(
        buffer: &str,
        cursor: usize,
        allow_menu_toggle: bool,
    ) -> (Mode, oneshot::Receiver<String>) {
        let (tx, rx) = oneshot::channel();
        (
            Mode::Input(InputMode {
                id: 0,
                prompt_outline: String::new(),
                prompt_inline: "> ".to_string(),
                buffer: buffer.to_string(),
                cursor,
                history_nav: InputHistoryNav::Typing,
                allow_menu_toggle,
                respond_to: tx,
            }),
            rx,
        )
    }

    fn make_search_mode() -> (Mode, oneshot::Receiver<String>) {
        let (tx, rx) = oneshot::channel();
        (
            Mode::Search(SearchMode {
                id: 0,
                prompt_outline: String::new(),
                prompt_inline: "> ".to_string(),
                buffer: "open door".to_string(),
                allow_menu_toggle: true,
                respond_to: tx,
                query: "open".to_string(),
                query_cursor: 4,
                original: "look".to_string(),
                match_index: Some(1),
            }),
            rx,
        )
    }

    fn make_choice_mode(allow_menu_toggle: bool) -> (Mode, oneshot::Receiver<usize>) {
        let (tx, rx) = oneshot::channel();
        (
            Mode::Choice(ChoiceMode {
                id: 0,
                description: None,
                options: vec!["Save".to_string()],
                keys: vec!["1".to_string()],
                allow_menu_toggle,
                respond_to: tx,
            }),
            rx,
        )
    }

    fn make_search_mode_with(
        query: &str,
        query_cursor: usize,
        buffer: &str,
        original: &str,
        match_index: Option<usize>,
    ) -> (Mode, oneshot::Receiver<String>) {
        let (tx, rx) = oneshot::channel();
        (
            Mode::Search(SearchMode {
                id: 0,
                prompt_outline: String::new(),
                prompt_inline: "> ".to_string(),
                buffer: buffer.to_string(),
                allow_menu_toggle: true,
                respond_to: tx,
                query: query.to_string(),
                query_cursor,
                original: original.to_string(),
                match_index,
            }),
            rx,
        )
    }

    /// A description is shown as written. A trailing newline used to be stripped, so a program
    /// could not put a blank line between its message and the options.
    #[test]
    fn choice_lines_keep_the_description_verbatim() {
        let lines = choice_lines(
            Some("status message\n"),
            &["Save".to_string(), "Quit".to_string()],
            &["1".to_string(), "2".to_string()],
        );
        assert_eq!(lines, vec!["status message\n", "(1) Save", "(2) Quit"]);
    }

    #[test]
    fn choice_lines_skip_empty_description() {
        let lines = choice_lines(None, &["Only".to_string()], &["1".to_string()]);
        assert_eq!(lines, vec!["(1) Only"]);
    }

    #[test]
    fn input_edit_keeps_non_idle_mode_when_redraw_requested() {
        let (mode, _rx) = make_input_mode("go", 2, true);
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('!'), KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(state.interactive_dirty);
        assert!(matches!(&state.mode, Mode::Input(_)));
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.buffer, "go!");
    }

    #[test]
    fn search_escape_returns_input_and_requests_redraw() {
        let (mode, _rx) = make_search_mode();
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(state.interactive_dirty);
        assert!(matches!(&state.mode, Mode::Input(_)));
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.buffer, "look");
    }

    #[test]
    fn input_escape_toggle_menu_does_not_request_redraw() {
        let (mode, _rx) = make_input_mode("go", 2, true);
        let mut state = make_state(mode);
        state.cursor_hidden = true;
        let (event_tx, mut event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(!state.interactive_dirty);
        assert!(matches!(&state.mode, Mode::Idle));
        assert!(state.cursor_hidden);
        let event = event_rx.try_recv().expect("expected toggle menu event");
        assert!(matches!(event, UiEvent::ToggleMenu));
    }

    #[test]
    fn choice_select_does_not_request_redraw() {
        let (mode, _rx) = make_choice_mode(true);
        let mut state = make_state(mode);
        state.cursor_hidden = true;
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(!state.interactive_dirty);
        assert!(matches!(&state.mode, Mode::Idle));
        assert!(state.cursor_hidden);
    }

    #[test]
    fn search_escape_does_not_toggle_main_menu() {
        let (mode, _rx) = make_search_mode();
        let mut state = make_state(mode);
        let (event_tx, mut event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(event_rx.try_recv().is_err());
        assert!(matches!(&state.mode, Mode::Input(_)));
    }

    #[test]
    fn input_escape_without_menu_toggle_dismisses_without_event() {
        let (mode, _rx) = make_input_mode("go", 2, false);
        let mut state = make_state(mode);
        let (event_tx, mut event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(matches!(&state.mode, Mode::Idle));
        assert!(!state.interactive_dirty);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn submitting_input_writes_nothing_to_the_transcript() {
        // Output belongs to the program: `print` adds no trailing newline of its own, so answering
        // a prompt must not add one either. `output_row`/`output_col` are the transcript cursor —
        // unmoved means nothing was written.
        let (mode, rx) = make_input_mode("hello", 5, true);
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(matches!(&state.mode, Mode::Idle));
        assert_eq!(rx.blocking_recv().expect("answer delivered"), "hello");
        assert_eq!(state.output_row, 0, "submitting must not advance the transcript");
        assert_eq!(state.output_col, 0);
    }

    #[test]
    fn input_shift_enter_inserts_newline() {
        let (mode, _rx) = make_input_mode("go", 2, true);
        let mut state = make_state(mode);
        let (event_tx, mut event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(matches!(&state.mode, Mode::Input(_)));
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.buffer, "go\n");
        assert_eq!(input.cursor, 3);
        assert!(state.interactive_dirty);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn input_ctrl_n_does_not_insert_newline() {
        let (mode, _rx) = make_input_mode("go", 2, true);
        let mut state = make_state(mode);
        let (event_tx, mut event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(matches!(&state.mode, Mode::Input(_)));
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.buffer, "go");
        assert_eq!(input.cursor, 2);
        assert!(!state.interactive_dirty);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn input_ctrl_up_moves_to_previous_logical_line() {
        let (mode, _rx) = make_input_mode("alpha\nbeta\ngamma", 8, true);
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Up, KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.cursor, 2);
        assert!(state.interactive_dirty);
    }

    #[test]
    fn input_ctrl_down_moves_to_next_logical_line() {
        let (mode, _rx) = make_input_mode("short\nmuch longer\nend", 2, true);
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.cursor, 8);
        assert!(state.interactive_dirty);
    }

    #[test]
    fn input_page_up_browses_history_backwards() {
        let (mode, _rx) = make_input_mode("draft", 5, true);
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.buffer, "open door");
        assert_eq!(input.cursor, input.buffer.len());
    }

    #[test]
    fn input_page_down_browses_history_forward() {
        let (mode, _rx) = make_input_mode("open door", 9, true);
        let mut state = make_state(mode);
        let Mode::Input(input) = &mut state.mode else {
            panic!("expected input mode");
        };
        input.history_nav = InputHistoryNav::Browsing {
            index: 1,
            stash: "draft".to_string(),
        };
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.buffer, "draft");
        assert_eq!(input.cursor, input.buffer.len());
    }

    #[test]
    fn input_ctrl_a_moves_to_start_of_current_logical_line() {
        let (mode, _rx) = make_input_mode("alpha\nbeta\ngamma", 8, true);
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.cursor, 6);
        assert!(state.interactive_dirty);
    }

    #[test]
    fn input_ctrl_e_moves_to_end_of_current_logical_line() {
        let (mode, _rx) = make_input_mode("alpha\nbeta\ngamma", 7, true);
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.cursor, 10);
        assert!(state.interactive_dirty);
    }

    #[test]
    fn choice_escape_without_menu_toggle_dismisses_without_event() {
        let (mode, _rx) = make_choice_mode(false);
        let mut state = make_state(mode);
        state.cursor_hidden = true;
        let (event_tx, mut event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        assert!(matches!(&state.mode, Mode::Idle));
        assert!(!state.interactive_dirty);
        assert!(state.cursor_hidden);
        assert!(event_rx.try_recv().is_err());
    }

    #[test]
    fn terminal_effect_writes_advance_output_cursor_state() {
        let mut state = make_state(Mode::Idle);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let effects = UiEffects {
            terminal_writes: vec!["\n".to_string()],
            ..UiEffects::default()
        };
        apply_effects(&mut stdout, &mut state, &event_tx, effects).expect("effects applied");
        assert_eq!(state.output_row, 1);
        assert_eq!(state.output_col, 0);
        assert!(!state.output_wrap_pending);
    }

    #[test]
    fn search_ctrl_w_deletes_previous_word() {
        let (mode, _rx) = make_search_mode_with("open door", 9, "open door", "look", Some(1));
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Search(search) = &state.mode else {
            panic!("expected search mode");
        };
        assert_eq!(search.query, "open ");
        assert_eq!(search.query_cursor, 5);
        assert_eq!(search.buffer, "open door");
    }

    #[test]
    fn search_ctrl_delete_deletes_next_word() {
        let (mode, _rx) =
            make_search_mode_with("open door now", 5, "open door now", "look", Some(1));
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Search(search) = &state.mode else {
            panic!("expected search mode");
        };
        assert_eq!(search.query, "open  now");
        assert_eq!(search.query_cursor, 5);
        assert_eq!(search.buffer, "look");
        assert_eq!(search.match_index, None);
    }

    #[test]
    fn search_left_and_insert_edit_query_at_cursor() {
        let (mode, _rx) = make_search_mode_with("open", 2, "open door", "look", Some(1));
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Search(search) = &state.mode else {
            panic!("expected search mode");
        };
        assert_eq!(search.query, "opXen");
        assert_eq!(search.query_cursor, 3);
        assert_eq!(search.buffer, "look");
        assert_eq!(search.match_index, None);
    }

    #[test]
    fn search_ctrl_u_clears_query_prefix() {
        let (mode, _rx) = make_search_mode_with("open door", 9, "open door", "look", Some(1));
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Search(search) = &state.mode else {
            panic!("expected search mode");
        };
        assert_eq!(search.query, "");
        assert_eq!(search.query_cursor, 0);
        assert_eq!(search.buffer, "open door");
        assert_eq!(search.match_index, Some(1));
    }

    #[test]
    fn search_page_down_moves_to_newer_match() {
        let (mode, _rx) = make_search_mode_with("open", 4, "open chest", "look", Some(1));
        let mut state = make_state(mode);
        state.history = vec![
            "look".to_string(),
            "open door".to_string(),
            "open chest".to_string(),
        ];
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Search(search) = &state.mode else {
            panic!("expected search mode");
        };
        assert_eq!(search.match_index, Some(2));
        assert_eq!(search.buffer, "open chest");
    }

    #[test]
    fn search_ctrl_shift_r_moves_to_newer_match() {
        let (mode, _rx) = make_search_mode_with("open", 4, "open door", "look", Some(1));
        let mut state = make_state(mode);
        state.history = vec![
            "look".to_string(),
            "open door".to_string(),
            "open chest".to_string(),
        ];
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(
                KeyCode::Char('r'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Search(search) = &state.mode else {
            panic!("expected search mode");
        };
        assert_eq!(search.match_index, Some(2));
        assert_eq!(search.buffer, "open chest");
    }

    #[test]
    fn input_ctrl_delete_deletes_next_word() {
        let (mode, _rx) = make_input_mode("open door now", 5, true);
        let mut state = make_state(mode);
        let (event_tx, _event_rx) = unbounded_channel();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        let quit = handle_key(
            KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL),
            &mut state,
            &event_tx,
            &mut stdout,
            &mut frame_scheduler,
        );

        assert!(!quit);
        let Mode::Input(input) = &state.mode else {
            panic!("expected input mode");
        };
        assert_eq!(input.buffer, "open  now");
        assert_eq!(input.cursor, 5);
        assert!(state.interactive_dirty);
    }

    #[test]
    fn stale_write_after_set_output_is_ignored() {
        let mut state = make_state(Mode::Idle);
        state.output_epoch = 1;
        state.output = "committed".to_string();
        state.output_raw = "committed".to_string();
        let mut stdout = io::stdout();
        let mut frame_scheduler = FrameScheduler::default();

        handle_command(
            UiCommand::Write {
                epoch: 0,
                text: " stale".to_string(),
            },
            &mut state,
            &mut stdout,
            &mut frame_scheduler,
        )
        .expect("stale write ignored");

        assert_eq!(state.output, "committed");
        assert_eq!(state.output_raw, "committed");
    }

    #[test]
    fn update_active_sgr_style_tracks_restore_sequence() {
        let mut active = String::new();
        update_active_sgr_style(&mut active, "\x1b[1mBold");
        assert_eq!(active, "\x1b[1m");

        update_active_sgr_style(&mut active, "\x1b[90mThinking");
        assert_eq!(active, "\x1b[1m\x1b[90m");

        update_active_sgr_style(&mut active, "\x1b[39m");
        assert_eq!(active, "\x1b[1m\x1b[90m\x1b[39m");

        update_active_sgr_style(&mut active, "\x1b[m");
        assert!(active.is_empty());
    }

    #[test]
    fn active_sgr_style_preserves_combined_reset_and_style() {
        assert_eq!(active_sgr_style("\x1b[0;90mThinking"), "\x1b[0;90m");
        assert_eq!(active_sgr_style("\x1b[0;90mThinking\x1b[0m"), "");
    }

    #[test]
    fn keep_transmits_retains_image_setup_without_emitting_it() {
        // A full repaint (menu open) must NOT send the image setup before it clears the screen —
        // the clear happens first, then `redraw_output` re-sends the retained setup. `keep_transmits`
        // stashes the one-time `\x1b_G` setup (pixel transmit + virtual placement) in `keep` and
        // returns the reflowable text + placeholder cells.
        let transmit = format!("\x1b_Gi=1,a=t,f=24,s=1,v=1,q=2,m=0;{}\x1b\\", "QQQQ");
        let place = "\x1b_Ga=p,U=1,i=1,c=1,r=1,q=2\x1b\\";
        let cells = "\x1b[38;2;0;0;1m\u{10EEEE}\u{0305}\u{0305}\x1b[39m\n";
        let text = format!("look\n{transmit}{place}{cells}here");

        let mut keep = String::new();
        let visible = keep_transmits(&text, &mut keep);

        assert_eq!(keep, format!("{transmit}{place}"), "the setup must be retained for re-send");
        assert!(
            !visible.contains(",a=t") && !visible.contains("a=p"),
            "the visible part must not carry the one-time setup escapes"
        );
        assert_eq!(visible, format!("look\n{cells}here"), "text + placeholder cells stay visible");

        // No graphics escape -> borrowed unchanged, nothing retained.
        let mut keep2 = String::new();
        assert_eq!(keep_transmits("plain text", &mut keep2).as_ref(), "plain text");
        assert!(keep2.is_empty());
    }
}
