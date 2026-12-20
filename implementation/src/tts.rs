//! Text-to-speech through **Breeze TTS 2**, run in-process by Breeze-TTS-2.cpp's `libbreeze`.
//!
//! The library is loaded at run time from `BREEZE_LIB_PATH` (default `libbreeze.so` on the library
//! search path), so the engine links nothing of it or of CUDA; `scripts/build-libbreeze.sh` builds
//! it, with `breeze/breeze-tts-2-cpp.patch` applied. The model is one GGUF file, downloaded into the
//! cache on first use.
//!
//! A voice is a reference clip, `voice_sample_path`, plus the file holding its exact transcript,
//! `voice_transcript_path`; the pair is encoded once. A `tts_instruction`, when given, directs the
//! delivery (e.g. "A tense, barely audible whisper."); without one the clone reads plainly.
//! `voice_speed` time-stretches the audio as it streams (`crate::stretch`). Each chunk is generated
//! as the continuation of the one before it in the same session: Breeze sees the previous chunk's
//! text and generated codes as an earlier turn, so delivery carries across the seam. Text arrives as a
//! stream, is cut into sentence-ending chunks (`chunk_boundary`), rewritten into speakable words
//! (`crate::normalize`), and synthesized chunk by chunk, each chunk's audio streamed to the browser
//! player as it is generated.

use anyhow::{anyhow, Context, Result};
use libloading::Library;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::audio::{f32_to_i16, load_wav_24k, Playback, PlaybackHandle, SetOnDrop};
use crate::audio_web;

pub use crate::audio::SAMPLE_RATE;

/// Status/diagnostic sink for TTS. The `bool` is `is_error`. The runtime installs one that writes
/// everything to the `--log` file and echoes only errors to the terminal (info/progress stays in
/// the log). Without a sink installed we fall back to raw-mode-safe stderr so nothing is lost.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// Log file only (routine internal status).
    Info,
    /// Log file + terminal (user-facing progress, e.g. model downloads).
    Progress,
    /// Log file only, flagged as a warning: something is off but synthesis continues.
    Warn,
    /// Log file + terminal, flagged as an error.
    Error,
}

type LogSink = Box<dyn Fn(&str, LogLevel) + Send + Sync>;
static LOG_SINK: OnceLock<LogSink> = OnceLock::new();

pub fn set_log_sink(sink: LogSink) {
    let _ = LOG_SINK.set(sink);
}

fn emit(msg: &str, level: LogLevel) {
    // A failure also goes to the audio page, the listener there being the one left waiting for
    // sound, and ends whatever progress it was showing.
    if matches!(level, LogLevel::Error) {
        audio_web::set_status("");
        audio_web::set_error(msg.trim_start_matches("TTS: "));
    }
    match LOG_SINK.get() {
        Some(sink) => sink(msg, level),
        // No sink yet: `\r\n` so we don't stair-step if the UI already holds the terminal raw.
        None => eprint!("{msg}\r\n"),
    }
}

/// Routine status — log only.
fn tts_log(msg: impl AsRef<str>) {
    emit(msg.as_ref(), LogLevel::Info);
}

/// User-facing progress (downloads, load stages) — shown on the terminal and logged.
fn tts_progress(msg: impl AsRef<str>) {
    emit(msg.as_ref(), LogLevel::Progress);
}

/// A recoverable problem — logged prominently, but synthesis goes ahead anyway.
fn tts_warn(msg: impl AsRef<str>) {
    emit(msg.as_ref(), LogLevel::Warn);
}

/// A failure — log and terminal, since silent TTS failure is what makes "no audio" undiagnosable.
fn tts_err(msg: impl AsRef<str>) {
    emit(msg.as_ref(), LogLevel::Error);
}

/// Runs `f`, converting a panic into an `Err` so a panic in the ONNX pipeline (a bad tensor
/// name/shape → an `unwrap`/index) becomes a logged, named failure instead of a message lost to
/// stderr while the worker thread dies silently.
fn guard<T>(label: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(p) => Err(anyhow!("{label} panicked: {}", panic_message(&p))),
    }
}

fn panic_message(p: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

const LIB_ENV: &str = "BREEZE_LIB_PATH";
const MODEL_FILE: &str = "breeze-tts-2-f16.gguf";
/// Pinned to a commit of the GGUF repository, so the weights cannot change underneath the engine.
const MODEL_URL: &str = "https://huggingface.co/HoppouAI/Breeze-TTS-2.cpp/resolve/\
                         e4fae6493ffb8bbeacc402d1b36f18dfa18fc8d5/breeze-tts-2-f16.gguf";
const MODEL_CACHE_SUBDIR: &str = "breeze-tts-2";
const MODEL_DIR_ENV: &str = "IE_TTS_MODEL_DIR";

/// Classifier-free guidance applied when a `tts_instruction` is given: the setting of the directed
/// samples that won blind listening. Without an instruction the clone runs unguided (1.0).
const INSTRUCTION_CFG_SCALE: f32 = 4.0;

/// Reference clips outside this range clone worse; they still work, so it is only logged.
const REF_SECONDS: std::ops::RangeInclusive<f64> = 5.0..=15.0;

/// `breeze_request` from `breeze.h`; field order and types must match it exactly.
#[repr(C)]
struct BreezeRequest {
    text: *const c_char,
    instruction: *const c_char,
    ref_text: *const c_char,
    ref_audio: *const f32,
    ref_audio_len: c_int,
    cfg_scale: f32,
    seed: c_int,
    max_new_tokens: c_int,
    split_chars: c_int,
    temperature: f32,
    top_k: c_int,
    top_p: f32,
    repetition_penalty: f32,
    voice: *const c_void,
    previous: *const c_void,
    spoken: *mut *mut c_void,
}

type AudioCallback = unsafe extern "C" fn(*const f32, c_int, *mut c_void) -> c_int;
type LogCallback = unsafe extern "C" fn(c_int, *const c_char, *mut c_void);

/// The C API, resolved once from the loaded library.
struct Api {
    set_log: unsafe extern "C" fn(Option<LogCallback>, *mut c_void),
    init_on: unsafe extern "C" fn(*const c_char, c_int, *const c_char) -> *mut c_void,
    sample_rate: unsafe extern "C" fn(*mut c_void) -> c_int,
    generate: unsafe extern "C" fn(*mut c_void, *const BreezeRequest, AudioCallback, *mut c_void) -> c_int,
    last_error: unsafe extern "C" fn() -> *const c_char,
    voice_encode: unsafe extern "C" fn(*mut c_void, *const f32, c_int, *const c_char) -> *mut c_void,
    voice_free: unsafe extern "C" fn(*mut c_void),
    free: unsafe extern "C" fn(*mut c_void),
}

/// libbreeze, loaded once and never unloaded: the model comes and goes (`ENGINE`), the library and
/// its function pointers stay.
static API: OnceLock<Api> = OnceLock::new();

/// Loads libbreeze on first use. Only called under `ENGINE`'s lock, so two loads cannot race.
fn api() -> Result<&'static Api> {
    if let Some(api) = API.get() {
        return Ok(api);
    }
    let lib_path = std::env::var_os(LIB_ENV)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("libbreeze.so"));
    // SAFETY: loading runs the library's initializers, which have no preconditions.
    let lib = unsafe { Library::new(&lib_path) }.map_err(|e| {
        anyhow!(
            "TTS needs the Breeze library and could not load {}: {e}. Build it with \
             scripts/build-libbreeze.sh and set {LIB_ENV} to the libbreeze.so it prints",
            lib_path.display()
        )
    })?;
    // SAFETY: each symbol is declared with the signature `breeze.h` gives it; the library is
    // leaked below, so the pointers stay valid for the life of the process.
    let api = unsafe {
        Api {
            set_log: *lib.get(b"breeze_set_log\0")?,
            init_on: *lib.get(b"breeze_init_on\0")?,
            sample_rate: *lib.get(b"breeze_sample_rate\0")?,
            generate: *lib.get(b"breeze_generate\0")?,
            last_error: *lib.get(b"breeze_last_error\0")?,
            voice_encode: *lib.get(b"breeze_voice_encode\0")?,
            voice_free: *lib.get(b"breeze_voice_free\0")?,
            free: *lib.get(b"breeze_free\0")?,
        }
    };
    // SAFETY: as above; ggml is linked into libbreeze and exports its abort hook.
    let set_abort: libloading::Symbol<unsafe extern "C" fn(Option<AbortCallback>) -> Option<AbortCallback>> =
        unsafe { lib.get(b"ggml_set_abort_callback\0")? };
    unsafe { set_abort(Some(on_abort)) };
    std::mem::forget(lib);
    unsafe { (api.set_log)(Some(on_log), std::ptr::null_mut()) };
    Ok(API.get_or_init(|| api))
}

/// A `breeze_context`. Not reentrant, so it lives behind a mutex.
struct BreezeContext(*mut c_void);
// SAFETY: the context is only ever used under `TtsEngine::ctx`'s lock.
unsafe impl Send for BreezeContext {}

/// A `breeze_voice`: text plus audio codes, in host memory and independent of any context. An
/// encoded reference voice, or what one `synthesize` call spoke, which the next chunk continues
/// from so delivery carries across the seam.
struct Voice(*mut c_void);
// SAFETY: `breeze_voice` holds plain data the library only reads.
unsafe impl Send for Voice {}
unsafe impl Sync for Voice {}

impl Drop for Voice {
    fn drop(&mut self) {
        if let Some(api) = API.get() {
            unsafe { (api.voice_free)(self.0) };
        }
    }
}

/// What one `synthesize` call spoke.
type Spoken = Voice;

struct TtsEngine {
    api: &'static Api,
    ctx: Mutex<BreezeContext>,
    voices: Mutex<HashMap<(PathBuf, PathBuf), Arc<Voice>>>,
}

impl Drop for TtsEngine {
    /// Frees the model and its GPU memory.
    fn drop(&mut self) {
        unsafe { (self.api.free)(self.ctx.get_mut().unwrap().0) };
    }
}

/// The loaded engine. A failed load is not kept: the next speech tries again, so freeing GPU memory
/// brings TTS back without a restart.
static ENGINE: Mutex<Option<Arc<TtsEngine>>> = Mutex::new(None);

/// GPU memory the F16 model takes once loaded and running, measured on an RTX 3090 (6.6–6.8 GB).
const MODEL_VRAM_BYTES: u64 = 6_800 << 20;

/// Routes the library's ggml messages into the TTS log. Errors stay log-only too: the engine
/// reports a failed call in its own words, from `breeze_last_error`.
unsafe extern "C" fn on_log(level: c_int, text: *const c_char, _user: *mut c_void) {
    if text.is_null() {
        return;
    }
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    let text = text.trim_end();
    if text.is_empty() {
        return;
    }
    match level {
        3 | 4 => tts_warn(format!("Breeze: {text}")),
        _ => tts_log(format!("Breeze: {text}")),
    }
}

type AbortCallback = unsafe extern "C" fn(*const c_char);

/// ggml calls this right before it aborts the process on an error it cannot recover from (a CUDA
/// failure, say). The process is lost; this records why and hands the terminal back.
unsafe extern "C" fn on_abort(message: *const c_char) {
    let message = if message.is_null() {
        "unknown error".into()
    } else {
        unsafe { CStr::from_ptr(message) }.to_string_lossy()
    };
    let message = message.trim();
    tts_err(format!("TTS: the speech library hit a fatal error and the engine has to exit: {message}"));
    crate::ui::restore_terminal();
    eprintln!("interpolation-engine: the speech library (Breeze) hit a fatal error: {message}\r");
}

/// Forwards one audio chunk to the Rust closure behind `user`; non-zero asks the library to stop.
unsafe extern "C" fn on_audio(samples: *const f32, n: c_int, user: *mut c_void) -> c_int {
    let sink = unsafe { &mut *(user as *mut &mut dyn FnMut(&[f32]) -> bool) };
    let samples = unsafe { std::slice::from_raw_parts(samples, n.max(0) as usize) };
    // A panic must not unwind into C.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(samples))) {
        Ok(true) => 0,
        _ => 1,
    }
}

impl TtsEngine {
    fn load() -> Result<Arc<TtsEngine>> {
        let api = api()?;
        let dir = model_dir();
        ensure_model(&dir)?;
        let gpu = roomiest_gpu();
        // Loading where a sentence cannot then be generated would only take memory from others.
        if gpu.as_ref().is_some_and(|gpu| gpu.free < MODEL_VRAM_BYTES) {
            return Err(anyhow!("out of memory before loading"));
        }
        let model = dir.join(MODEL_FILE);
        tts_progress(format!("TTS: loading {}", model.display()));
        audio_web::set_status("Loading the voice model onto the GPU…");
        let model_c = CString::new(model.to_string_lossy().as_bytes())?;
        let bus_c = match &gpu {
            Some(gpu) => {
                tts_progress(format!(
                    "TTS: loading onto GPU {} ({}): {:.1} of {:.1} GB free, the model needs about {:.1} GB",
                    gpu.index,
                    gpu.pci_bus_id,
                    gib(gpu.free),
                    gib(gpu.total),
                    gib(MODEL_VRAM_BYTES)
                ));
                Some(CString::new(gpu.pci_bus_id.as_str())?)
            }
            None => None,
        };
        let bus = bus_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
        let ctx = unsafe { (api.init_on)(model_c.as_ptr(), 1, bus) };
        if ctx.is_null() {
            return Err(anyhow!("loading {}: {}", model.display(), last_error(api)));
        }
        let engine = TtsEngine { api, ctx: Mutex::new(BreezeContext(ctx)), voices: Mutex::new(HashMap::new()) };
        let rate = unsafe { (api.sample_rate)(ctx) };
        if rate != SAMPLE_RATE as c_int {
            return Err(anyhow!("the model speaks at {rate} Hz; the audio path plays {SAMPLE_RATE} Hz"));
        }
        tts_progress("TTS: model ready");
        audio_web::set_status("");
        Ok(Arc::new(engine))
    }

    /// The voice for a reference clip and the file holding its exact transcript, encoded once per
    /// pair.
    fn voice(&self, voice_sample_path: &str, voice_transcript_path: &str) -> Result<Arc<Voice>> {
        let path = PathBuf::from(voice_sample_path);
        let transcript_path = PathBuf::from(voice_transcript_path);
        let key = (path.clone(), transcript_path.clone());
        if let Some(voice) = self.voices.lock().unwrap().get(&key) {
            return Ok(voice.clone());
        }
        let audio = load_wav_24k(
            &std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?,
        )?;
        let transcript = std::fs::read_to_string(&transcript_path)
            .with_context(|| format!("reading voice_transcript_path {}", transcript_path.display()))?;
        let transcript = transcript.trim();
        if transcript.is_empty() {
            return Err(anyhow!("{} is empty; it must hold the clip's exact transcript", transcript_path.display()));
        }
        let seconds = audio.len() as f64 / SAMPLE_RATE as f64;
        if !REF_SECONDS.contains(&seconds) {
            tts_warn(format!(
                "voice sample {} is {seconds:.1} s; {:.0}–{:.0} s clones best",
                path.display(),
                REF_SECONDS.start(),
                REF_SECONDS.end()
            ));
        }
        let transcript_c = CString::new(transcript.replace('\0', ""))?;
        let ctx = self.ctx.lock().unwrap();
        let handle = unsafe {
            (self.api.voice_encode)(ctx.0, audio.as_ptr(), audio.len() as c_int, transcript_c.as_ptr())
        };
        drop(ctx);
        if handle.is_null() {
            return Err(anyhow!("encoding {}: {}", path.display(), last_error(self.api)));
        }
        let voice = Arc::new(Voice(handle));
        self.voices.lock().unwrap().insert(key, voice.clone());
        Ok(voice)
    }

    /// Speaks `text` in `voice` as the continuation of `previous`, directed by `instruction` when
    /// it is not empty, passing each chunk of audio to `on_chunk` as it is generated. `on_chunk`
    /// returning `false` stops generation. Returns what was spoken, `None` when stopped.
    fn synthesize(
        &self,
        text: &str,
        voice: &Voice,
        previous: Option<&Spoken>,
        instruction: &str,
        mut on_chunk: impl FnMut(&[f32]) -> bool,
    ) -> Result<Option<Spoken>> {
        let text_c = CString::new(text.replace('\0', ""))?;
        let instruction = instruction.trim();
        let instruction_c = CString::new(instruction.replace('\0', ""))?;
        let mut spoken: *mut c_void = std::ptr::null_mut();
        let request = BreezeRequest {
            text: text_c.as_ptr(),
            instruction: instruction_c.as_ptr(),
            ref_text: std::ptr::null(),
            ref_audio: std::ptr::null(),
            ref_audio_len: 0,
            cfg_scale: if instruction.is_empty() { 1.0 } else { INSTRUCTION_CFG_SCALE },
            seed: (rand::random::<u32>() >> 1) as c_int,
            // Zero keeps the model's own frame cap, piece size and sampling settings.
            max_new_tokens: 0,
            split_chars: 0,
            temperature: 0.0,
            top_k: 0,
            top_p: 0.0,
            repetition_penalty: 0.0,
            voice: voice.0,
            previous: previous.map_or(std::ptr::null(), |p| p.0),
            spoken: &mut spoken,
        };
        let mut sink: &mut dyn FnMut(&[f32]) -> bool = &mut on_chunk;
        let ctx = self.ctx.lock().unwrap();
        let rc = unsafe {
            (self.api.generate)(ctx.0, &request, on_audio, &mut sink as *mut _ as *mut c_void)
        };
        if rc != 0 {
            return Err(anyhow!("{}", last_error(self.api)));
        }
        Ok((!spoken.is_null()).then(|| Voice(spoken)))
    }
}

fn last_error(api: &Api) -> String {
    let message = unsafe { (api.last_error)() };
    if message.is_null() {
        return "unknown error".to_string();
    }
    unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned()
}

/// What the roomiest GPU has free, for an out-of-memory message.
fn free_memory_clause() -> String {
    match roomiest_gpu() {
        Some(gpu) => format!(
            ", and the GPU with the most room, GPU {}, has {:.1} of {:.1} GB free",
            gpu.index,
            gib(gpu.free),
            gib(gpu.total)
        ),
        None => String::new(),
    }
}

fn says_out_of_memory(err: &anyhow::Error) -> bool {
    let lower = format!("{err:#}").to_lowercase();
    ["out of memory", "out of gpu memory", "cudamalloc", "failed to allocate"].iter().any(|s| lower.contains(s))
}

/// Turns a model-load failure into something a reader can act on. `breeze_init` reports a CUDA
/// allocation failure only as "failed to load model", so a GPU with less free memory than the model
/// needs is taken as the cause and named with its numbers.
fn load_failure(err: &anyhow::Error) -> anyhow::Error {
    let short = roomiest_gpu().is_some_and(|gpu| gpu.free < MODEL_VRAM_BYTES);
    if !(says_out_of_memory(err) || short) {
        return anyhow!("{err:#}");
    }
    anyhow!(
        "Not enough GPU memory for speech: the voice model needs about {:.1} GB{}. Free some GPU \
         memory; the next speech tries again.",
        gib(MODEL_VRAM_BYTES),
        free_memory_clause()
    )
}

/// Drops the loaded model, freeing its GPU memory; the next speech loads it again, on whichever GPU
/// then has the most room.
fn unload_engine() {
    ENGINE.lock().unwrap().take();
}

/// Returns the shared engine, loading it (downloading the model on first use) if it is not loaded.
fn engine() -> Result<Arc<TtsEngine>> {
    let mut engine = ENGINE.lock().unwrap();
    if let Some(engine) = engine.as_ref() {
        return Ok(engine.clone());
    }
    let loaded = TtsEngine::load().map_err(|e| load_failure(&e))?;
    *engine = Some(loaded.clone());
    Ok(loaded)
}

/// Starts loading the engine on a background thread, once per process. Called by the first `speak`
/// or `chat` that synthesizes speech, so a `chat` loads the model while its reply is still being
/// generated. A failed load is retried by the speech itself.
pub fn prewarm() {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        if let Err(e) = guard("model load", engine) {
            tts_err(format!("TTS: {e:#}"));
        }
    });
}

fn model_dir() -> PathBuf {
    if let Ok(dir) = std::env::var(MODEL_DIR_ENV) {
        return PathBuf::from(dir);
    }
    let base = std::env::var("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            PathBuf::from(home).join(".cache")
        });
    base.join("interpolation-engine").join(MODEL_CACHE_SUBDIR)
}

/// Downloads the model into `dir` unless it is already there.
fn ensure_model(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating model cache dir {}", dir.display()))?;
    let dest = dir.join(MODEL_FILE);
    if std::fs::metadata(&dest).map(|m| m.len() > 0).unwrap_or(false) {
        tts_log(format!("TTS: model present in {}", dir.display()));
        return Ok(());
    }
    tts_progress(format!(
        "TTS: downloading {MODEL_FILE} to {} (first run, this can take a while)",
        dir.display()
    ));
    audio_web::set_status("Downloading the voice model (first run only)…");
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(150))
        .connect_timeout(Duration::from_secs(30))
        .build()?;
    download_file(&client, MODEL_URL, &dest, MODEL_FILE)?;
    tts_progress("TTS: model downloaded".to_string());
    Ok(())
}

/// A GPU as `nvidia-smi` reports it, which reads memory without creating a CUDA context.
struct Gpu {
    index: usize,
    pci_bus_id: String,
    free: u64,
    total: u64,
}

/// The visible GPU with the most free memory, where the model is loaded. A numeric
/// `CUDA_VISIBLE_DEVICES` limits the candidates, as it limits CUDA's. `None` when `nvidia-smi`
/// cannot be run or parsed; the model then goes to the first GPU.
fn roomiest_gpu() -> Option<Gpu> {
    let out = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=index,pci.bus_id,memory.free,memory.total", "--format=csv,noheader,nounits"])
        .output()
        .ok()?;
    let visible: Option<Vec<usize>> = std::env::var("CUDA_VISIBLE_DEVICES")
        .ok()
        .and_then(|v| v.split(',').map(|d| d.trim().parse().ok()).collect());
    const MIB: u64 = 1024 * 1024;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(',').map(str::trim);
            Some(Gpu {
                index: fields.next()?.parse().ok()?,
                pci_bus_id: fields.next()?.to_string(),
                free: fields.next()?.parse::<u64>().ok()? * MIB,
                total: fields.next()?.parse::<u64>().ok()? * MIB,
            })
        })
        .filter(|gpu| visible.as_ref().is_none_or(|v| v.contains(&gpu.index)))
        .max_by_key(|gpu| gpu.free)
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

const DOWNLOAD_CONNECTIONS: u64 = 8;

/// Downloads one file to `dest`. Large files are pulled over several parallel HTTP `Range`
/// connections (the CDN throttles per-connection, so this multiplies throughput), falling back to a
/// single resumable stream if the server doesn't support ranges or the file is small.
fn download_file(
    client: &reqwest::blocking::Client,
    url: &str,
    dest: &Path,
    label: &str,
) -> Result<()> {
    use reqwest::StatusCode;
    // Probe: a 1-byte Range request reveals range support and the full size (`Content-Range`).
    let probe = client
        .get(url)
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()
        .and_then(|r| r.error_for_status());
    let total = match &probe {
        Ok(r) if r.status() == StatusCode::PARTIAL_CONTENT => r
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit('/').next())
            .and_then(|s| s.trim().parse::<u64>().ok()),
        _ => None,
    };
    drop(probe);

    match total {
        // Parallelize anything big enough to benefit; small graphs go through the simple path.
        Some(total) if total > 16 << 20 => {
            download_parallel(client, url, dest, label, total)
        }
        _ => download_single(client, url, dest, label),
    }
}

/// Shows download progress on the audio page: amount, rate and time left. `fresh` is what this
/// run has fetched, which the rate is computed from; `done` includes what an earlier run left.
fn show_download(done: u64, total: Option<u64>, fresh: u64, started: std::time::Instant) {
    let rate = fresh as f64 / started.elapsed().as_secs_f64().max(0.001);
    let line = match total {
        Some(total) => {
            let left = if rate > 0.0 { (total.saturating_sub(done)) as f64 / rate } else { f64::INFINITY };
            let eta = if !left.is_finite() {
                String::new()
            } else if left >= 90.0 {
                format!(", about {:.0} min left", left / 60.0)
            } else {
                format!(", about {:.0} s left", left.max(1.0))
            };
            format!(
                "{:.2} of {:.2} GB ({:.0}%), {:.0} MB/s{eta}",
                done as f64 / 1e9,
                total as f64 / 1e9,
                done as f64 * 100.0 / total.max(1) as f64,
                rate / 1e6
            )
        }
        None => format!("{:.2} GB, {:.0} MB/s", done as f64 / 1e9, rate / 1e6),
    };
    audio_web::set_status(format!("Downloading the voice model (first run only)\n{line}"));
}

/// Downloads `total` bytes over `DOWNLOAD_CONNECTIONS` concurrent ranged connections into a
/// pre-sized `.part` file (each worker writes its slice at the right offset), then renames on
/// success. A monitor thread reports combined progress to the terminal.
fn download_parallel(
    client: &reqwest::blocking::Client,
    url: &str,
    dest: &Path,
    label: &str,
    total: u64,
) -> Result<()> {
    let tmp = dest.with_extension("part");
    let file = Arc::new(
        std::fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?,
    );
    file.set_len(total)?;
    tts_progress(format!(
        "TTS: downloading {label} ({} MB) over {DOWNLOAD_CONNECTIONS} connections …",
        total >> 20
    ));

    let done = Arc::new(AtomicU64::new(0));
    let finished = Arc::new(AtomicBool::new(false));
    let monitor = {
        let (done, finished, label, total) =
            (done.clone(), finished.clone(), label.to_string(), total);
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let mut last = 0u64;
            let mut tick = 0u32;
            while !finished.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let d = done.load(Ordering::Relaxed);
                show_download(d, Some(total), d, started);
                tick += 1;
                if d != last && tick % 3 == 0 {
                    last = d;
                    tts_progress(format!("TTS: {label} {}/{} MB", d >> 20, total >> 20));
                }
            }
        })
    };

    let chunk = total.div_ceil(DOWNLOAD_CONNECTIONS);
    let mut workers = Vec::new();
    for i in 0..DOWNLOAD_CONNECTIONS {
        let start = i * chunk;
        if start >= total {
            break;
        }
        let end = ((i + 1) * chunk).min(total) - 1;
        let (client, url, file, done) =
            (client.clone(), url.to_string(), file.clone(), done.clone());
        workers.push(std::thread::spawn(move || {
            download_range(&client, &url, &file, start, end, &done)
        }));
    }

    let mut err = None;
    for w in workers {
        match w.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => err = Some(e),
            Err(_) => err = Some(anyhow!("download worker panicked")),
        }
    }
    finished.store(true, Ordering::Relaxed);
    let _ = monitor.join();
    if let Some(e) = err {
        return Err(e);
    }
    drop(file);
    std::fs::rename(&tmp, dest)?;
    tts_progress(format!("TTS: saved {} ({} MB)", dest.display(), total >> 20));
    Ok(())
}

/// Downloads byte range `[start, end]` into `file` at the matching offset, retrying (and resuming
/// within the range) on stalls. Adds each read to the shared `done` counter for progress.
fn download_range(
    client: &reqwest::blocking::Client,
    url: &str,
    file: &std::fs::File,
    start: u64,
    end: u64,
    done: &AtomicU64,
) -> Result<()> {
    const MAX_ATTEMPTS: u32 = 6;
    let mut pos = start;
    for attempt in 1..=MAX_ATTEMPTS {
        if pos > end {
            return Ok(());
        }
        let resp = client
            .get(url)
            .header(reqwest::header::RANGE, format!("bytes={pos}-{end}"))
            .send()
            .and_then(|r| r.error_for_status());
        let mut resp = match resp {
            Ok(r) => r,
            Err(e) if attempt < MAX_ATTEMPTS => {
                std::thread::sleep(Duration::from_secs(2));
                let _ = e;
                continue;
            }
            Err(e) => return Err(anyhow!("downloading {url} [{start}-{end}]: {e}")),
        };
        let mut buf = vec![0u8; 1 << 16];
        loop {
            match resp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    file.write_all_at(&buf[..n], pos)?;
                    pos += n as u64;
                    done.fetch_add(n as u64, Ordering::Relaxed);
                }
                Err(_) => break, // stalled/reset → retry the remainder of this range
            }
        }
        if pos > end {
            return Ok(());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err(anyhow!(
        "range [{start}-{end}] incomplete (stopped at {pos})"
    ))
}

/// Single-connection resumable download: streams to a `.part` sidecar and, on a stall, retries by
/// resuming from the bytes already on disk. Used for small files and servers without range support.
fn download_single(
    client: &reqwest::blocking::Client,
    url: &str,
    dest: &Path,
    label: &str,
) -> Result<()> {
    use reqwest::StatusCode;
    let tmp = dest.with_extension("part");
    const MAX_ATTEMPTS: u32 = 6;

    for attempt in 1..=MAX_ATTEMPTS {
        let have = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
        let mut req = client.get(url);
        if have > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
        }
        let resp = match req.send().and_then(|r| r.error_for_status()) {
            Ok(r) => r,
            Err(e) if attempt < MAX_ATTEMPTS => {
                tts_log(format!("TTS: {label} connect failed (attempt {attempt}), retrying: {e}"));
                std::thread::sleep(std::time::Duration::from_secs(2));
                continue;
            }
            Err(e) => return Err(anyhow!("downloading {url}: {e}")),
        };
        // Resume only if the server honored the Range (206). If it returns 200 it's sending the
        // whole file, so start the `.part` over.
        let resuming = have > 0 && resp.status() == StatusCode::PARTIAL_CONTENT;
        let total = resp.content_length().map(|len| if resuming { have + len } else { len });
        let mut downloaded = if resuming { have } else { 0 };
        let mut file = if resuming {
            std::fs::OpenOptions::new().append(true).open(&tmp)
        } else {
            std::fs::File::create(&tmp)
        }
        .with_context(|| format!("writing {}", tmp.display()))?;

        match total {
            Some(t) => tts_progress(format!(
                "TTS: downloading {label} ({} MB){} …",
                t >> 20,
                if resuming { format!(", resuming at {} MB", have >> 20) } else { String::new() }
            )),
            None => tts_progress(format!("TTS: downloading {label} …")),
        }

        let mut resp = resp;
        let mut buf = vec![0u8; 1 << 16];
        let mut last_logged = downloaded;
        let (started, resumed_at) = (std::time::Instant::now(), downloaded);
        let mut last_shown = started;
        let stream_err = loop {
            match resp.read(&mut buf) {
                Ok(0) => break None,
                Ok(n) => {
                    if let Err(e) = file.write_all(&buf[..n]) {
                        return Err(anyhow!("writing {}: {e}", tmp.display()));
                    }
                    downloaded += n as u64;
                    if last_shown.elapsed() >= Duration::from_secs(1) {
                        last_shown = std::time::Instant::now();
                        show_download(downloaded, total, downloaded - resumed_at, started);
                    }
                    if downloaded - last_logged >= 32 << 20 {
                        last_logged = downloaded;
                        match total {
                            Some(t) => tts_progress(format!("TTS: {label} {}/{} MB", downloaded >> 20, t >> 20)),
                            None => tts_progress(format!("TTS: {label} {} MB", downloaded >> 20)),
                        }
                    }
                }
                Err(e) => break Some(e),
            }
        };
        let _ = file.flush();
        drop(file);

        let complete = stream_err.is_none() && total.map(|t| downloaded >= t).unwrap_or(true);
        if complete {
            std::fs::rename(&tmp, dest)?;
            tts_progress(format!("TTS: saved {} ({} MB)", dest.display(), downloaded >> 20));
            return Ok(());
        }
        if attempt < MAX_ATTEMPTS {
            let why = stream_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "connection closed early".to_string());
            tts_log(format!(
                "TTS: {label} stalled at {} MB (attempt {attempt}: {why}); resuming …",
                downloaded >> 20
            ));
            std::thread::sleep(std::time::Duration::from_secs(2));
        } else {
            return Err(anyhow!(
                "downloading {url}: stopped at {}/{} MB after {MAX_ATTEMPTS} attempts",
                downloaded >> 20,
                total.map(|t| t >> 20).unwrap_or(0)
            ));
        }
    }
    unreachable!()
}

/// What a session's worker consumes, in the order it was written: text to synthesize, or audio
/// already decoded from a blob.
enum Utterance {
    Text(String),
    Audio(Vec<i16>),
}

/// Speech for one `speak` or `chat`: text written to it is chunked, synthesized on a worker
/// thread, and streamed to the browser player in order. `write` never blocks, so the LLM stream
/// callback stays fast.
pub struct TtsSession {
    tx: Option<std::sync::mpsc::Sender<Utterance>>,
    worker: Option<std::thread::JoinHandle<()>>,
    chunks: ChunkBuffer,
    playback: Arc<Playback>,
}

/// Turns streamed text into synthesis chunks split at sentence boundaries (`chunk_boundary`). A
/// chunk is emitted as soon as the text after its terminator shows the terminator ends a sentence.
#[derive(Default)]
struct ChunkBuffer {
    /// Everything received this utterance. Kept whole rather than truncated as chunks are emitted,
    /// so every scan re-derives quote nesting from the start of the utterance. A chunk that ends
    /// mid-quotation (the escape hatch does that) therefore carries no state to the next one.
    text: String,
    /// Byte offset of the first character not yet emitted.
    emitted: usize,
}

impl ChunkBuffer {
    /// Feed streamed text; return any chunks that are now ready to synthesize, in order.
    fn push(&mut self, text: &str) -> Vec<String> {
        self.text.push_str(text);
        let mut out = Vec::new();
        while let Some(idx) = chunk_boundary(&self.text, self.emitted, MIN_SYNTH_CHARS) {
            out.push(self.text[self.emitted..idx].to_string());
            self.emitted = idx;
        }
        out
    }

    /// Flush the trailing remainder at end of stream (empty if nothing is left).
    fn finish(&mut self) -> Vec<String> {
        let rest = self.text[self.emitted..].to_string();
        self.text.clear();
        self.emitted = 0;
        if rest.trim().is_empty() {
            Vec::new()
        } else {
            vec![rest]
        }
    }
}

/// Loads the engine and the voice. Called on a session's first text, so a session that only plays
/// audio blobs never loads the speech engine.
fn load_synth(
    voice_sample_path: &str,
    voice_transcript_path: &str,
) -> Result<(Arc<TtsEngine>, Arc<Voice>)> {
    let engine = guard("model load", engine)?;
    tts_progress(format!("TTS: encoding voice from {voice_sample_path}"));
    audio_web::set_status("Preparing the voice…");
    let voice = guard("voice encode", || engine.voice(voice_sample_path, voice_transcript_path))?;
    tts_progress("TTS: voice ready");
    audio_web::set_status("");
    Ok((engine, voice))
}

impl TtsSession {
    pub fn start(
        voice_sample_path: String,
        voice_transcript_path: String,
        instruction: String,
        speed: f32,
    ) -> Result<Self> {
        let broadcaster = audio_web::get_or_start(SAMPLE_RATE, 1)?;
        let (tx, rx) = std::sync::mpsc::channel::<Utterance>();
        let playback = Playback::new();
        let worker_playback = playback.clone();
        let worker = std::thread::spawn(move || {
            // Whatever exit path the worker takes (error, cancel, or normal drain), mark the queue
            // finished so a `wait_until_played` can never hang.
            let _done = SetOnDrop(worker_playback.queue_done_flag());
            let mut synth: Option<(Arc<TtsEngine>, Arc<Voice>)> = None;
            // The chunk spoken last; each chunk is generated as its continuation.
            let mut previous: Option<Spoken> = None;
            let mut played_any = false;
            while let Ok(utterance) = rx.recv() {
                // Race cancellation: drop whatever is still queued and stop.
                if worker_playback.cancelled() {
                    break;
                }
                match utterance {
                    Utterance::Audio(pcm) => {
                        if !worker_playback.emit(&pcm, &broadcaster) {
                            break;
                        }
                        played_any = true;
                    }
                    Utterance::Text(text) => {
                        let spoken = crate::normalize::normalize(text.trim());
                        if spoken.trim().is_empty() {
                            continue;
                        }
                        if synth.is_none() {
                            match load_synth(&voice_sample_path, &voice_transcript_path) {
                                Ok(loaded) => synth = Some(loaded),
                                Err(e) => {
                                    tts_err(format!("TTS: {e:#}"));
                                    break;
                                }
                            }
                        }
                        let Some((engine, voice)) = synth.as_ref() else {
                            break;
                        };
                        tts_progress(format!("TTS: synthesizing: {spoken}"));
                        let mut sent = 0usize;
                        let mut stopped = false;
                        let mut audio = crate::seam::ChunkAudio::new(speed);
                        let mut play = |samples: Vec<f32>| -> bool {
                            let pcm: Vec<i16> = samples.into_iter().map(f32_to_i16).collect();
                            if !worker_playback.emit(&pcm, &broadcaster) {
                                return false;
                            }
                            sent += pcm.len();
                            true
                        };
                        // Queued before generation starts, so it also buys synthesis a head start.
                        if played_any && !play(vec![0.0; crate::seam::pause_samples(speed)]) {
                            break;
                        }
                        played_any = true;
                        let result = guard("synthesize", || {
                            engine.synthesize(&spoken, voice, previous.as_ref(), &instruction, |samples| {
                                stopped = !play(audio.push(samples));
                                !stopped
                            })
                        });
                        previous = match result {
                            Ok(said) => said,
                            // A model whose GPU cannot fit a sentence's working memory would fail
                            // every chunk while holding gigabytes another program could use.
                            Err(e) if says_out_of_memory(&e) => {
                                // Measured before the unload, which frees the model's own memory.
                                let room = free_memory_clause();
                                synth = None;
                                unload_engine();
                                tts_err(format!(
                                    "TTS: Not enough GPU memory to speak: generating a sentence needs a few \
                                     hundred MB beyond the loaded model{room}. The model was unloaded to \
                                     give its memory back; the next speech loads it again."
                                ));
                                continue;
                            }
                            Err(e) => {
                                tts_err(format!("TTS: synth failed: {e:#}"));
                                previous = None;
                                continue;
                            }
                        };
                        if !stopped {
                            stopped = !play(audio.finish());
                        }
                        if stopped {
                            break;
                        }
                        audio_web::clear_errors();
                        // Logged so "no sound" can be told apart from "no audio generated".
                        tts_progress(format!(
                            "TTS: sent {} ms of audio to the browser",
                            sent as u64 * 1000 / SAMPLE_RATE as u64
                        ));
                    }
                }
            }
        });
        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
            chunks: ChunkBuffer::default(),
            playback,
        })
    }

    pub fn write(&mut self, text: &str) {
        for chunk in self.chunks.push(text) {
            self.send(Utterance::Text(chunk));
        }
    }

    /// Queues already-decoded audio (an audio blob) to play in order with the surrounding speech.
    /// The chunker is flushed first, or text still held back would sound after the blob.
    pub fn write_audio(&mut self, pcm: Vec<i16>) {
        self.finish();
        self.send(Utterance::Audio(pcm));
    }

    /// Flush whatever text remains (see `ChunkBuffer::finish`).
    pub fn finish(&mut self) {
        for chunk in self.chunks.finish() {
            self.send(Utterance::Text(chunk));
        }
    }

    fn send(&self, utterance: Utterance) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(utterance);
        }
    }

    /// Signal that no more text is coming, so the worker drains its queue and finishes. Must be
    /// called before waiting on the playback handle, or the worker blocks on `recv` forever and
    /// `synth_done` never fires.
    pub fn close_input(&mut self) {
        self.tx.take();
    }

    /// A cloneable handle to this session's playback state, so a caller can `await` completion
    /// without holding a borrow (or a mutex guard) on the session itself.
    pub fn playback(&self) -> PlaybackHandle {
        PlaybackHandle::new(self.playback.clone())
    }

    /// Interrupt an in-progress speech (a parallel race was lost): stop feeding text, tell the worker
    /// to drop any queued sentences and stop the chunk being generated, and stop broadcasting so the
    /// browser stream resets. Audio the page already buffered may play out briefly.
    pub fn interrupt(&mut self) {
        self.playback.cancel();
        self.tx.take();
        audio_web::stop_playback();
    }
}

/// Minimum characters in a synthesis chunk: short leading sentences are merged until a sentence
/// boundary is reached at or past this length.
const MIN_SYNTH_CHARS: usize = 64;

impl Drop for TtsSession {
    fn drop(&mut self) {
        // Dropping a session always aborts generation: `cancelled` makes the worker discard the
        // queue and stop the chunk in progress instead of draining. A normal completion has already
        // drained and played everything, so the audio reset below only fires on a mid-flight abort.
        self.playback.cancel();
        self.tx.take();
        if self.playback.audio_in_flight() {
            audio_web::stop_playback();
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum QuoteKind {
    Single,
    Double,
}

fn quote_kind(ch: char) -> Option<QuoteKind> {
    match ch {
        '"' | '\u{201C}' | '\u{201D}' => Some(QuoteKind::Double),
        '\'' | '\u{2018}' | '\u{2019}' => Some(QuoteKind::Single),
        _ => None,
    }
}

/// Characters that may precede an opening quote.
const QUOTE_OPEN_PRECEDERS: &str = "([{<\u{201C}\u{2018}\u{2014}\u{2013}-\u{00A1}\u{00BF}";
/// Characters that may follow a closing quote.
const QUOTE_CLOSE_FOLLOWERS: &str = ".,!?;:)]}>\u{201D}\u{2019}\u{2014}\u{2013}-";

/// Whether an ambiguous single quote (`'` or `\u{2019}`, which also serve as the apostrophe) is
/// opening here: it must start a word. This is what keeps the apostrophe in `don't` from opening a
/// quote that never closes and swallowing the rest of the text. `"` is never an apostrophe, so it
/// toggles on sight and does not come through here.
fn opens_quote(prev: Option<char>, next: Option<char>) -> bool {
    let boundary_before =
        prev.is_none_or(|c| c.is_whitespace() || QUOTE_OPEN_PRECEDERS.contains(c) || c == '"');
    let word_after = next.is_some_and(|c| !c.is_whitespace());
    boundary_before && word_after
}

/// Whether an ambiguous single quote is closing here: it must end a word.
fn closes_quote(prev: Option<char>, next: Option<char>) -> bool {
    let word_before = prev.is_some_and(|c| !c.is_whitespace());
    let boundary_after =
        next.is_none_or(|c| c.is_whitespace() || QUOTE_CLOSE_FOLLOWERS.contains(c) || c == '"');
    word_before && boundary_after
}

/// A quoted run this many times `min_chars` long stops suppressing terminators, so an unclosed or
/// runaway quote cannot hold the whole stream in one chunk.
const QUOTE_RUN_ESCAPE: usize = 10;

/// Byte index just past the next sentence terminator at least `min_chars` characters into the
/// pending chunk, which starts at byte offset `from`. None means no boundary yet — hold for more
/// text. Merging short leading sentences into one chunk avoids degenerate audio on tiny inputs.
///
/// Whether a terminator ends a sentence is `crate::normalize::sentence_end`'s call: a decimal
/// point, an abbreviation or an initial does not, and a terminator the stream has not yet shown
/// enough text after holds the chunk until it has.
///
/// Terminators inside quotes do not split: dialogue stays with its quotation, so a quoted passage is
/// spoken as one piece and the search for the next terminator resumes only after the closing mark.
/// Quotes nest through a stack, so `\'` inside `"` (and the reverse, which is wrong but does occur)
/// both track correctly; a closing mark that crosses an inner quote closes the run it belongs to.
/// Once a quoted run reaches `QUOTE_RUN_ESCAPE * min_chars` characters, terminators inside it count
/// again — the escape hatch for a quote that never closes.
///
/// Nesting is tracked from byte 0 regardless of `from`, so a chunk boundary that lands inside a
/// quotation needs nothing carried across it: the next scan re-reads the same opening marks.
fn chunk_boundary(text: &str, from: usize, min_chars: usize) -> Option<usize> {
    let escape_after = min_chars.saturating_mul(QUOTE_RUN_ESCAPE);
    let mut open: Vec<QuoteKind> = Vec::new();
    // Characters elapsed in the outermost open quotation, for the escape hatch.
    let mut run_chars = 0usize;
    // Characters into the pending chunk; only text at/after `from` counts toward `min_chars`.
    let mut chars = 0usize;
    let mut prev: Option<char> = None;
    let mut iter = text.char_indices().peekable();
    while let Some((i, ch)) = iter.next() {
        let next = iter.peek().map(|&(_, c)| c);
        if let Some(kind) = quote_kind(ch) {
            // `"` is never an apostrophe, so it simply toggles: it closes a double run if one is
            // open and otherwise opens one, wherever it sits. The curly marks are directional. Only
            // `\'`/`\u{2019}` need their neighbours inspected.
            let (can_open, can_close) = match ch {
                '"' => (true, true),
                '\u{201C}' | '\u{2018}' => (true, false),
                '\u{201D}' => (false, true),
                _ => (opens_quote(prev, next), closes_quote(prev, next)),
            };
            if can_close && open.contains(&kind) {
                // Pop through any inner quotes left unclosed, so crossed marks cannot strand the
                // stack in a permanently-open state.
                while let Some(popped) = open.pop() {
                    if popped == kind {
                        break;
                    }
                }
            } else if can_open {
                open.push(kind);
            }
        }
        run_chars = if open.is_empty() { 0 } else { run_chars + 1 };
        if i >= from {
            chars += 1;
            let quoted = !open.is_empty() && run_chars < escape_after;
            if !quoted && chars >= min_chars && matches!(ch, '.' | '!' | '?' | '\u{2026}') {
                match crate::normalize::sentence_end(text, i) {
                    Some(true) => return Some(i + ch.len_utf8()),
                    Some(false) => {}
                    None => return None,
                }
            }
        }
        prev = Some(ch);
    }
    None
}

/// Standalone TTS bring-up (`--tts-selftest`): loads the model, speaks `text`, chunked and continued
/// as a session does, in the voice of
/// `voice_sample_path` (transcript in `voice_transcript_path`), directed by `instruction` when it
/// is not empty, and writes `out_wav`. Runs synchronously with a plain stdout log sink — no TUI,
/// no tokio, no browser — so it isolates the speech engine and produces a file you can play
/// directly.
pub fn selftest(
    text: &str,
    voice_sample_path: &str,
    voice_transcript_path: &str,
    instruction: &str,
    speed: f32,
    out_wav: &Path,
) -> Result<()> {
    set_log_sink(Box::new(|msg, _level| println!("{msg}")));
    println!("TTS self-test: loading the model …");
    let engine = engine()?;
    println!("TTS self-test: encoding the voice from {voice_sample_path} …");
    let voice = engine.voice(voice_sample_path, voice_transcript_path)?;
    let mut chunks = ChunkBuffer::default();
    let mut texts = chunks.push(text);
    texts.extend(chunks.finish());
    let mut pcm: Vec<i16> = Vec::new();
    let start = std::time::Instant::now();
    let mut previous = None;
    for (i, chunk) in texts.iter().enumerate() {
        let spoken = crate::normalize::normalize(chunk.trim());
        println!("TTS self-test: synthesizing: {spoken}");
        if i > 0 {
            pcm.extend(std::iter::repeat_n(0, crate::seam::pause_samples(speed)));
        }
        let mut audio = crate::seam::ChunkAudio::new(speed);
        previous = engine.synthesize(&spoken, &voice, previous.as_ref(), instruction, |samples| {
            pcm.extend(audio.push(samples).into_iter().map(f32_to_i16));
            true
        })?;
        pcm.extend(audio.finish().into_iter().map(f32_to_i16));
    }
    let seconds = pcm.len() as f64 / SAMPLE_RATE as f64;
    write_wav(out_wav, &pcm)?;
    println!(
        "TTS self-test: wrote {} ({seconds:.2} s of audio in {:.2} s) — play it to check the voice.",
        out_wav.display(),
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

fn write_wav(path: &Path, pcm: &[i16]) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)
        .with_context(|| format!("creating {}", path.display()))?;
    for &s in pcm {
        writer.write_sample(s)?;
    }
    writer.finalize()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_boundary_merges_short_sentences() {
        // No boundary until MIN_SYNTH_CHARS is reached, so short leading sentences are held.
        assert_eq!(chunk_boundary_within("how are you? I like this voice.", MIN_SYNTH_CHARS), None);
        assert_eq!(chunk_boundary_within("Wait!", MIN_SYNTH_CHARS), None);
        // A boundary at/after the threshold flushes the chunk up to that terminator.
        let long = "This first sentence is deliberately quite long, well over the threshold. Next.";
        let idx = chunk_boundary_within(long, MIN_SYNTH_CHARS).expect("boundary past threshold");
        assert!(long[..idx].ends_with('.') && idx >= MIN_SYNTH_CHARS);
    }

    /// Next boundary in `text` at `min_chars`, scanning from a fresh (unquoted) state.
    fn chunk_boundary_within(text: &str, min_chars: usize) -> Option<usize> {
        chunk_boundary(text, 0, min_chars)
    }

    /// Text up to and including the boundary, for readable assertions.
    fn chunk_at(text: &str, min_chars: usize) -> Option<&str> {
        chunk_boundary_within(text, min_chars).map(|i| &text[..i])
    }

    #[test]
    fn quoted_terminators_do_not_split_the_chunk() {
        let chunk = "\"This is a very long dialogue. Does it contain delimiters? Yes! And it goes \
                     on and on.\" he said, looking at you.";
        let text = format!("{chunk} Then.");
        // The whole quotation plus its trailing narration is one chunk: the terminators inside the
        // quote are ignored, and the first one that counts is the full stop after `you`.
        assert_eq!(chunk_at(&text, 64), Some(chunk));
    }

    #[test]
    fn terminator_search_resumes_after_the_closing_quote() {
        let text = "\"A quoted line that is itself well past the threshold, no?\" Then more. Rest.";
        let got = chunk_at(text, 64).expect("boundary after the quote");
        assert!(got.ends_with("Then more."), "got {got:?}");
    }

    #[test]
    fn single_quotes_nest_inside_double_quotes() {
        let text = "\"He told me 'go away. now!' and left, which was rude of him.\" She frowned. Rest.";
        let got = chunk_at(text, 64).expect("boundary after the outer quote");
        assert!(got.ends_with("She frowned."), "got {got:?}");
    }

    #[test]
    fn double_quotes_nest_inside_single_quotes() {
        let text = "'He told me \"go away. now!\" and left, which was rude of him.' She frowned. Rest.";
        let got = chunk_at(text, 64).expect("boundary after the outer quote");
        assert!(got.ends_with("She frowned."), "got {got:?}");
    }

    #[test]
    fn apostrophes_are_not_quotes() {
        // `don't`/`it's` sit inside a word and the possessive `dogs'` ends one with no quote open;
        // none of them may suppress the terminator that follows.
        let text = "It's true that the dogs' owner didn't mind, and he's fine with that outcome. Ok.";
        let got = chunk_at(text, 64).expect("apostrophes must not open a quote");
        assert!(got.ends_with("outcome."), "got {got:?}");
    }

    #[test]
    fn typographic_apostrophe_is_not_a_quote() {
        let text = "It\u{2019}s true that he didn\u{2019}t mind it at all, and that is quite fine by me. Ok.";
        let got = chunk_at(text, 64).expect("curly apostrophe must not open a quote");
        assert!(got.ends_with("by me."), "got {got:?}");
    }

    #[test]
    fn curly_quotes_suppress_terminators() {
        let text = "\u{201C}A quoted line. With two sentences inside it, both ended.\u{201D} After. Rest.";
        let got = chunk_at(text, 64).expect("boundary after the curly quote");
        assert!(got.ends_with("After."), "got {got:?}");
    }

    #[test]
    fn crossed_quotes_still_terminate() {
        // Mismatched nesting: the `"` closes the double run even though a `'` is still open inside
        // it, so the stack cannot be stranded and later terminators still count.
        let text = "\"outer with 'inner that never closes\" and then some more narration here. End.";
        let got = chunk_at(text, 64).expect("crossed quotes must not strand the stack");
        assert!(got.ends_with("here."), "got {got:?}");
    }

    #[test]
    fn unclosed_quote_holds_until_the_escape_hatch() {
        // Below the hatch an unclosed quote suppresses everything...
        let short = format!("\"{} Sentence one. Sentence two.", "x".repeat(20));
        assert_eq!(chunk_boundary_within(&short, 64), None);
        // ...and past QUOTE_RUN_ESCAPE * min_chars it stops suppressing.
        let long = format!("\"{} Now this terminator counts. Rest.", "x ".repeat(400));
        let got = chunk_at(&long, 64).expect("escape hatch must release a runaway quote");
        assert!(got.ends_with("counts."), "got tail {:?}", &got[got.len() - 20..]);
    }

    #[test]
    fn escape_hatch_measures_from_the_outermost_quote() {
        // The outer quote is already past the hatch when a nested one opens; that must not restart
        // the run counter and re-suppress the terminators that follow.
        let filler = "x ".repeat(400); // 800 chars, well past QUOTE_RUN_ESCAPE * 64
        let text = format!("\"{filler} 'inner opens here. And more. Rest.");
        let got = chunk_at(&text, 64).expect("nesting must not reset the escape hatch");
        assert!(got.ends_with("here."), "got tail {:?}", &got[got.len() - 20..]);
    }

    #[test]
    fn double_quote_toggles_regardless_of_position() {
        // A `"` tight against punctuation on both sides still closes; it is never an apostrophe, so
        // it needs no word-boundary excuse to act.
        let text = "He said (\"go away. now!\")and left, which was rude of him indeed. Rest.";
        let got = chunk_at(text, 64).expect("boundary after the quote closes");
        assert!(got.ends_with("indeed."), "got {got:?}");
        // A quote opening straight after an opening bracket and closing before a comma.
        let text = "The sign read\"stop. now\", which nobody actually obeyed on that day. Rest.";
        let got = chunk_at(text, 64).expect("boundary after the quote closes");
        assert!(got.ends_with("that day."), "got {got:?}");
    }

    #[test]
    fn an_utterance_never_inherits_quoting_from_the_previous_one() {
        // Each `speak`/`chat` builds its own TtsSession and so its own ChunkBuffer, but `finish`
        // must also leave a buffer reusable: an unterminated quotation cannot leak into whatever is
        // spoken next.
        let mut cb = ChunkBuffer::default();
        cb.push("\"an unterminated quotation that never closes at all");
        assert_eq!(cb.finish().len(), 1, "the remainder flushes");
        assert!(cb.text.is_empty() && cb.emitted == 0, "finish clears the utterance");
        // A fresh utterance splits on its own terminators, unaffected by the dangling quote above.
        let out = cb.push("A brand new sentence that comfortably passes the threshold here. Rest.");
        assert_eq!(out.len(), 1, "got {out:?}");
        assert!(out[0].ends_with("here."), "got {out:?}");
    }

    #[test]
    fn closing_mark_after_a_hatch_split_still_closes() {
        // A quotation long enough to trip the escape hatch splits mid-quote, so its closing `"`
        // falls in a later chunk. That mark must close the quotation — not read as a fresh opening
        // one and swallow the narration after it.
        let mut cb = ChunkBuffer::default();
        assert!(
            !cb.push(&format!("\"{}", "blah blah blah. ".repeat(60))).is_empty(),
            "hatch must release the runaway quote"
        );
        // The narration after the closing mark is itself past the threshold, so a correct scan
        // splits it here. Were the mark read as an opening quote, this narration would instead be
        // suppressed as quoted and `push` would yield nothing.
        let out = cb.push(
            "done at last.\" he said, and then walked quietly away into the night \
             without ever once looking back. Next.",
        );
        assert_eq!(out.len(), 1, "narration must split, not be swallowed; got {out:?}");
        assert!(out[0].ends_with("looking back."), "got {:?}", out[0]);
    }

    #[test]
    fn boundary_after_from_still_sees_earlier_opening_marks() {
        // The pending chunk starts inside a quotation opened before `from`; the `"` must therefore
        // close it, so the terminator after the narration counts and the one inside it does not.
        let text = "\"opened well before the cursor and still inside the quotation here.\" \
                    And afterwards the narration continues. End.";
        let from = text.find("still").expect("cursor inside the quotation");
        let idx = chunk_boundary(text, from, 64).expect("boundary after the closing mark");
        assert!(text[..idx].ends_with("continues."), "got {:?}", &text[from..idx]);
    }

    #[test]
    fn quote_immediately_after_a_terminator_is_a_fresh_run() {
        let text = "A first sentence long enough to pass the configured threshold here. \"Then.\"";
        let got = chunk_at(text, 64).expect("boundary before the quote");
        assert!(got.ends_with("here."), "got {got:?}");
    }

    #[test]
    fn chunk_buffer_emits_each_sentence_once_the_next_character_settles_it() {
        // A final "." might still become "2.8" or "Dr. Smith", so a chunk waits for the character
        // after it; the short trailing sentence flushes on its own at finish.
        let long = "This first sentence is deliberately quite long, well over the threshold.";
        let mut cb = ChunkBuffer::default();
        assert!(cb.push(long).is_empty(), "the terminator is still undecided");
        let emitted = cb.push(" Bye.");
        assert_eq!(emitted.len(), 1, "the next character settles it");
        assert!(emitted[0].starts_with("This first"));
        assert_eq!(cb.finish(), vec![" Bye.".to_string()]);
    }

    #[test]
    fn a_decimal_point_or_an_abbreviation_never_ends_a_chunk() {
        let mut cb = ChunkBuffer::default();
        let mut out = Vec::new();
        for piece in ["After the long and winding road through the hills, I walked 2", ".", "8 miles",
                      " with Dr", ". Smith beside me. Then", " we rested."] {
            out.extend(cb.push(piece));
        }
        out.extend(cb.finish());
        assert_eq!(out.len(), 2, "got {out:?}");
        assert!(out[0].ends_with("beside me."), "got {out:?}");
    }

    #[test]
    fn chunk_buffer_emits_substantial_sentences_separately() {
        let long = "This first sentence is deliberately quite long, well over the threshold.";
        let long2 = " And here is a second sentence that is itself well past the threshold too.";
        let mut cb = ChunkBuffer::default();
        let mut out = Vec::new();
        out.extend(cb.push(long));
        out.extend(cb.push(long2));
        out.extend(cb.finish());
        assert_eq!(out.len(), 2);
        assert!(out[0].starts_with("This first"));
        assert!(out[1].trim_start().starts_with("And here"));
    }

    #[test]
    fn chunk_buffer_short_whole_utterance_is_one_chunk() {
        // Whole input under the threshold: no boundary flush, finish emits it once.
        let mut cb = ChunkBuffer::default();
        assert!(cb.push("Hi there.").is_empty());
        assert_eq!(cb.finish(), vec!["Hi there.".to_string()]);
    }
}
