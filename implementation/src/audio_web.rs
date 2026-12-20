use anyhow::{Result, anyhow};
use axum::{
    Router,
    body::Body,
    extract::Query,
    http::{HeaderValue, Response, header},
    response::Html,
    routing::get,
};
use bytes::Bytes;
use futures::{StreamExt, stream};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

#[derive(Clone)]
pub struct AudioBroadcaster {
    clients: Arc<Mutex<Vec<mpsc::Sender<Bytes>>>>,
    last_send: Arc<Mutex<Instant>>,
    pending_audio: Arc<Mutex<f64>>,
}

impl AudioBroadcaster {
    pub fn send(&self, data: Vec<u8>) {
        {
            let mut last = self.last_send.lock().unwrap();
            *last = Instant::now();
        }
        {
            let mut pending = self.pending_audio.lock().unwrap();
            *pending += data.len() as f64;
        }
        let clients = self.clients.lock().unwrap();
        if clients.is_empty() {
            return;
        }
        let mut keep = Vec::with_capacity(clients.len());
        for tx in clients.iter() {
            if tx.try_send(Bytes::copy_from_slice(&data)).is_ok() {
                keep.push(tx.clone());
            }
        }
        drop(clients);
        let mut clients = self.clients.lock().unwrap();
        *clients = keep;
    }
}

struct ServerState {
    clients: Arc<Mutex<Vec<mpsc::Sender<Bytes>>>>,
    last_send: Arc<Mutex<Instant>>,
    pending_audio: Arc<Mutex<f64>>,
    sample_rate: u32,
    channels: u16,
    _task: tokio::task::JoinHandle<()>,
}

#[derive(Clone, Copy)]
pub struct AudioWebConfig {
    pub enabled: bool,
    pub port: u16,
}

static CONFIG: OnceLock<Mutex<AudioWebConfig>> = OnceLock::new();
static STATE: OnceLock<Mutex<Option<ServerState>>> = OnceLock::new();
static PAGE_TITLE: OnceLock<Mutex<String>> = OnceLock::new();
/// What the page shows under its title: TTS progress, and the TTS failures since speech last played.
static PAGE_STATUS: Mutex<PageStatus> = Mutex::new(PageStatus { progress: String::new(), errors: Vec::new() });

struct PageStatus {
    progress: String,
    errors: Vec<String>,
}
/// Bumped whenever playback is force-stopped (`stop_playback`). The page polls this via `/status`
/// and, on a change, drops the audio it has scheduled ahead — which a server-side stream drop alone
/// can't do — so an aborted speech goes silent promptly.
static AUDIO_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Identifies this process's audio server. Sent on `/status` as `X-Audio-Instance`; a page whose
/// recorded id stops matching is looking at a *different* run that has taken over the port — i.e.
/// its own engine is gone — so it shuts itself down at once instead of quietly adopting the new
/// program's audio.
static AUDIO_INSTANCE: OnceLock<u64> = OnceLock::new();

fn audio_instance() -> u64 {
    *AUDIO_INSTANCE.get_or_init(rand::random)
}

/// Set once a browser page reports it is playing audio the user can actually hear — autoplay was
/// allowed, or a key/click unmuted it (see `/audible`). One-way: once they can hear, they can hear
/// for the rest of the run. TTS holds its audio at the source until this is set (see
/// `audible_ready`), so nothing is broadcast into a muted player and lost.
static AUDIBLE_READY: AtomicBool = AtomicBool::new(false);

/// Whether a page has reported it can play audibly. TTS waits on this before broadcasting.
pub fn audible_ready() -> bool {
    AUDIBLE_READY.load(Ordering::Relaxed)
}

/// Turn the audio server on. Called the first time a `speak` or voiced `chat` runs.
pub fn set_enabled(enabled: bool) {
    let lock = CONFIG.get_or_init(|| {
        Mutex::new(AudioWebConfig {
            enabled: false,
            port: 8765,
        })
    });
    lock.lock().unwrap().enabled = enabled;
}

/// Set the heading shown on the audio page ("<title> Audio Output"). Call before the page is opened.
pub fn set_page_title(title: String) {
    let lock = PAGE_TITLE.get_or_init(|| Mutex::new(String::new()));
    *lock.lock().unwrap() = title;
}

fn page_title() -> String {
    PAGE_TITLE
        .get()
        .map(|m| m.lock().unwrap().clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Program".to_string())
}

/// Set the message shown on the audio page while TTS is getting ready (model download, model load,
/// voice encoding). Empty string clears it. The page polls `/status` and displays it.
pub fn set_status(msg: impl Into<String>) {
    PAGE_STATUS.lock().unwrap().progress = msg.into();
}

/// The page playing this run's audio: the id of the page that attached last. Another page that
/// polls sees it is not the owner and goes quiet, so audio never plays twice.
static PAGE_OWNER: Mutex<String> = Mutex::new(String::new());

/// Whether a page has attached to this run.
pub fn page_attached() -> bool {
    !PAGE_OWNER.lock().unwrap().is_empty()
}

/// Show a TTS failure on the audio page, below any progress; a failure already shown is not
/// repeated. Failures stay until [`clear_errors`].
pub fn set_error(msg: impl Into<String>) {
    let msg = msg.into();
    let errors = &mut PAGE_STATUS.lock().unwrap().errors;
    if !errors.contains(&msg) {
        errors.push(msg);
    }
}

/// Called once speech plays: whatever failed before no longer stands in the way.
pub fn clear_errors() {
    PAGE_STATUS.lock().unwrap().errors.clear();
}

pub fn init_config(cfg: AudioWebConfig) {
    let lock = CONFIG.get_or_init(|| Mutex::new(cfg));
    let mut guard = lock.lock().unwrap();
    *guard = cfg;
}

pub fn config() -> AudioWebConfig {
    let lock = CONFIG.get_or_init(|| {
        Mutex::new(AudioWebConfig {
            enabled: false,
            port: 8765,
        })
    });
    *lock.lock().unwrap()
}

pub fn get_or_start(sample_rate: u32, channels: u16) -> Result<AudioBroadcaster> {
    let cfg = config();
    if !cfg.enabled {
        return Err(anyhow!("audio web is disabled"));
    }

    let state_lock = STATE.get_or_init(|| Mutex::new(None));
    let mut guard = state_lock.lock().unwrap();
    if let Some(state) = guard.as_ref() {
        if state.sample_rate != sample_rate || state.channels != channels {
            eprintln!(
                "Warning: audio web already running at {}Hz/{}ch; requested {}Hz/{}ch",
                state.sample_rate, state.channels, sample_rate, channels
            );
        }
        return Ok(AudioBroadcaster {
            clients: state.clients.clone(),
            last_send: state.last_send.clone(),
            pending_audio: state.pending_audio.clone(),
        });
    }

    let clients = Arc::new(Mutex::new(Vec::new()));
    let last_send = Arc::new(Mutex::new(Instant::now()));
    let pending_audio = Arc::new(Mutex::new(0.0));
    let addr = SocketAddr::from(([127, 0, 0, 1], cfg.port));
    let state_clients = clients.clone();
    let handle = tokio::runtime::Handle::try_current()
        .map_err(|_| anyhow!("audio web requires a running tokio runtime"))?;
    let task = handle.spawn(async move {
        let app = Router::new()
            .route("/", get(root_handler))
            .route("/status", get(status_handler))
            .route("/alive", get(alive_handler))
            .route("/audible", get(audible_handler))
            .route(
                "/audio",
                get(move || audio_handler(state_clients.clone(), sample_rate, channels)),
            );
        let listener = tokio::net::TcpListener::bind(addr).await;
        match listener {
            Ok(listener) => {
                let _ = axum::serve(listener, app).await;
            }
            Err(err) => {
                eprintln!("Audio web server failed to bind {}: {err}", addr);
            }
        }
    });

    *guard = Some(ServerState {
        clients: clients.clone(),
        last_send: last_send.clone(),
        pending_audio: pending_audio.clone(),
        sample_rate,
        channels,
        _task: task,
    });

    Ok(AudioBroadcaster {
        clients,
        last_send,
        pending_audio,
    })
}

/// Stop the current audio stream: drop connected clients (their `/audio` response ends, so the page
/// reconnects to a fresh, silent stream) and reset the pending-audio estimate. Used to interrupt
/// speech when a parallel race is lost. Audio already buffered in the browser may still play briefly.
pub fn stop_playback() {
    let Some(state_lock) = STATE.get() else {
        return;
    };
    // Bump the epoch first so the page flushes its read-ahead buffer even if no client is currently
    // registered (it will on its next poll).
    AUDIO_EPOCH.fetch_add(1, Ordering::Relaxed);
    let guard = state_lock.lock().unwrap();
    if let Some(state) = guard.as_ref() {
        state.clients.lock().unwrap().clear();
        *state.pending_audio.lock().unwrap() = 0.0;
    }
}

pub async fn wait_for_idle(idle_for: Duration, max_wait: Duration, extra_wait: Duration) {
    let state_lock = match STATE.get() {
        Some(s) => s,
        None => return,
    };
    let start = Instant::now();
    let mut pending_audio = 0.0f64;
    let mut bytes_per_sec = 1.0f64;
    loop {
        if start.elapsed() >= max_wait {
            break;
        }
        let (last, pending, rate, channels) = {
            let guard = state_lock.lock().unwrap();
            match guard.as_ref() {
                Some(s) => (
                    s.last_send.clone(),
                    s.pending_audio.clone(),
                    s.sample_rate,
                    s.channels,
                ),
                None => return,
            }
        };
        bytes_per_sec = rate as f64 * channels as f64 * 2.0;
        pending_audio = *pending.lock().unwrap();
        if last.lock().unwrap().elapsed() >= idle_for {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if bytes_per_sec > 0.0 {
        let seconds = pending_audio / bytes_per_sec;
        let wait = Duration::from_secs_f64(seconds.min(max_wait.as_secs_f64()));
        tokio::time::sleep(wait).await;
    }
    {
        let guard = state_lock.lock().unwrap();
        if let Some(state) = guard.as_ref() {
            let mut pending = state.pending_audio.lock().unwrap();
            *pending = 0.0;
        }
    }
    tokio::time::sleep(extra_wait).await;
}

/// The sample rate of the audio the server is broadcasting, for the page to build its buffers at.
/// Falls back to the engine rate before the server is up (the page is only served once it is).
fn current_sample_rate() -> u32 {
    STATE
        .get()
        .and_then(|lock| lock.lock().unwrap().as_ref().map(|s| s.sample_rate))
        .unwrap_or(24_000)
}

async fn root_handler() -> Html<String> {
    // A blank page with just a heading. It plays the PCM stream through the Web Audio API rather than
    // an <audio> element: each arriving run is scheduled on the audio clock right after the previous
    // one (`start(max(nextTime, currentTime))`), so segmented live audio joins seamlessly and a
    // media element's re-buffering at chunk seams — heard as a stutter at sentence boundaries — can't
    // happen. An AudioContext starts suspended under the autoplay policy and only a real gesture
    // (key/click/tap) resumes it; while suspended the stream is read but dropped, and the engine
    // holds its TTS until the page reports `/audible`, so nothing audible is lost before the gesture.
    // The page outlives the engine: after an exit it waits for the next run on this port and
    // attaches to it, keeping its AudioContext, so one enabled tab serves run after run.
    let title = html_escape(&page_title());
    let sr = current_sample_rate();
    Html(format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <title>{title} Audio Output</title></head>\
         <body style=\"margin:0;height:100vh;display:flex;flex-direction:column;align-items:center;\
         justify-content:center;gap:1rem;background:#000;color:#888;\
         font-family:system-ui,sans-serif;text-align:center;\">\
         <div id=\"heading\">{title} Audio Output</div>\
         <div id=\"exited\" style=\"display:none;color:#888;max-width:32rem;padding:0 1rem;\"></div>\
         <div id=\"status\" style=\"display:none;color:#8ab4f8;max-width:32rem;padding:0 1rem;white-space:pre-wrap;\"></div>\
         <div id=\"failure\" style=\"display:none;color:#f28b82;max-width:32rem;padding:0 1rem;white-space:pre-wrap;\"></div>\
         <div id=\"notice\" style=\"display:none;color:#f5c518;max-width:34rem;padding:0 1rem;\">\
         Press any key or click anywhere to enable audio. \
         (To skip this, allow autoplay for this site in your browser.)</div>\
         <script>\
         const SR={sr}; \
         const PAGE=Math.random().toString(36).slice(2)+Date.now().toString(36); \
         const heading=document.getElementById('heading'); \
         const status=document.getElementById('status'); \
         const failure=document.getElementById('failure'); \
         const notice=document.getElementById('notice'); \
         const exited=document.getElementById('exited'); \
         function setNotice(v){{ notice.style.display=v?'block':'none'; }} \
         let ctx=null,nextTime=0,audibleSent=false; \
         /* `run` counts attachments: each pump/watchExit loop belongs to one and stops when it changes, so a \
         reconnect never leaves two loops scheduling the same audio. */ \
         let run=0,instance=null,attach='new',dead=false,replaced=false,fails=0,lastEpoch=null,title=''; \
         const pending=new Set(); \
         function ensureCtx(){{ if(!ctx) ctx=new (window.AudioContext||window.webkitAudioContext)(); return ctx; }} \
         /* Report we can play audibly, so the engine releases the TTS it holds back. Once per run. */ \
         function markAudible(){{ if(audibleSent) return; audibleSent=true; fetch('/audible',{{cache:'no-store'}}).catch(()=>{{}}); }} \
         /* Queue one PCM run right after everything scheduled so far; the audio clock joins them with \
         no seam. Late data leaves a clean silent gap (the max with currentTime) rather than a glitch. */ \
         function schedule(int16){{ \
         const c=ensureCtx(); \
         const buf=c.createBuffer(1,int16.length,SR); \
         const ch=buf.getChannelData(0); \
         for(let i=0;i<int16.length;i++) ch[i]=int16[i]/32768; \
         const src=c.createBufferSource(); \
         src.buffer=buf; src.connect(c.destination); \
         const at=Math.max(nextTime,c.currentTime); \
         src.start(at); nextTime=at+buf.duration; \
         pending.add(src); src.onended=()=>{{ pending.delete(src); }}; \
         }} \
         /* Drop everything scheduled but not yet played (a stop/abort); the next run starts fresh. */ \
         function flush(){{ for(const s of pending){{ try{{ s.stop(); }}catch(e){{}} }} pending.clear(); if(ctx) nextTime=ctx.currentTime; }} \
         async function pump(mine){{ \
         while(run===mine){{ \
         let skip=0,carry=-1; \
         try{{ \
         const resp=await fetch('/audio',{{cache:'no-store'}}); \
         const reader=resp.body.getReader(); \
         while(run===mine){{ \
         const r=await reader.read(); \
         if(r.done) break; \
         let b=r.value; \
         /* Skip the 44-byte WAV header at the start of each connection. */ \
         if(skip<44){{ const n=Math.min(44-skip,b.length); skip+=n; b=b.subarray(n); }} \
         if(b.length===0) continue; \
         /* Re-attach a byte carried from the previous read so 16-bit samples stay aligned. */ \
         if(carry>=0){{ const m=new Uint8Array(b.length+1); m[0]=carry; m.set(b,1); b=m; carry=-1; }} \
         const usable=b.length-(b.length%2); \
         if(usable<b.length) carry=b[b.length-1]; \
         if(usable===0) continue; \
         /* Only play once the context is running; before the gesture this is just keepalive \
         silence (real TTS is held server-side until /audible), safe to discard. */ \
         if(ctx&&ctx.state==='running'){{ const a=b.slice(0,usable); schedule(new Int16Array(a.buffer)); }} \
         }} \
         reader.cancel().catch(()=>{{}}); \
         }}catch(e){{}} \
         if(run!==mine) return; \
         await new Promise(r=>setTimeout(r,200)); \
         }} \
         }} \
         /* Show the notice while the context is suspended, clear it (and report /audible) once it is \
         running. */ \
         function reflect(){{ if(ctx&&ctx.state==='running'){{ setNotice(false); markAudible(); }} else {{ setNotice(true); }} }} \
         /* Try to resume — succeeds outright only if autoplay is allowed; otherwise the promise stays \
         pending until a real gesture, so `reflect()` is called synchronously too (showing the \
         notice at once) and again from onstatechange when the state actually flips. */ \
         function enable(){{ \
         if(dead||replaced) return; \
         const c=ensureCtx(); \
         if(!c.onstatechange) c.onstatechange=reflect; \
         c.resume().then(reflect).catch(()=>{{}}); \
         reflect(); \
         }} \
         function setTitle(t){{ title=t; heading.textContent=t+' Audio Output'; document.title=(dead?'(exited) ':'')+t+' Audio Output'; }} \
         /* This page now plays the run behind `inst`. The AudioContext is kept from the run before, so a \
         page the listener already enabled stays audible without another gesture. */ \
         function begin(inst){{ \
         instance=inst; lastEpoch=null; fails=0; dead=false; audibleSent=false; \
         exited.style.display='none'; \
         flush(); \
         const mine=++run; \
         pump(mine); watchExit(mine); \
         reflect(); \
         }} \
         /* The engine is gone. Keep the page, with what it last showed, and wait for the next run. */ \
         function detach(){{ \
         if(dead||replaced) return; \
         dead=true; run++; flush(); attach='back'; \
         setNotice(false); \
         exited.textContent='interpolation-engine exited. This tab plays the next program that speaks.'; \
         exited.style.display='block'; \
         setTitle(title); \
         }} \
         /* Another tab plays this run's audio; this one stays silent for good. */ \
         function replacedBy(){{ \
         replaced=true; run++; flush(); setNotice(false); \
         status.style.display='none'; failure.style.display='none'; \
         exited.textContent='Another tab plays the audio now. You can close this one.'; \
         exited.style.display='block'; \
         document.title='(replaced) '+title+' Audio Output'; \
         }} \
         async function watchExit(mine){{ \
         while(run===mine){{ \
         const t0=Date.now(); \
         /* Completes only when the server is gone (see alive_handler). No timer involved, so a \
         throttled background tab still learns immediately. */ \
         try{{ const r=await fetch('/alive',{{cache:'no-store'}}); await r.text(); }}catch(e){{}} \
         if(run!==mine) return; \
         /* One confirming probe, so a single dropped connection isn't read as an exit. */ \
         try{{ await fetch('/status',{{cache:'no-store'}}); }}catch(e){{ detach(); return; }} \
         if(Date.now()-t0<250) await new Promise(r=>setTimeout(r,250)); \
         }} \
         }} \
         /* Live, this polls every 300 ms; after the engine exits, every 100 ms (a background tab gets \
         held to once a second), until the next run's server answers and the page attaches to it. */ \
         async function poll(){{ \
         if(replaced) return; \
         try{{ \
         const r=await fetch('/status?page='+PAGE+(attach?'&attach='+attach:''),{{cache:'no-store'}}); \
         const s=await r.json(); \
         const inst=r.headers.get('x-audio-instance'); \
         if(inst!==instance){{ \
         /* A run this page has not attached to: ask to, then take it up. */ \
         if(!attach){{ attach='back'; setTimeout(poll,0); return; }} \
         begin(inst); \
         }} \
         attach=null; \
         if(s.owner!==PAGE){{ replacedBy(); return; }} \
         setTitle(s.title); \
         status.textContent=s.progress; status.style.display=s.progress?'block':'none'; \
         failure.textContent=s.errors.join('\\n\\n'); failure.style.display=s.errors.length?'block':'none'; \
         const ep=r.headers.get('x-audio-epoch'); \
         if(ep!==null){{ if(lastEpoch!==null && ep!==lastEpoch) flush(); lastEpoch=ep; }} \
         fails=0; \
         }}catch(e){{ \
         /* Backstop only; watchExit normally gets there first. */ \
         if(!dead&&instance!==null&&++fails>=4) detach(); \
         }} \
         setTimeout(poll,dead?100:300); \
         }} \
         window.addEventListener('load',()=>{{ ensureCtx(); enable(); poll(); }}); \
         for(const ev of ['keydown','pointerdown','click','touchstart']){{ \
         window.addEventListener(ev,enable,{{passive:true}}); \
         }} \
         document.addEventListener('visibilitychange',()=>{{ if(!document.hidden) enable(); }}); \
         </script></body></html>"
    ))
}

/// `{progress, errors}`: TTS progress (empty once ready) and the failures since speech last
/// played. The page polls this. The
/// `X-Audio-Epoch` header carries the current stop-playback epoch so the page can flush its audio
/// buffer when speech is aborted.
///
/// `?page=ID&attach=new` (a freshly loaded page) makes that page the owner; `attach=back` (a page
/// reconnecting from an earlier run) does only while no page has attached to this run, so a tab
/// the browser throttled into reconnecting late cannot take over from one opened since.
async fn status_handler(Query(query): Query<HashMap<String, String>>) -> Response<Body> {
    if let (Some(page), Some(attach)) = (query.get("page"), query.get("attach")) {
        let mut owner = PAGE_OWNER.lock().unwrap();
        if attach == "new" || owner.is_empty() {
            *owner = page.clone();
        }
    }
    let body = {
        let status = PAGE_STATUS.lock().unwrap();
        serde_json::json!({
            "progress": status.progress,
            "errors": status.errors,
            "owner": *PAGE_OWNER.lock().unwrap(),
            "title": page_title(),
        })
        .to_string()
    };
    let mut resp = Response::new(Body::from(body));
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Ok(v) = HeaderValue::from_str(&AUDIO_EPOCH.load(Ordering::Relaxed).to_string()) {
        headers.insert("x-audio-epoch", v);
    }
    if let Ok(v) = HeaderValue::from_str(&audio_instance().to_string()) {
        headers.insert("x-audio-instance", v);
    }
    resp
}

/// Liveness watch: sends one byte to flush the response headers, then never sends anything again.
/// The request completes only when this process goes away and the OS closes the socket, which the
/// page notices immediately — unlike a polling timer, which browsers throttle hard (to once a
/// second, and far less for a long-hidden tab) in a background tab that isn't playing audio. That
/// throttling is why an exited engine's tab used to sit there until it was focused.
async fn alive_handler() -> Response<Body> {
    let body = Body::from_stream(
        stream::once(async { Ok::<Bytes, std::convert::Infallible>(Bytes::from_static(b"\n")) })
            .chain(stream::pending()),
    );
    let mut resp = Response::new(body);
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

/// The page reports here once it is playing audio the user can hear — autoplay was allowed, or a
/// key/click unmuted it. Latches `AUDIBLE_READY` so held-back TTS may start.
async fn audible_handler() -> Response<Body> {
    AUDIBLE_READY.store(true, Ordering::Relaxed);
    let mut resp = Response::new(Body::from("ok"));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

/// Minimal HTML-escape for the program name interpolated into the page.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn audio_handler(
    clients: Arc<Mutex<Vec<mpsc::Sender<Bytes>>>>,
    sample_rate: u32,
    channels: u16,
) -> Response<Body> {
    let header = wav_header(sample_rate, channels);
    let (tx, rx) = mpsc::channel::<Bytes>(256);
    clients.lock().unwrap().push(tx);
    // The page schedules on the Web Audio clock and rides out dry gaps itself, so the stream carries
    // nothing between sentences — an idle body stays open (like `/alive`) until the next audio.
    let stream = ReceiverStream::new(rx).map(|chunk| Ok::<Bytes, std::convert::Infallible>(chunk));
    let body = Body::from_stream(
        stream::once(async move { Ok::<Bytes, std::convert::Infallible>(Bytes::from(header)) })
            .chain(stream),
    );
    let mut resp = Response::new(body);
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
    resp
}

fn wav_header(sample_rate: u32, channels: u16) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let byte_rate = sample_rate * channels as u32 * (bits_per_sample as u32 / 8);
    let block_align = channels * (bits_per_sample / 8);
    let data_size = u32::MAX;
    let chunk_size = 36u32.wrapping_add(data_size);

    let mut out = Vec::with_capacity(44);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&chunk_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The page's exit detection rests on two server-side contracts: `/status` carries an instance
    /// id (so a page can tell a new run from its own), and `/alive` flushes its headers but never
    /// finishes — it completes only when the process dies.
    #[tokio::test]
    async fn status_identifies_instance_and_alive_stays_open() {
        // Grab a free port by binding and releasing it.
        let port = {
            let l = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind probe");
            l.local_addr().expect("probe addr").port()
        };
        init_config(AudioWebConfig { enabled: true, port });
        get_or_start(24_000, 1).expect("start audio server");

        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();
        // The server binds asynchronously; give it a moment to come up.
        let status = {
            let mut last = None;
            for _ in 0..50 {
                match client.get(format!("{base}/status")).send().await {
                    Ok(r) => {
                        last = Some(r);
                        break;
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
            last.expect("status responds")
        };
        let instance = status
            .headers()
            .get("x-audio-instance")
            .expect("instance header")
            .to_str()
            .expect("ascii instance")
            .to_string();
        assert!(status.headers().contains_key("x-audio-epoch"));
        // Stable within a process: a changed id is the page's signal that a *different* run owns
        // the port.
        let again = client
            .get(format!("{base}/status"))
            .send()
            .await
            .expect("second status");
        assert_eq!(
            again.headers().get("x-audio-instance").unwrap().to_str().unwrap(),
            instance
        );

        // /alive: headers come back right away, body never completes.
        let alive = tokio::time::timeout(
            Duration::from_secs(2),
            client.get(format!("{base}/alive")).send(),
        )
        .await
        .expect("alive headers arrive promptly")
        .expect("alive responds");
        assert!(
            tokio::time::timeout(Duration::from_millis(500), alive.text())
                .await
                .is_err(),
            "/alive must stay open while the server lives"
        );
    }

    /// `/audible` is the page's report that it can play sound; hitting it latches `audible_ready`, so
    /// TTS held at the source is released. The page HTML must carry the code that hits it on unmute.
    /// Handlers are called directly — a second server can't be started (the server is a process
    /// global), and this needs neither.
    #[tokio::test]
    async fn audible_report_latches_and_page_carries_it() {
        assert!(!audible_ready(), "starts held");
        assert!(
            root_handler().await.0.contains("/audible"),
            "the page must report audibility to release held TTS"
        );
        let _ = audible_handler().await;
        assert!(audible_ready(), "reporting audible latches the gate");
    }
}

