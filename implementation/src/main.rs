// The engine is allocation-heavy (interpolation, matching, replace, and parsing all churn small
// strings/maps), so swapping the global allocator to mimalloc is a large, broad speedup (30–65% on
// the hot data-path benchmarks) for one line.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use anyhow::Result;
use clap::Parser;
use interpolation_engine::model::{Program, ProgramLoadContext};
use interpolation_engine::{analyzer, parser, runtime};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "interpolation-engine")]
#[command(about = "Run an interpolation-engine program.", long_about = None)]
struct Args {
    /// Path to the .ie program file. Omit it (with --session) to attach to a running session.
    program: Option<PathBuf>,
    /// Extra positional arguments passed to the program and accessible via '{ARG1}', '{ARG2}', etc.
    #[arg(last = true)]
    program_arguments: Vec<String>,
    /// Specify a path to store log info at.
    #[arg(long)]
    log: Option<PathBuf>,
    /// Path to store input history at. (Reserved for future use)
    #[arg(long)]
    history: Option<PathBuf>,
    /// Optional directory to load inserts from when a key is not found in state['inserts'].
    #[arg(long = "inserts-dir")]
    inserts_dir: Option<PathBuf>,
    /// Run headless for an external agent: instead of the terminal UI, drive the program through a
    /// session FILE. It runs until it halts for input (user_input/user_choice/user_edit), recording
    /// the serialized state, full transcript, and pending request in FILE. Continue it with a second
    /// call: `interpolation-engine --session FILE --input "..."` (no program). See README "Agent mode".
    #[arg(long = "session")]
    session: Option<PathBuf>,
    /// Attach-only: deliver this answer to the session's pending input request, then block until
    /// the program next halts (or finishes) and print what it produced. Requires --session and no
    /// program. Omit --input to just read the current state (e.g. the first prompt).
    #[arg(long = "input")]
    input: Option<String>,
    /// Adds an "Edit Last Output (Pairs File)" item to the main menu, which opens the editor on the
    /// last finished `chat` — its messages plus the reply. If they come back changed, a JSONL row
    /// {chosen, rejected, generation_args, messages} is appended to this file. Interactive only.
    #[cfg(feature = "edit-pairs")]
    #[arg(long = "edit-pairs-file")]
    edit_pairs_file: Option<PathBuf>,
    /// Port for the local browser page that plays TTS audio (only used when the program speaks).
    #[cfg(feature = "audio")]
    #[arg(long = "audio-port", default_value_t = 8765)]
    audio_port: u16,
    /// Standalone TTS bring-up: load the models, synthesize the given text (or a default), write
    /// tts_selftest.wav, and exit. Runs outside the UI so it isolates the TTS engine.
    #[cfg(feature = "tts")]
    #[arg(long = "tts-selftest", value_name = "TEXT", num_args = 0..=1,
          default_missing_value = "This is a test of the interpolation engine text to speech.")]
    tts_selftest: Option<String>,
    /// Reference .wav to clone for --tts-selftest (required with --tts-selftest).
    #[cfg(feature = "tts")]
    #[arg(long = "tts-voice")]
    tts_voice: Option<PathBuf>,
    /// The reference clip's exact transcript for --tts-selftest (required with --tts-selftest).
    #[cfg(feature = "tts")]
    #[arg(long = "tts-transcript")]
    tts_transcript: Option<PathBuf>,
    /// Delivery direction for --tts-selftest, as `tts_instruction` gives it to `speak`.
    #[cfg(feature = "tts")]
    #[arg(long = "tts-instruction", default_value = "")]
    tts_instruction: String,
    /// Delivery rate for --tts-selftest, as `voice_speed` gives it to `speak`.
    #[cfg(feature = "tts")]
    #[arg(long = "tts-speed", default_value = "1")]
    tts_speed: f32,
}

impl Args {
    #[cfg(feature = "edit-pairs")]
    fn edit_pairs_file(&self) -> Option<PathBuf> {
        self.edit_pairs_file.clone()
    }

    #[cfg(not(feature = "edit-pairs"))]
    fn edit_pairs_file(&self) -> Option<PathBuf> {
        None
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // On a crash, still leave raw mode before the normal panic reporting. This covers panics
    // anywhere (UI thread or main). Images are Unicode placeholder cells in the transcript, so
    // they scroll away with the text like any output — nothing to tear down.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        interpolation_engine::ui::restore_terminal();
        default_hook(info);
    }));

    let args = Args::parse();

    // Standalone TTS bring-up: run the pipeline synchronously and exit, no UI.
    #[cfg(feature = "tts")]
    if let Some(text) = args.tts_selftest.as_deref() {
        let out = std::path::PathBuf::from("tts_selftest.wav");
        let voice = args
            .tts_voice
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--tts-selftest requires --tts-voice <reference.wav>"))?;
        if !(args.tts_speed.is_finite() && args.tts_speed > 0.0) {
            anyhow::bail!("--tts-speed must be a positive number");
        }
        let transcript = args.tts_transcript.as_deref().ok_or_else(|| {
            anyhow::anyhow!("--tts-selftest requires --tts-transcript <transcript.txt>")
        })?;
        return finish(interpolation_engine::tts::selftest(
            text,
            &voice.to_string_lossy(),
            &transcript.to_string_lossy(),
            &args.tts_instruction,
            args.tts_speed,
            &out,
        ));
    }

    if args.session.is_some() && args.edit_pairs_file().is_some() {
        anyhow::bail!(
            "--edit-pairs-file needs the main menu, which agent mode has no equivalent of; \
             it cannot be combined with --session."
        );
    }

    // Continue / peek: no program, just a --session to drive. This is the "second shell call".
    // The program to resume is recorded in the session itself.
    if args.program.is_none() {
        let Some(session) = args.session.clone() else {
            eprintln!("Error: specify a program to run, or --session DIR (with optional --input) to continue/peek.");
            return Ok(());
        };
        // No --input: just show the current transcript and pending request.
        if args.input.is_none() {
            return runtime::agent_peek(&session);
        }
        let Some((program_path, prog_args)) = runtime::session_program(&session) else {
            anyhow::bail!("no session to continue at {}", session.display());
        };
        let (mut program, load_ctx) = load(&program_path, args.inserts_dir.clone())?;
        return finish(
            runtime::run_program(
                &mut program,
                &load_ctx,
                &prog_args,
                runtime::RuntimeOptions {
                    agent_mode: true,
                    session_path: Some(session),
                    agent_input: args.input.clone(),
                    log_path: args.log,
                    history_path: args.history,
                    edit_pairs_path: None,
                    #[cfg(feature = "audio")]
                    audio_port: args.audio_port,
                },
            )
            .await,
        );
    }

    if args.input.is_some() {
        anyhow::bail!("--input continues a session; it cannot be combined with a program path.");
    }

    let program_path = args.program.clone().unwrap();
    let (mut program, load_ctx) = load(&program_path, args.inserts_dir.clone())?;

    let agent_mode = args.session.is_some();
    // Starting a program in a session begins fresh: discard any stale session in that directory so
    // we don't accidentally resume an unrelated run.
    if let Some(session) = &args.session {
        runtime::reset_session(session);
    }

    finish(
        runtime::run_program(
            &mut program,
            &load_ctx,
            &args.program_arguments,
            runtime::RuntimeOptions {
                agent_mode,
                session_path: args.session.clone(),
                agent_input: None,
                edit_pairs_path: args.edit_pairs_file(),
                log_path: args.log,
                history_path: args.history,
                #[cfg(feature = "audio")]
                audio_port: args.audio_port,
            },
        )
        .await,
    )
}

fn load(
    program_path: &PathBuf,
    inserts_dir: Option<PathBuf>,
) -> Result<(Program, ProgramLoadContext)> {
    let mut load_ctx = ProgramLoadContext::new(program_path.clone(), inserts_dir)?;
    let program: Program = parser::load_program(&mut load_ctx)?;
    analyzer::analyze_program(&program, &load_ctx)?;
    Ok((program, load_ctx))
}

fn finish(run_result: Result<()>) -> Result<()> {
    match run_result {
        Ok(()) => Ok(()),
        Err(err) => {
            if err.downcast_ref::<runtime::UserVisibleError>().is_some() {
                std::process::exit(1);
            }
            Err(err)
        }
    }
}
