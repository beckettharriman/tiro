//! The recording state machine (PORTING_NOTES §1), ported from the
//! original's `_state` + toggle/cancel/stop/_finish flow:
//!
//! - toggle starts or stops a take; `busy` makes overlapping presses no-ops
//! - a monotonically increasing session id is captured per take so a stale
//!   transcription finishing late can never clobber a newer one (STATE-1)
//! - cancel during recording discards audio; cancel during transcription
//!   sets a flag the worker checks before copy/log (STATE-2); idle cancel
//!   is a pure no-op
//! - the verbatim text is always logged; cleanup only affects the clipboard
//!   copy, falling back to verbatim when cleanup empties it (STATE-3)
//! - pill states, cues, and panel pushes mirror the original exactly
//!   (done pill hides after 1.1 s, error pills after 2 s)
//!
//! The cpal stream is not Send, so the live `Recording` is owned by a
//! dedicated recorder thread and driven through channel commands.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use serde_json::json;
use tauri::{AppHandle, Manager};

use crate::audio::{self, Recording, Take};
use crate::clipboard;
use crate::config::ConfigStore;
use crate::cues;
use crate::gpu::{GpuWorker, READY_TIMEOUT_CACHED, READY_TIMEOUT_DOWNLOAD};
use crate::hw;
use crate::store;
use crate::transcribe::{self, Transcriber, Transcript};

/// How long to leave `gpu_ok` latched false before allowing one re-probe.
/// A GPU load can fail for transient reasons (driver waking the dGPU, a
/// busy GPU); never re-probing would strand the app on CPU until restart.
const GPU_REPROBE_SECS: u64 = 600;

/// The serving engine: an in-process CPU transcriber, or the GPU worker
/// child (never both live at once).
///
/// LOCK LAW (the tray-Restart freeze of record): `AppCtx::engine` may be
/// held across engine-length work (model load, warm-up, GPU spawn, the
/// GPU-crash CPU reload) by BACKGROUND threads only — and a transcription
/// itself never holds it at all (`transcribe_worker` clones the Arcs under
/// a short lock and runs unlocked). Everything reachable from the main
/// thread (`engine_dict` via the get_state/set_setting IPC, `stop_worker`
/// via the tray) uses `try_lock` + the `EngineStatus` snapshot and returns
/// promptly no matter what the engine is doing.
pub struct Engine {
    pub transcriber: Option<Arc<Transcriber>>,
    pub worker: Option<Arc<GpuWorker>>,
    pub model_name: String,
    /// "cpu" | "gpu" — which engine serves requests. On "gpu" the worker
    /// child exists only around a take (see `ensure_device`): `worker` is
    /// `None` between takes, and nothing of ours holds the graphics card.
    pub device: String,
}

/// Last-known engine-chip state: refreshed under the engine lock at every
/// engine transition and at every take start, served lock-free (well,
/// short-lock) to main-thread readers while the engine lock is busy.
#[derive(Clone, Default)]
pub struct EngineStatus {
    pub model: String,
    /// "cpu" | "gpu" — the device takes are served on. "gpu" means the
    /// worker is alive, or the engine is standing by to start it for the
    /// next take; a worker that died on its own reads "cpu" (design rule
    /// 8). For an in-flight take this is the take-start truth.
    pub device: String,
}

/// Recompute the chip truth from the live engine (caller holds the engine
/// lock) and store it as the last-known snapshot.
fn refresh_status(ctx: &AppCtx, engine: &Engine) -> EngineStatus {
    let gpu = engine.device == "gpu" && engine.worker.as_ref().is_none_or(|w| w.alive());
    let status = EngineStatus {
        model: engine.model_name.clone(),
        device: if gpu { "gpu" } else { "cpu" }.into(),
    };
    *lock(&ctx.status) = status.clone();
    status
}

/// Successful `RecCmd::Start` reply: (device name, rate, live level meter
/// for the pill).
type StartInfo = (String, u32, Arc<audio::LevelMeter>);

enum RecCmd {
    Start {
        mic: String,
        reply: Sender<Result<StartInfo, String>>,
    },
    Stop {
        reply: Sender<Option<Take>>,
    },
    Cancel,
}

pub struct AppCtx {
    pub cfg: Mutex<ConfigStore>,
    pub engine: Mutex<Engine>,
    /// Serializes engine switches (`ensure_device`): the load runs with
    /// the engine lock released, so this is what keeps two switches from
    /// bringing up two workers at once. Never taken on the main thread.
    pub switch: Mutex<()>,
    /// Last-known chip state for `engine_dict` (see `EngineStatus`).
    /// Always short-held; lock order is engine -> status, never reversed.
    status: Mutex<EngineStatus>,
    /// Serializes transcriptions like the original's `_xscribe_lock`.
    /// Taken ONLY by `transcribe_worker` threads — nothing main-thread-
    /// reachable can ever queue behind a take on this lock.
    xscribe: Mutex<()>,
    /// Set on the tray Quit/Restart path (`stop_worker`): the process is
    /// exiting, so the crash-fallback must not load a CPU model into a
    /// dying process — the mid-take audio is abandoned, per the original's
    /// shutdown contract (PORTING_NOTES §8: never block exit on cleanup).
    shutting_down: AtomicBool,
    rec_tx: Mutex<Sender<RecCmd>>,
    recording: AtomicBool,
    busy: AtomicBool,
    session: AtomicU64,
    cancel_xscribe: AtomicBool,
    xscribing: AtomicBool,
    /// A file import owns the engine right now (`transcribe_file`). A
    /// dictation press while this is set is refused with a pill instead of
    /// superseding the import's session, so a 20-minute file can never be
    /// thrown away by a reflex tap of the hotkey; Ctrl+Alt+X cancels it.
    pub importing: AtomicBool,
    /// A system-audio capture is running (`start_system_capture`); the
    /// dictation keys are refused with a pill while it is, and Ctrl+Alt+X
    /// discards it. The session itself lives in `capture`.
    pub capturing: AtomicBool,
    pub capture: Mutex<Option<CaptureSession>>,
    active_mic: Mutex<String>,
    active_rate: AtomicU64,
    /// Bumping this cancels every pending pill hide timer.
    pill_gen: AtomicU64,
    /// Bumping this stops the previous take's level-pusher thread, so a
    /// stale pusher can never drive a newer take's pill.
    level_gen: AtomicU64,
    /// Bumping this stops the settings-meter mic monitor (its thread owns
    /// the cpal stream and exits within one poll tick of a bump).
    monitor_gen: AtomicU64,
    /// Session id whose completed take should also be pasted at the cursor
    /// (0 = none). Consumed by `finish` ONLY while that session is current —
    /// a superseded take must never paste.
    paste_session: AtomicU64,
    /// `_cuda_ok`: false once the GPU proves unavailable, to stop retrying.
    gpu_ok: AtomicBool,
    /// `_cuda_probe_ts`: last time `gpu_ok` was reset for a re-probe
    /// (millis since process start via `Instant`).
    gpu_probe: Mutex<Option<std::time::Instant>>,
}

static APP_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// The app directory — config.ini, models/, vocab.txt, corrections.txt,
/// tiro.log and the default fallback_dir ("logs") all resolve against this.
///
/// RESOLUTION RULE (deterministic and launch-method independent): the
/// original resolved every app file against its script directory, never the
/// process CWD (PORTING_NOTES §2: fallback_dir is "app-relative"). Resolving
/// against CWD made a dev launch (CWD = src-tauri) and an autostart launch
/// (CWD = $HOME) read and write DIFFERENT config/vocab files — settings
/// appeared not to persist across reboots. The rule, applied once per
/// process:
///   1. `TIRO_APP_DIR` env var, when set (tests / portable installs).
///   2. On macOS, ~/Library/Application Support/dev.tiro.app — never inside
///      the signed .app bundle.
///   3. Otherwise the executable's directory — the port's analog of the script dir.
///      A cargo-built exe (`<crate>/target/<profile>/tiro`) walks up to the
///      crate directory that owns the `target` tree (src-tauri), where the
///      app files have always lived in dev; both dev and autostart launches
///      run the same binary, so they converge on the same directory.
///   4. Packaged installs put the exe somewhere the user cannot write
///      (/usr/bin from a .deb/.rpm, an AppImage's read-only mount, Program
///      Files from the MSI), so when the exe dir refuses a write the app
///      files live in the per-user data dir instead: `$XDG_DATA_HOME/tiro`
///      (default `~/.local/share/tiro`) on Linux, `%LOCALAPPDATA%\tiro` on
///      Windows. The per-user NSIS install (`%LOCALAPPDATA%\Programs\tiro`)
///      is writable and keeps rule 3, same as a portable unzip.
///   5. The CWD, only if the exe path is unavailable.
pub fn app_dir() -> PathBuf {
    APP_DIR
        .get_or_init(|| {
            let dir = resolve_app_dir();
            if let Err(err) = std::fs::create_dir_all(&dir) {
                eprintln!("Cannot create app data directory {}: {err}", dir.display());
            }
            dir
        })
        .clone()
}

/// Whether the process can create files in `dir`, proven by doing it: the
/// permission bits alone lie on read-only mounts (AppImage) and under
/// Windows ACLs. The probe is removed immediately.
fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(".tiro-write-probe");
    let ok = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)
        .is_ok();
    if ok {
        let _ = std::fs::remove_file(&probe);
    }
    ok
}

/// The per-user directory a packaged install keeps its app files in
/// (rule 3 above). None when the environment names no home at all.
fn user_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|v| PathBuf::from(v).join("tiro"))
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .map(|d| d.join("tiro"))
    }
}

/// Resolve the app directory once, per the rules on `app_dir`.
fn resolve_app_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TIRO_APP_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    // Never write into a signed .app bundle. Cargo and Finder
    // launches share one writable, per-user location on macOS.
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        return PathBuf::from(home).join("Library/Application Support/dev.tiro.app");
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
    {
        if let Some(root) = dev_crate_root(dir) {
            return root;
        }
        if dir_is_writable(dir) {
            return dir.to_path_buf();
        }
        if let Some(user) = user_data_dir() {
            return user;
        }
        return dir.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// Whether this process is a cargo build running out of its own target
/// tree rather than an installed copy. First-run setup that changes the
/// user's machine (the launch-at-login default) is skipped for these, so
/// `cargo run` never registers a login item.
pub fn is_dev_build() -> bool {
    std::env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
        .and_then(dev_crate_root)
        .is_some()
}

/// For a cargo-built exe, the crate directory owning the build tree: the
/// nearest ancestor of `exe_dir` named `target` whose parent holds a
/// `Cargo.toml`. None for an installed binary (its own directory is the
/// app dir, like the original's script folder).
fn dev_crate_root(exe_dir: &Path) -> Option<PathBuf> {
    exe_dir
        .ancestors()
        .find(|a| {
            a.file_name().is_some_and(|n| n == "target")
                && a.parent().is_some_and(|p| p.join("Cargo.toml").is_file())
        })
        .and_then(Path::parent)
        .map(Path::to_path_buf)
}

/// One-time adoption of CWD-era strays, run at startup before anything
/// reads the config. Builds before the resolution rule above wrote
/// config.ini / vocab.txt / corrections.txt into the process CWD, so an
/// autostart launch (CWD = $HOME) grew a second set of files there. For
/// each file missing at the canonical location, copy in the most recently
/// modified stray from the old locations (CWD, then $HOME); nothing is
/// ever deleted. models/ is intentionally NOT copied (gigabytes) — it
/// re-resolves against the canonical dir and re-downloads if truly absent.
pub fn adopt_stray_app_files() {
    let canonical = app_dir();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        candidates.push(PathBuf::from(home));
    }
    adopt_strays_into(&canonical, &candidates);
}

fn adopt_strays_into(canonical: &Path, candidates: &[PathBuf]) {
    let canon = std::fs::canonicalize(canonical).unwrap_or_else(|_| canonical.to_path_buf());
    for name in ["config.ini", "vocab.txt", "corrections.txt"] {
        let dst = canonical.join(name);
        if dst.exists() {
            continue;
        }
        let newest = candidates
            .iter()
            .filter(|c| std::fs::canonicalize(c).unwrap_or_else(|_| c.to_path_buf()) != canon)
            .map(|c| c.join(name))
            .filter(|p| p.is_file())
            .filter_map(|p| {
                std::fs::metadata(&p)
                    .and_then(|m| m.modified())
                    .ok()
                    .map(|t| (t, p))
            })
            .max_by_key(|(t, _)| *t);
        if let Some((_, src)) = newest {
            match std::fs::copy(&src, &dst) {
                Ok(_) => eprintln!(
                    "adopted stray {name} from {} into {}",
                    src.display(),
                    canonical.display()
                ),
                Err(e) => eprintln!("could not adopt stray {}: {e}", src.display()),
            }
        }
    }
}

pub(crate) fn lock<'a, T>(m: &'a Mutex<T>) -> std::sync::MutexGuard<'a, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl AppCtx {
    /// Whether a take is being recorded right now (read-only view for the
    /// hotkey layer's push-to-talk logic).
    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::SeqCst)
    }

    /// Whether a transcription is in flight (read-only view for the hotkey
    /// layer: a paste press during transcription ARMS the in-flight take
    /// instead of starting a recording, so such a press must not count as a
    /// take-starting press for push-to-talk).
    pub fn is_transcribing(&self) -> bool {
        self.xscribing.load(Ordering::SeqCst)
    }

    pub fn new() -> Self {
        let (tx, rx) = channel::<RecCmd>();
        std::thread::spawn(move || {
            let mut current: Option<Recording> = None;
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    RecCmd::Start { mic, reply } => {
                        let result = Recording::start(&mic)
                            .map(|rec| {
                                let info =
                                    (rec.mic_name().to_string(), rec.rate(), rec.level_meter());
                                current = Some(rec);
                                info
                            })
                            .map_err(|e| e.to_string());
                        let _ = reply.send(result);
                    }
                    RecCmd::Stop { reply } => {
                        let _ = reply.send(current.take().map(Recording::stop));
                    }
                    RecCmd::Cancel => {
                        if let Some(rec) = current.take() {
                            drop(rec.stop());
                        }
                    }
                }
            }
        });
        let dir = app_dir();
        Self {
            cfg: Mutex::new(ConfigStore::load(dir.join("config.ini"), &dir)),
            engine: Mutex::new(Engine {
                transcriber: None,
                worker: None,
                model_name: String::new(),
                device: "cpu".into(),
            }),
            status: Mutex::new(EngineStatus {
                model: String::new(),
                device: "cpu".into(),
            }),
            switch: Mutex::new(()),
            xscribe: Mutex::new(()),
            shutting_down: AtomicBool::new(false),
            rec_tx: Mutex::new(tx),
            recording: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            session: AtomicU64::new(0),
            cancel_xscribe: AtomicBool::new(false),
            xscribing: AtomicBool::new(false),
            importing: AtomicBool::new(false),
            capturing: AtomicBool::new(false),
            capture: Mutex::new(None),
            active_mic: Mutex::new(String::new()),
            active_rate: AtomicU64::new(audio::SAMPLE_RATE as u64),
            pill_gen: AtomicU64::new(0),
            level_gen: AtomicU64::new(0),
            monitor_gen: AtomicU64::new(0),
            paste_session: AtomicU64::new(0),
            gpu_ok: AtomicBool::new(true),
            gpu_probe: Mutex::new(None),
        }
    }
}

/// `_maybe_reprobe_cuda`: don't latch `gpu_ok` false forever — allow one
/// GPU retry every `GPU_REPROBE_SECS` so a transient failure self-heals
/// without a restart. Only matters when the user wants the GPU at all.
fn maybe_reprobe_gpu(ctx: &AppCtx) {
    if ctx.gpu_ok.load(Ordering::SeqCst) || lock(&ctx.cfg).get("device").to_lowercase() == "cpu" {
        return;
    }
    let mut probe = lock(&ctx.gpu_probe);
    match *probe {
        // First look since the GPU was latched off: start the clock. The
        // failure is seconds old, and a retry now would only repeat it —
        // in the middle of the take that is waiting on the CPU model.
        None => *probe = Some(Instant::now()),
        Some(t) if t.elapsed().as_secs() >= GPU_REPROBE_SECS => {
            *probe = None;
            ctx.gpu_ok.store(true, Ordering::SeqCst); // next load really tests it
        }
        Some(_) => {}
    }
}

/// `resolve_target`: which device we SHOULD be on right now — the policy
/// for this machine class and the user's preference, gated by GPU health.
/// Config keeps the original's "cuda" value name; internally the GPU
/// target is "gpu".
pub fn resolve_target(ctx: &AppCtx) -> &'static str {
    maybe_reprobe_gpu(ctx);
    let pref = hw::PowerPref::from_cfg(&lock(&ctx.cfg).get("device"));
    let device = hw::policy(hw::snapshot().class, pref);
    if device == "gpu" && !ctx.gpu_ok.load(Ordering::SeqCst) {
        "cpu"
    } else {
        device
    }
}

/// The one configured model and the CPU compute type. Both engine paths
/// serve the same `model` key: there is no plugged-in/battery pair any
/// more (see `hw::policy`).
fn desired_model(ctx: &AppCtx) -> (String, String) {
    let cfg = lock(&ctx.cfg);
    (cfg.get("model"), cfg.get("compute_type"))
}

impl Default for AppCtx {
    fn default() -> Self {
        Self::new()
    }
}

/// `engine_dict`: the chip payload. Reports the ACTUAL device — "GPU"
/// requires the worker child to be alive; a silently-dead worker must not
/// show a green GPU chip.
///
/// NEVER BLOCKS: this is reached from the main thread (get_state /
/// set_setting IPC — the freeze of record wedged the whole GTK loop here,
/// queued behind an in-flight transcription; a minutes-long CPU model
/// load at boot wedged first paint the same way). When the engine lock is
/// free this refreshes and returns the live truth, alive-check included;
/// when a load or take holds it, this returns the last-known snapshot —
/// which for an in-flight take is the take-start truth (design rule 8).
pub fn engine_dict(ctx: &AppCtx) -> serde_json::Value {
    let status = match ctx.engine.try_lock() {
        Ok(engine) => refresh_status(ctx, &engine),
        Err(TryLockError::Poisoned(p)) => refresh_status(ctx, &p.into_inner()),
        Err(TryLockError::WouldBlock) => lock(&ctx.status).clone(),
    };
    let model = if status.model.is_empty() {
        lock(&ctx.cfg).get("model")
    } else {
        status.model
    };
    let device = if status.device == "gpu" { "GPU" } else { "CPU" };
    json!({ "model": model, "device": device })
}

/// Bring up the engine for `target` WITHOUT touching the engine lock:
/// "gpu" spawns the worker child — this process never touches the GPU
/// (POWER_AND_DGPU.md); any worker failure latches `gpu_ok` false and
/// falls back to a CPU load, exactly like the original's in-process CUDA
/// failure. Returns the engine state to install; the caller takes the
/// lock only for the swap, so a get_state or a take that lands during the
/// (possibly minutes-long) load is never queued behind it.
fn bring_up(ctx: &AppCtx, target: &str) -> Engine {
    let models_dir = app_dir().join("models");
    let (model, compute_type) = desired_model(ctx);
    if target == "gpu" {
        // Multi-GPU machines: the configured device, validated against the
        // live enumeration (a stale stored name falls back to the default
        // — prefer discrete, then largest VRAM — and says so in the log).
        let (idx_raw, name_raw) = {
            let cfg = lock(&ctx.cfg);
            (cfg.get("gpu_device_index"), cfg.get("gpu_device_name"))
        };
        let (gpu_device, note) = hw::resolve_gpu_device(&idx_raw, &name_raw, &hw::snapshot().gpus);
        if let Some(note) = note {
            eprintln!("{note}");
        }
        let gpu_name = hw::gpu_name(gpu_device);
        eprintln!("Starting GPU worker for '{model}' ({gpu_name}) ...");
        let cached = models_dir
            .join(transcribe::model_file_name(&model, &compute_type))
            .exists();
        let timeout = if cached {
            READY_TIMEOUT_CACHED
        } else {
            READY_TIMEOUT_DOWNLOAD
        };
        match GpuWorker::spawn(
            &model,
            &models_dir,
            &compute_type,
            "gpu",
            gpu_device,
            &gpu_name,
            timeout,
        ) {
            Ok(w) => {
                eprintln!("Ready on GPU (worker).");
                return Engine {
                    transcriber: None,
                    worker: Some(Arc::new(w)),
                    model_name: model,
                    device: "gpu".into(),
                };
            }
            Err(e) => {
                eprintln!("GPU worker unavailable ({e}); falling back to CPU.");
                ctx.gpu_ok.store(false, Ordering::SeqCst);
            }
        }
    }
    eprintln!("Loading '{model}' on CPU ...");
    let loaded = transcribe::ensure_model(&models_dir, &model, &compute_type)
        .and_then(|model_path| {
            let vad = transcribe::ensure_vad_model(&models_dir)
                .map_err(|e| {
                    eprintln!("VAD model unavailable ({e}); continuing without VAD");
                    e
                })
                .ok();
            Transcriber::load(&model_path, vad)
        })
        .and_then(|t| t.warm_up().map(|()| t));
    match loaded {
        Ok(t) => {
            eprintln!("Ready on CPU.");
            Engine {
                transcriber: Some(Arc::new(t)),
                worker: None,
                model_name: model,
                device: "cpu".into(),
            }
        }
        Err(e) => {
            // Leave the engine empty -> "Model not ready" on use.
            eprintln!("CPU model load failed: {e}");
            Engine {
                transcriber: None,
                worker: None,
                model_name: String::new(),
                device: "cpu".into(),
            }
        }
    }
}

/// Load `target` into `engine` under the engine lock the caller holds.
/// Only the mid-take crash fallback uses this (the replacement must be in
/// place before the retry); every planned switch goes through
/// `ensure_device`, which loads with the lock released.
fn load_engine(ctx: &AppCtx, engine: &mut Engine, target: &str) {
    *engine = bring_up(ctx, target);
    refresh_status(ctx, engine);
}

/// `ensure_device`: make `target` the serving engine if it is not already,
/// without waking a graphics card nobody is using.
///
/// THE GPU IS ON DEMAND. For "gpu" this only arms the engine: the worker
/// child is started by `warm_engine` when a take begins and stopped by
/// `release_gpu` when the last one ends, so between takes no process of
/// ours holds a GPU context and a discrete card is free to power down. A
/// worker held open all day kept the card awake on battery, which is the
/// very cost the worker process exists to avoid. The one exception is a
/// model that is not on disk yet: the worker is the one that downloads it,
/// so it comes up once for that and is released again.
pub fn ensure_device(app: &AppHandle, target: &str) {
    switch_engine(app, target, false);
}

/// A take is starting: bring the GPU worker up in the background while the
/// user is still talking, so it is ready by the time there is audio to
/// transcribe. A no-op on the CPU engine.
pub fn warm_engine(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || ensure_live(&app));
}

/// Take-time guarantee: when the GPU serves, the worker is alive before
/// the take reads the engine. Usually `warm_engine` got there first and
/// this returns at once; otherwise the take waits here for the start. The
/// CPU engine is left alone: it was loaded when it was chosen, and a
/// failed load must not turn into a retry on every take.
fn ensure_live(app: &AppHandle) {
    let target = resolve_target(&app.state::<AppCtx>());
    if target == "gpu" {
        switch_engine(app, target, true);
    }
}

/// Whether anything is recording, transcribing or importing right now —
/// the GPU worker must outlive all of it.
fn in_use(ctx: &AppCtx) -> bool {
    ctx.recording.load(Ordering::SeqCst)
        || ctx.busy.load(Ordering::SeqCst)
        || ctx.xscribing.load(Ordering::SeqCst)
        || ctx.importing.load(Ordering::SeqCst)
}

/// Stop the GPU worker if nothing needs it any more; its exit is what
/// hands the graphics card back. Blocks on the switch and engine locks, so
/// background threads only (LOCK LAW above). Checked under the switch
/// lock: a take that begins meanwhile either is seen here, or finds the
/// worker gone and starts a fresh one.
pub fn release_gpu_now(app: &AppHandle) {
    let ctx = app.state::<AppCtx>();
    let _switch = lock(&ctx.switch);
    if in_use(&ctx) {
        return;
    }
    let worker = {
        let mut engine = lock(&ctx.engine);
        let worker = engine.worker.take();
        if worker.is_some() {
            refresh_status(&ctx, &engine);
        }
        worker
    };
    if let Some(w) = worker {
        w.stop();
        eprintln!("GPU worker stopped (idle).");
    }
}

/// `release_gpu_now` off the calling thread, for the hotkey and command
/// paths that must not wait on the engine.
pub fn release_gpu(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || release_gpu_now(&app));
}

/// Swap the serving engine to `target` if needed. Healthy means: the
/// device matches, the model matches the configured one, and for cpu the
/// model is loaded / for gpu the worker child is ALIVE when `live` is
/// asked for (a silently-crashed worker must not count as "already on
/// gpu" or dictation would dead-end), or simply not running when it is
/// not.
///
/// The load itself runs with the engine lock RELEASED: switches are
/// serialized on `AppCtx::switch` instead, so a take or a get_state that
/// lands during a two-minute worker start is served by whatever is live
/// rather than queued behind the load. The outgoing worker is stopped
/// before the replacement load so two workers never hold the GPU at once.
fn switch_engine(app: &AppHandle, target: &str, live: bool) {
    let ctx = app.state::<AppCtx>();
    let _switch = lock(&ctx.switch);
    let (want_model, compute_type) = desired_model(&ctx);
    // Standing by is only possible with the model on disk (see
    // `ensure_device`).
    let standby = target == "gpu"
        && !live
        && app_dir()
            .join("models")
            .join(transcribe::model_file_name(&want_model, &compute_type))
            .exists();
    {
        let mut engine = lock(&ctx.engine);
        let healthy = engine.device == target
            && engine.model_name == want_model
            && match target {
                "gpu" => match &engine.worker {
                    Some(w) => w.alive(),
                    None => !live,
                },
                _ => engine.transcriber.is_some(),
            };
        if healthy {
            refresh_status(&ctx, &engine);
            return;
        }
        if let Some(w) = engine.worker.take() {
            // With a request in flight this kills immediately; the take
            // retries on CPU (never-lose-a-take).
            w.stop();
        }
        if standby {
            *engine = Engine {
                transcriber: None,
                worker: None,
                model_name: want_model,
                device: "gpu".into(),
            };
            refresh_status(&ctx, &engine);
        } else {
            // The worker is gone RIGHT NOW: refresh the chip snapshot
            // before the load, so a mid-load get_state can never claim
            // "GPU" over a dead worker (design rule 8). A loaded CPU
            // model keeps serving.
            if engine.device == "gpu" {
                engine.device = "cpu".into();
                if engine.transcriber.is_none() {
                    engine.model_name = String::new();
                }
            }
            refresh_status(&ctx, &engine);
        }
    }
    if !standby {
        let loaded = bring_up(&ctx, target);
        let mut engine = lock(&ctx.engine);
        // The outgoing in-process CPU model (if any) drops here — or, when
        // an in-flight take still holds its Arc, when that take finishes.
        *engine = loaded;
        refresh_status(&ctx, &engine);
    }
    push_panel(app, "tiroSetEngine", engine_dict(&ctx));
    if !live && !standby {
        // Brought up outside a take (first download of the model): do not
        // leave the worker holding the card.
        release_gpu(app);
    }
}

/// Tear down whatever serves right now — worker stopped (immediately if a
/// request is in flight), CPU model dropped — and refresh the chip
/// snapshot in the same breath: the owner must never see "GPU" while the
/// worker is dead, even for the minutes a follow-up load takes (design
/// rule 8). Clearing `model_name` makes the chip fall back to the
/// configured model — the existing "not ready" presentation — until the
/// reload lands. Callers bring the replacement up via `ensure_device`.
pub fn teardown_engine(ctx: &AppCtx) {
    let mut engine = lock(&ctx.engine);
    if let Some(w) = engine.worker.take() {
        w.stop();
    }
    engine.transcriber = None;
    engine.model_name = String::new();
    refresh_status(ctx, &engine);
}

/// Kill the GPU worker synchronously (quit/restart path): its exit is what
/// releases the GPU context, so it must die BEFORE this process goes away.
///
/// Runs on the MAIN THREAD (tray menu), so it must never wait: `try_lock`
/// — if the engine lock is busy (a model load / GPU spawn / crash-fallback
/// reload) there is no serving worker to take anyway (loads kill the
/// outgoing worker first), and a child mid-spawn is covered by the
/// stdin-EOF orphan backstop when this process exits. `GpuWorker::stop`
/// itself kills immediately when a request is in flight; the mid-transcribe
/// take is abandoned, matching the original's shutdown contract
/// (PORTING_NOTES §8: "never block exit on cleanup").
pub fn stop_worker(app: &AppHandle) {
    let ctx = app.state::<AppCtx>();
    // Mark the shutdown FIRST: the crash-fallback of any take our kill
    // interrupts checks this and abandons the take instead of loading a
    // CPU model into a dying process (PORTING_NOTES §8).
    ctx.shutting_down.store(true, Ordering::SeqCst);
    let worker = match ctx.engine.try_lock() {
        Ok(mut engine) => engine.worker.take(),
        Err(TryLockError::Poisoned(p)) => p.into_inner().worker.take(),
        Err(TryLockError::WouldBlock) => None,
    };
    if let Some(w) = worker {
        w.stop();
    }
}

/// Call `window.<fn>(<json>)` in the panel — the original's `evaluate_js`.
pub fn push_panel(app: &AppHandle, func: &str, payload: serde_json::Value) {
    if let Some(w) = app.get_webview_window("panel") {
        let _ = w.eval(format!("window.{func}({payload})"));
    }
}

/// Call `window.pillSet(state, payload)` in the pill window.
fn push_pill(app: &AppHandle, state: &str, payload: Option<&str>) {
    if let Some(w) = app.get_webview_window("pill") {
        let _ = w.eval(format!(
            "window.pillSet({}, {})",
            json!(state),
            json!(payload)
        ));
    }
}

/// Push a live input level (0..1) to the pill's meter. The `&&` guard keeps
/// the eval harmless against a pill build without `pillLevel`.
fn push_pill_level(app: &AppHandle, level: f32) {
    if let Some(w) = app.get_webview_window("pill") {
        let _ = w.eval(format!("window.pillLevel&&window.pillLevel({level:.3})"));
    }
}

/// While a take is recording, poll the level meter at ~15 Hz and feed the
/// pill. Exits when recording stops or a newer take bumps `level_gen`
/// (the generation guard: a stale pusher must never touch a newer pill).
fn start_level_pusher(app: &AppHandle, ctx: &AppCtx, meter: Arc<audio::LevelMeter>) {
    let gen = ctx.level_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(Duration::from_millis(66));
        let ctx = app.state::<AppCtx>();
        if ctx.level_gen.load(Ordering::SeqCst) != gen || !ctx.recording.load(Ordering::SeqCst) {
            return;
        }
        push_pill_level(&app, audio::perceptual_level(meter.take_peak()));
    });
}

/// Hot-mic backstop: a monitor nobody remembered to stop closes itself.
const MONITOR_MAX_SECS: u64 = 300;

/// Push a live input level (0..1) to the PANEL's settings meter, guarded
/// like the pill push so a panel without the hook is harmless.
fn push_input_level(app: &AppHandle, level: f32) {
    if let Some(w) = app.get_webview_window("panel") {
        let _ = w.eval(format!(
            "window.tiroInputLevel&&window.tiroInputLevel({level:.3})"
        ));
    }
}

/// Start the settings-meter mic monitor: a level-only tap on the SELECTED
/// mic feeding the panel at ~15 Hz with the exact envelope the pill uses
/// (peak-per-poll -> `perceptual_level`), so the two meters feel the same.
/// The cpal stream is !Send, so a dedicated thread owns it (reusing the
/// take pipeline's `Recording` device/rate/format walk, drained every poll
/// so nothing accumulates); stopping is bumping `monitor_gen`. Recording
/// always wins the device: starting is refused mid-take, `start_recording`
/// preempts a live monitor, and the loop double-checks every tick. Pure
/// cpal — the GPU is never touched.
pub fn start_mic_monitor(app: &AppHandle) -> serde_json::Value {
    let ctx = app.state::<AppCtx>();
    if ctx.recording.load(Ordering::SeqCst) {
        return json!({ "ok": false, "error": "Recording in progress" });
    }
    let mic = lock(&ctx.cfg).get("mic_name");
    // Bump first: a re-start supersedes any previous monitor thread.
    let gen = ctx.monitor_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let (tx, rx) = channel();
    let app = app.clone();
    std::thread::spawn(move || match Recording::start(&mic) {
        Ok(rec) => {
            let _ = tx.send(Ok(rec.mic_name().to_string()));
            // LATE-OPEN GUARD: if this open outlived its start request —
            // the caller timed out (it invalidated the gen below) or a
            // stop/re-start/recording superseded it while the mic was
            // opening — close the stream NOW, before the loop: a monitor
            // the UI believes failed must never run as a hot mic.
            if app.state::<AppCtx>().monitor_gen.load(Ordering::SeqCst) != gen {
                drop(rec.stop());
                notify_monitor_ended(&app);
                return;
            }
            let meter = rec.level_meter();
            let started = std::time::Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(66));
                let ctx = app.state::<AppCtx>();
                if ctx.monitor_gen.load(Ordering::SeqCst) != gen
                    || ctx.recording.load(Ordering::SeqCst)
                    || ctx.shutting_down.load(Ordering::SeqCst)
                    || started.elapsed().as_secs() >= MONITOR_MAX_SECS
                {
                    break;
                }
                rec.discard_frames();
                push_input_level(&app, audio::perceptual_level(meter.take_peak()));
            }
            drop(rec.stop()); // close the stream; monitored audio is discarded
            notify_monitor_ended(&app);
        }
        Err(e) => {
            let _ = tx.send(Err(e.to_string()));
        }
    });
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(mic_name)) => json!({ "ok": true, "mic": mic_name }),
        Ok(Err(e)) => json!({ "ok": false, "error": e }),
        Err(_) => {
            // Invalidate this monitor's generation so a late-landing open
            // hits the guard above and closes its stream instead of
            // running a monitor the UI just reported as failed.
            ctx.monitor_gen.fetch_add(1, Ordering::SeqCst);
            json!({ "ok": false, "error": "microphone open timed out" })
        }
    }
}

/// Tell the panel the monitor ended — covers recording-wins, the hot-mic
/// backstop, shutdown and the late-open guard, so the Test button resets.
fn notify_monitor_ended(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("panel") {
        let _ = w.eval("window.tiroInputMonitor&&window.tiroInputMonitor(false)");
    }
}

/// Stop the settings-meter monitor (idempotent; also safe with none live).
pub fn stop_mic_monitor(app: &AppHandle) {
    let ctx = app.state::<AppCtx>();
    ctx.monitor_gen.fetch_add(1, Ordering::SeqCst);
}

/// Show the pill window in the given state, cancelling any pending hide
/// timer first (a fresh state must not be hidden by a stale timer).
fn show_pill(app: &AppHandle, ctx: &AppCtx, state: &str, payload: Option<&str>) {
    if !lock(&ctx.cfg).get_bool("pill") {
        return;
    }
    ctx.pill_gen.fetch_add(1, Ordering::SeqCst);
    // GTK window ops must run on the main thread (callers include hotkey
    // dispatch and transcription workers).
    let a = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(w) = a.get_webview_window("pill") {
            let _ = w.show();
        }
    });
    push_pill(app, state, payload);
    // dock at the configured edge (default bottom-center) after the show settles
    crate::placement::reposition_burst(app, "pill");
}

/// Play the pill's exit animation, then hide the window shortly after
/// (skipped if a newer state arrived meanwhile).
fn hide_pill(app: &AppHandle, ctx: &AppCtx) {
    push_pill(app, "off", None);
    let gen = ctx.pill_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(320));
        let ctx = app.state::<AppCtx>();
        if ctx.pill_gen.load(Ordering::SeqCst) == gen {
            let a = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Some(w) = a.get_webview_window("pill") {
                    let _ = w.hide();
                }
            });
        }
    });
}

/// Arm a delayed hide (done: 1.1 s, error: 2 s), replacing any pending one.
fn arm_pill_hide(app: &AppHandle, ctx: &AppCtx, delay_ms: u64) {
    let gen = ctx.pill_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(delay_ms));
        let ctx = app.state::<AppCtx>();
        if ctx.pill_gen.load(Ordering::SeqCst) == gen {
            hide_pill(&app, &ctx);
        }
    });
}

fn play(ctx: &AppCtx, name: &str) {
    cues::play_cue(&lock(&ctx.cfg), name);
}

/// Set the engine up for the resolved target in the background (startup),
/// then push the engine chip. The CPU model loads here; the GPU only arms
/// (`ensure_device`). Failures leave the engine empty -> "Model not
/// ready" on use, like the original.
pub fn boot_engine(app: AppHandle) {
    std::thread::spawn(move || {
        let target = resolve_target(&app.state::<AppCtx>());
        ensure_device(&app, target);
    });
}

/// `toggle_dictation`: start when idle, stop-and-transcribe when recording.
pub fn toggle_record(app: &AppHandle) {
    let ctx = app.state::<AppCtx>();
    if ctx.busy.load(Ordering::SeqCst) {
        return;
    }
    if !ctx.recording.load(Ordering::SeqCst) {
        start_recording(app, &ctx);
        return;
    }
    if ctx
        .busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    stop_recording(app, &ctx, false);
    ctx.busy.store(false, Ordering::SeqCst);
    // A take too short to transcribe ends right here, with the worker
    // already warmed for it; a real one keeps it (`in_use`).
    release_gpu(app);
}

/// The paste hotkey ("put my words here"). The key that FINISHES a take
/// decides its destination, regardless of which key started it:
/// - idle: start a recording, identical to the dictation key (same pill,
///   cues, level meter) — whether it pastes is decided at stop time
/// - mid-recording: stop the take now; when it completes it is copied (as
///   always) AND pasted at the cursor. (The dictation key stopping the same
///   take makes it clipboard-only instead — see `toggle_record`.)
/// - while transcribing: arm the in-flight take to paste on completion
///
/// Like the dictation key, holding it past the push-to-talk threshold
/// records while held; the hotkey layer re-dispatches here on the release,
/// which lands in the mid-recording arm above — stop, transcribe, copy,
/// paste (see `hotkeys::hold_event`).
pub fn paste_take(app: &AppHandle) {
    let ctx = app.state::<AppCtx>();
    if ctx.busy.load(Ordering::SeqCst) {
        return;
    }
    if ctx.recording.load(Ordering::SeqCst) {
        if ctx
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        stop_recording(app, &ctx, true);
        ctx.busy.store(false, Ordering::SeqCst);
        release_gpu(app);
        return;
    }
    if ctx.xscribing.load(Ordering::SeqCst) {
        // Arm the in-flight take; `finish` consumes this only if that take's
        // session is still current when it completes.
        ctx.paste_session
            .store(ctx.session.load(Ordering::SeqCst), Ordering::SeqCst);
        eprintln!("paste armed for the in-flight take");
        return;
    }
    // Idle: start a take (paste intent). The stop key decides the
    // destination, so this start is exactly a normal start.
    start_recording(app, &ctx);
}

/// Deliver the synthetic Ctrl+V. Returns false on any failure — the callers
/// fall back to the "On clipboard" pill, never an exception.
///
/// The portal restore token is read and persisted by the injection layer
/// itself, through these closures, under its paste lock: two overlapping
/// finishes must never interleave reads/writes of the single-use token.
fn inject_paste(app: &AppHandle, ctx: &AppCtx, text: &str) -> bool {
    let _ = app; // signature symmetry; the injection needs no window handle
    let result = crate::inject::paste_at_cursor(
        text,
        || lock(&ctx.cfg).get("portal_restore_token"),
        |t| lock(&ctx.cfg).set("portal_restore_token", t),
    );
    match result {
        Ok(()) => true,
        Err(e) => {
            eprintln!("paste injection failed ({e}); text stays on the clipboard");
            false
        }
    }
}

fn start_recording(app: &AppHandle, ctx: &AppCtx) {
    if ctx.importing.load(Ordering::SeqCst) {
        // The engine is busy with a file. Say so rather than letting the
        // new session discard the import at its end.
        play(ctx, "error");
        show_pill(app, ctx, "error", Some("Importing a file"));
        arm_pill_hide(app, ctx, 2000);
        return;
    }
    if ctx.capturing.load(Ordering::SeqCst) {
        play(ctx, "error");
        show_pill(app, ctx, "error", Some("Capturing system audio"));
        arm_pill_hide(app, ctx, 2000);
        return;
    }
    // Recording wins the mic: preempt any settings-meter monitor before
    // opening the take's stream (the monitor thread exits within one poll
    // tick and notifies the panel; PipeWire tolerates the brief overlap).
    ctx.monitor_gen.fetch_add(1, Ordering::SeqCst);
    let mic = lock(&ctx.cfg).get("mic_name");
    let (reply_tx, reply_rx) = channel();
    let _ = lock(&ctx.rec_tx).send(RecCmd::Start {
        mic,
        reply: reply_tx,
    });
    let result = reply_rx
        .recv()
        .unwrap_or_else(|_| Err("recorder thread unavailable".to_string()));
    match result {
        Ok((name, rate, meter)) => {
            *lock(&ctx.active_mic) = name.clone();
            ctx.active_rate.store(rate as u64, Ordering::SeqCst);
            ctx.recording.store(true, Ordering::SeqCst);
            warm_engine(app);
            play(ctx, "start");
            show_pill(app, ctx, "recording", None);
            start_level_pusher(app, ctx, meter);
            crate::set_tray_state(app, "recording");
            push_panel(app, "tiroSetRecording", json!(true));
            eprintln!("● Recording on '{name}' @ {rate} Hz");
        }
        Err(err) => {
            // ERRORS-1: a total mic-open failure is a real error — surface a
            // distinct "No microphone" pill and auto-hide it after ~2 s.
            eprintln!("ERROR opening mic: {err}");
            play(ctx, "error");
            show_pill(app, ctx, "error", Some("No microphone"));
            arm_pill_hide(app, ctx, 2000);
        }
    }
}

fn stop_recording(app: &AppHandle, ctx: &AppCtx, paste: bool) {
    ctx.recording.store(false, Ordering::SeqCst);
    push_panel(app, "tiroSetRecording", json!(false));
    let (reply_tx, reply_rx) = channel();
    let _ = lock(&ctx.rec_tx).send(RecCmd::Stop { reply: reply_tx });
    let take = reply_rx.recv().ok().flatten();
    play(ctx, "stop");
    let Some(take) = take else {
        crate::set_tray_state(app, "idle");
        hide_pill(app, ctx);
        play(ctx, "cancel");
        return;
    };
    let rate = take.rate;
    if take.samples.is_empty() || audio::too_short(take.samples.len(), rate) {
        crate::set_tray_state(app, "idle");
        hide_pill(app, ctx);
        play(ctx, "cancel");
        return;
    }
    show_pill(app, ctx, "transcribing", None);
    crate::set_tray_state(app, "transcribing");
    let secs = take.samples.len() as f64 / rate as f64;
    let mic = lock(&ctx.active_mic).clone();
    // Fresh session id for this utterance; clear any leftover cancel flag.
    let session = ctx.session.fetch_add(1, Ordering::SeqCst) + 1;
    // Arm (paste stop) or disarm (plain stop — a stale armed paste from an
    // earlier, now-superseded take must never leak onto this one).
    ctx.paste_session
        .store(if paste { session } else { 0 }, Ordering::SeqCst);
    ctx.cancel_xscribe.store(false, Ordering::SeqCst);
    ctx.xscribing.store(true, Ordering::SeqCst);
    let app = app.clone();
    std::thread::spawn(move || transcribe_worker(app, take, secs, mic, session, None));
}

/// Panel-side import progress (`window.tiroSetImport`): `phase` is
/// "decoding" | "transcribing" | "done" | "error", with the file `name`,
/// `secs` once the length is known, and `error` text on failure. While
/// speakers are being separated the "transcribing" phase also carries a
/// `step` ("downloading speaker models" | "separating speakers") and its
/// `pct` (0-100).
fn push_import(app: &AppHandle, payload: serde_json::Value) {
    push_panel(app, "tiroSetImport", payload);
}

/// Speaker separation asked for on an import take: the panel name the
/// progress is reported under, and the speaker count when known (`None`
/// lets the clustering decide).
pub struct Separate {
    pub name: String,
    pub speakers: Option<usize>,
}

/// Import an audio (or video) file as a take — the "transcribe a file"
/// idea. The decoder turns it into the 16 kHz f32 mono a mic take is
/// resampled to, and from that point it IS a take: the same engine (GPU
/// worker or CPU model, whichever serves), the same vocab prompt,
/// cleanup, corrections, clipboard copy, transcript log and panel entry,
/// all through `transcribe_worker`. The file name rides in the mic column
/// of the log behind a "file:" marker.
///
/// Refused while a recording, a transcription or a capture is in flight:
/// a file must never cost a live take. Decoding runs on the spawned
/// thread (a long file takes a second or two); the panel follows along
/// through `push_import`. With `diarize` the take is separated into
/// speakers after Whisper (see `diarize.rs`); `speakers` fixes their
/// number when the user knows it, `None` lets the clustering decide.
pub fn transcribe_file(
    app: &AppHandle,
    path: PathBuf,
    diarize: bool,
    speakers: Option<usize>,
) -> Result<(), String> {
    let ctx = app.state::<AppCtx>();
    refuse_if_busy(&ctx)?;
    if !path.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    let name = crate::import::file_label(&path);
    let session = begin_import(app, &ctx);
    push_import(app, json!({ "phase": "decoding", "name": name }));
    eprintln!("import: decoding {}", path.display());
    let app = app.clone();
    std::thread::spawn(move || {
        let decoded = crate::import::decode_to_16k(&path);
        run_import_take(
            &app,
            session,
            decoded,
            &name,
            "file",
            "Import failed",
            diarize,
            speakers,
        );
    });
    Ok(())
}

/// Why a file import or a capture cannot start right now.
fn refuse_if_busy(ctx: &AppCtx) -> Result<(), String> {
    if ctx.recording.load(Ordering::SeqCst) || ctx.busy.load(Ordering::SeqCst) {
        return Err("Stop the recording first".into());
    }
    if ctx.capturing.load(Ordering::SeqCst) {
        return Err("A system audio capture is running".into());
    }
    if ctx.xscribing.load(Ordering::SeqCst) {
        return Err("Still transcribing the last take".into());
    }
    Ok(())
}

/// Open the import lane: a fresh session like `stop_recording` (never
/// pastes, clears a stale cancel, marks a transcription in flight),
/// `importing` set so the dictation keys are refused, pill and tray on
/// "transcribing". Returns the session id the take must finish under.
fn begin_import(app: &AppHandle, ctx: &AppCtx) -> u64 {
    let session = ctx.session.fetch_add(1, Ordering::SeqCst) + 1;
    ctx.paste_session.store(0, Ordering::SeqCst);
    ctx.cancel_xscribe.store(false, Ordering::SeqCst);
    ctx.xscribing.store(true, Ordering::SeqCst);
    ctx.importing.store(true, Ordering::SeqCst);
    warm_engine(app);
    show_pill(app, ctx, "transcribing", None);
    crate::set_tray_state(app, "transcribing");
    session
}

/// Finish the import lane: run `samples` (16 kHz mono, or the reason
/// there are none) through `transcribe_worker` under `session`, report
/// every phase to the panel, and release the lane. `marker` is the mic
/// column prefix ("file" or "capture"); `fail_label` the pill text when
/// there is nothing to transcribe; `diarize` asks for speaker separation
/// with `speakers` of them when known.
#[allow(clippy::too_many_arguments)]
fn run_import_take(
    app: &AppHandle,
    session: u64,
    samples: Result<Vec<f32>, String>,
    name: &str,
    marker: &str,
    fail_label: &str,
    diarize: bool,
    speakers: Option<usize>,
) {
    let ctx = app.state::<AppCtx>();
    let samples = samples.and_then(|s| {
        if audio::too_short(s.len(), audio::SAMPLE_RATE) {
            Err("no audio to transcribe (shorter than 0.3 s)".to_string())
        } else {
            Ok(s)
        }
    });
    let samples = match samples {
        Ok(s) => s,
        Err(e) => {
            eprintln!("import failed: {e}");
            ctx.importing.store(false, Ordering::SeqCst);
            if ctx.session.load(Ordering::SeqCst) == session {
                ctx.xscribing.store(false, Ordering::SeqCst);
                crate::set_tray_state(app, "idle");
                play(&ctx, "error");
                show_pill(app, &ctx, "error", Some(fail_label));
                arm_pill_hide(app, &ctx, 2000);
            }
            push_import(app, json!({ "phase": "error", "name": name, "error": e }));
            release_gpu(app);
            return;
        }
    };
    let secs = samples.len() as f64 / f64::from(audio::SAMPLE_RATE);
    eprintln!("import: {name}, {secs:.1} s of audio");
    push_import(
        app,
        json!({ "phase": "transcribing", "name": name, "secs": secs }),
    );
    let take = Take {
        samples,
        rate: audio::SAMPLE_RATE,
        mic_name: name.to_string(),
    };
    let separate = diarize.then(|| Separate {
        name: name.to_string(),
        speakers,
    });
    // The log's mic column carries the source behind a marker, which is
    // also how the panel knows to tag the entry.
    let outcome = transcribe_worker(
        app.clone(),
        take,
        secs,
        format!("{marker}:{name}"),
        session,
        separate,
    );
    ctx.importing.store(false, Ordering::SeqCst);
    release_gpu(app);
    let (phase, error) = match outcome {
        Outcome::Done => ("done", None),
        Outcome::Empty => ("error", Some("No speech found")),
        Outcome::Error => ("error", Some("Transcription failed")),
        Outcome::Model => ("error", Some("Model not ready")),
        Outcome::CopyFail => ("error", Some("Transcribed, but the clipboard copy failed")),
        Outcome::Noop => ("error", Some("Cancelled")),
    };
    push_import(
        app,
        json!({ "phase": phase, "name": name, "secs": secs, "error": error }),
    );
}

/// A running system-audio capture: the loopback/monitor stream, the
/// microphone track when the user asked for it (owned by the recorder
/// thread like any mic take), and when it started.
pub struct CaptureSession {
    sys: crate::capture::SystemCapture,
    with_mic: bool,
    started: Instant,
    /// Separate the speakers when the capture is transcribed, and how
    /// many there are when the user said.
    diarize: bool,
    speakers: Option<usize>,
}

/// Panel-side capture state (`window.tiroSetCapture`).
fn push_capture(app: &AppHandle, ctx: &AppCtx) {
    push_panel(app, "tiroSetCapture", capture_dict(ctx));
}

pub fn capture_dict(ctx: &AppCtx) -> serde_json::Value {
    let cap = lock(&ctx.capture);
    match cap.as_ref() {
        Some(c) => json!({
            "active": true,
            "source": c.sys.source,
            "mic": c.with_mic,
            "secs": c.started.elapsed().as_secs_f64(),
        }),
        None => json!({ "active": false }),
    }
}

/// Start recording what the machine plays through `output` (a row of
/// `capture::list_outputs`, empty = the default device), plus the
/// configured microphone when `with_mic`. The pill shows "recording" with
/// the system level; the dictation keys are refused meanwhile; Stop in
/// the panel (`stop_system_capture`) transcribes it like an imported file
/// (separating the speakers when `diarize`), Ctrl+Alt+X (`cancel_record`)
/// throws it away.
pub fn start_system_capture(
    app: &AppHandle,
    output: &str,
    with_mic: bool,
    diarize: bool,
    speakers: Option<usize>,
) -> Result<(), String> {
    let ctx = app.state::<AppCtx>();
    refuse_if_busy(&ctx)?;
    let sys = crate::capture::SystemCapture::start(output)?;
    let mut mic_ok = false;
    if with_mic {
        ctx.monitor_gen.fetch_add(1, Ordering::SeqCst);
        let mic = lock(&ctx.cfg).get("mic_name");
        let (reply_tx, reply_rx) = channel();
        let _ = lock(&ctx.rec_tx).send(RecCmd::Start {
            mic,
            reply: reply_tx,
        });
        match reply_rx
            .recv()
            .unwrap_or_else(|_| Err("recorder thread unavailable".to_string()))
        {
            Ok((name, rate, _meter)) => {
                mic_ok = true;
                eprintln!("capture: microphone '{name}' @ {rate} Hz joins the capture");
            }
            Err(e) => eprintln!("capture: microphone unavailable ({e}); system audio only"),
        }
    }
    let meter = sys.level_meter();
    let source = sys.source.clone();
    *lock(&ctx.capture) = Some(CaptureSession {
        sys,
        with_mic: mic_ok,
        started: Instant::now(),
        diarize,
        speakers,
    });
    ctx.capturing.store(true, Ordering::SeqCst);
    play(&ctx, "start");
    show_pill(app, &ctx, "recording", None);
    start_level_pusher(app, &ctx, meter);
    crate::set_tray_state(app, "recording");
    push_capture(app, &ctx);
    eprintln!("● Capturing system audio from '{source}' (mic: {mic_ok})");
    Ok(())
}

/// Stop the capture and transcribe it through the import lane. The system
/// track and the microphone track are mixed into one take.
pub fn stop_system_capture(app: &AppHandle) -> Result<(), String> {
    let ctx = app.state::<AppCtx>();
    let Some(session) = lock(&ctx.capture).take() else {
        return Err("No capture is running".into());
    };
    ctx.capturing.store(false, Ordering::SeqCst);
    ctx.level_gen.fetch_add(1, Ordering::SeqCst);
    play(&ctx, "stop");
    let name = session.sys.source.clone();
    let mic_take = if session.with_mic {
        let (reply_tx, reply_rx) = channel();
        let _ = lock(&ctx.rec_tx).send(RecCmd::Stop { reply: reply_tx });
        reply_rx.recv().ok().flatten()
    } else {
        None
    };
    let secs = session.started.elapsed().as_secs_f64();
    let (diarize, speakers) = (session.diarize, session.speakers);
    push_capture(app, &ctx);
    let import_session = begin_import(app, &ctx);
    push_import(app, json!({ "phase": "decoding", "name": name }));
    let app = app.clone();
    std::thread::spawn(move || {
        let sys = session.sys.stop();
        let mixed = match mic_take {
            Some(mic) => {
                let mic16 = audio::resample_to_16k(&mic.samples, mic.rate);
                crate::capture::mix(&sys, &mic16)
            }
            None => sys,
        };
        eprintln!(
            "capture: stopped after {secs:.1} s, {} samples",
            mixed.len()
        );
        run_import_take(
            &app,
            import_session,
            Ok(mixed),
            &name,
            "capture",
            "Capture failed",
            diarize,
            speakers,
        );
    });
    Ok(())
}

/// Throw a running capture away (Ctrl+Alt+X).
fn cancel_system_capture(app: &AppHandle, ctx: &AppCtx) {
    let Some(session) = lock(&ctx.capture).take() else {
        return;
    };
    ctx.capturing.store(false, Ordering::SeqCst);
    ctx.level_gen.fetch_add(1, Ordering::SeqCst);
    if session.with_mic {
        let _ = lock(&ctx.rec_tx).send(RecCmd::Cancel);
    }
    std::thread::spawn(move || drop(session.sys.stop()));
    crate::set_tray_state(app, "idle");
    hide_pill(app, ctx);
    play(ctx, "cancel");
    push_capture(app, ctx);
    eprintln!("capture cancelled");
}

#[derive(Clone, Copy)]
enum Outcome {
    Done,
    Empty,
    Error,
    Model,
    CopyFail,
    Noop,
}

/// What a failed GPU take retries on (never-lose-a-take).
enum Retry {
    Gpu(Arc<GpuWorker>),
    Cpu(Arc<Transcriber>),
}

/// The crash-fallback's decision core, pure so it can be unit-tested (the
/// full interleaving needs live worker child processes, which headless
/// tests cannot spawn). Inputs describe the engine at fallback time:
/// - `ours`: the engine still serves (or has an empty slot for) the very
///   worker whose request just failed,
/// - `replacement_alive`: a DIFFERENT, live worker was installed meanwhile
///   (a concurrent device swap / model change),
/// - `allow_gpu`: this take has not burnt its one GPU retry yet,
/// - `has_transcriber`: a CPU model is loaded.
#[derive(Debug, PartialEq)]
enum FallbackRoute {
    /// Reap the failed/absent worker, load the CPU model, retry there.
    TeardownLoadCpu,
    /// Retry through the live replacement worker.
    ReplacementGpu,
    /// Retry on the already-loaded CPU model.
    ExistingCpu,
    /// A live replacement exists but this take may not use the GPU again,
    /// and no CPU model is loaded: killing a healthy worker to load one
    /// would punish an engine that did nothing wrong — give up (Error is
    /// allowed only when no engine can be obtained; two GPU engines have
    /// already failed this take by then).
    GiveUp,
}

fn fallback_route(
    ours: bool,
    replacement_alive: bool,
    allow_gpu: bool,
    has_transcriber: bool,
) -> FallbackRoute {
    if ours {
        FallbackRoute::TeardownLoadCpu
    } else if replacement_alive && allow_gpu {
        FallbackRoute::ReplacementGpu
    } else if has_transcriber {
        FallbackRoute::ExistingCpu
    } else if replacement_alive {
        FallbackRoute::GiveUp
    } else {
        FallbackRoute::TeardownLoadCpu
    }
}

/// Apply `fallback_route` under the engine lock and hand back the engine
/// this take retries on. Returns `None` only when no engine could be
/// obtained at all (CPU load failed, or `GiveUp`). Holding the engine
/// lock across the CPU load here is safe: nothing main-thread-reachable
/// ever waits on it (LOCK LAW above).
fn fallback_target(
    ctx: &AppCtx,
    failed: Option<&Arc<GpuWorker>>,
    allow_gpu: bool,
    model_name: &mut String,
    flipped: &mut bool,
) -> Option<Retry> {
    let mut engine = lock(&ctx.engine);
    let ours = match (&engine.worker, failed) {
        (Some(cur), Some(f)) => Arc::ptr_eq(cur, f),
        (None, _) => engine.device == "gpu",
        (Some(_), None) => false,
    };
    let replacement_alive = !ours && engine.worker.as_ref().is_some_and(|w| w.alive());
    match fallback_route(
        ours,
        replacement_alive,
        allow_gpu,
        engine.transcriber.is_some(),
    ) {
        FallbackRoute::TeardownLoadCpu => {
            if let Some(w) = engine.worker.take() {
                w.stop();
            }
            // The worker is gone RIGHT NOW — the chip must stop claiming
            // GPU for the whole CPU load that follows (design rule 8).
            refresh_status(ctx, &engine);
            load_engine(ctx, &mut engine, "cpu");
            *flipped = true;
            *model_name = engine.model_name.clone();
            engine.transcriber.clone().map(Retry::Cpu)
        }
        FallbackRoute::ReplacementGpu => {
            *model_name = engine.model_name.clone();
            engine.worker.clone().map(Retry::Gpu)
        }
        FallbackRoute::ExistingCpu => {
            *model_name = engine.model_name.clone();
            engine.transcriber.clone().map(Retry::Cpu)
        }
        FallbackRoute::GiveUp => None,
    }
}

/// Transcribe off the command thread, then copy + log. An error can never
/// skip `finish` — the pill must never wedge on "transcribing": every exit
/// from the closure maps to an `Outcome`, and a panic anywhere inside it
/// (whisper bindings, clipboard, log IO) is caught and treated as an error
/// rather than killing the thread with the pill still showing.
///
/// `separate` (import takes only) adds the speaker-separation step after
/// Whisper: the take is decoded with word timestamps, `diarize::diarize`
/// finds the turns, and the merged "Speaker N:" text becomes the verbatim
/// text, the clipboard copy and the log entry. A separation failure never
/// costs the take — the plain transcript goes through instead.
fn transcribe_worker(
    app: AppHandle,
    take: Take,
    secs: f64,
    mic: String,
    session: u64,
    separate: Option<Separate>,
) -> Outcome {
    let ctx = app.state::<AppCtx>();
    let mut clean: Option<String> = None;
    let mut rec: Option<store::Rec> = None;
    let mut is_vault = true;
    let worker = std::panic::AssertUnwindSafe(|| {
        // Serialize takes like the original's `_xscribe_lock`. Only sibling
        // transcribe workers ever contend here — the engine lock is NOT held
        // across the whisper call (the freeze of record: a main-thread
        // get_state IPC queued behind it and wedged the whole GTK loop,
        // pill, tray and exit path included).
        let _serial = lock(&ctx.xscribe);
        let audio16 = audio::resample_to_16k(&take.samples, take.rate);
        // Cut the room tone off both ends before whisper sees it: trailing
        // silence is where it invents a closing "Thank you." (see
        // audio::trim_silence). The 0.3 s guard above already ran on the
        // raw take, so an all-quiet take still reaches the engine whole.
        let audio16 = {
            let (start, end) = audio::silence_bounds(&audio16);
            if start > 0 || end < audio16.len() {
                eprintln!(
                    "silence gate: kept {:.2}s of {:.2}s",
                    (end - start) as f64 / f64::from(audio::SAMPLE_RATE),
                    audio16.len() as f64 / f64::from(audio::SAMPLE_RATE)
                );
            }
            audio16[start..end].to_vec()
        };
        let (cleanup_mode, vocab) = {
            let cfg = lock(&ctx.cfg);
            (
                cfg.get("clipboard_cleanup"),
                transcribe::get_vocab_prompt(&app_dir(), &cfg),
            )
        };
        let corrections = crate::vocab::read_corrections(&app_dir());
        /// What serves this take, cloned out of the engine under a short
        /// lock; the transcription runs on the Arcs with the lock released.
        enum Serving {
            Gpu(Option<Arc<GpuWorker>>),
            Cpu(Option<Arc<Transcriber>>),
        }
        // The GPU worker runs only around takes; normally it came up while
        // this one was being recorded.
        ensure_live(&app);
        let (serving, mut model_name) = {
            let engine = lock(&ctx.engine);
            // The chip snapshot becomes this take's start-time truth
            // (design rule 8) for any get_state that lands mid-take.
            refresh_status(&ctx, &engine);
            let serving = if engine.device == "gpu" {
                Serving::Gpu(engine.worker.clone())
            } else {
                Serving::Cpu(engine.transcriber.clone())
            };
            (serving, engine.model_name.clone())
        };
        // GPU can afford accuracy (beam 5); CPU stays fast (beam 1). A
        // take headed for speaker separation asks for word timestamps.
        let words = separate.is_some();
        let on_cpu = |t: &Transcriber| -> Result<Transcript, String> {
            if words {
                t.transcribe_words(&audio16, 1, vocab.as_deref())
            } else {
                t.transcribe(&audio16, 1, vocab.as_deref())
                    .map(Transcript::plain)
            }
        };
        let on_gpu = |w: &GpuWorker| -> Result<Transcript, String> {
            if words {
                w.transcribe_words(&audio16, 5, vocab.as_deref())
            } else {
                w.transcribe(&audio16, 5, vocab.as_deref())
                    .map(Transcript::plain)
            }
        };
        let mut engine_flipped = false;
        let (transcript, device) = match serving {
            Serving::Cpu(None) => {
                eprintln!("transcribe skipped: model not ready");
                return Outcome::Model;
            }
            Serving::Cpu(Some(t)) => match on_cpu(&t) {
                Ok(text) => (text, "cpu".to_string()),
                Err(e) => {
                    eprintln!("transcribe failed: {e}");
                    return Outcome::Error;
                }
            },
            Serving::Gpu(gpu) => {
                let result = gpu
                    .as_deref()
                    .ok_or_else(|| "GPU worker already gone".to_string())
                    .and_then(on_gpu);
                match result {
                    Ok(text) => (text, "gpu".to_string()),
                    Err(e) => {
                        // The worker died MID-TAKE — crashed, timed out, or
                        // deliberately killed (device swap, model change,
                        // shutdown). The take must not be lost: retry the
                        // SAME audio on whatever the engine serves now
                        // (`fallback_target`); at most one retry lands on a
                        // replacement GPU worker, after that it goes CPU.
                        let mut err = e;
                        let mut failed = gpu;
                        let mut allow_gpu = true;
                        loop {
                            if ctx.shutting_down.load(Ordering::SeqCst) {
                                // Exit in progress: do not load models into
                                // a dying process. PORTING_NOTES §8: never
                                // block exit on cleanup — take abandoned.
                                eprintln!(
                                    "gpu-worker: request failed ({err}); \
                                     take abandoned at exit"
                                );
                                return Outcome::Noop;
                            }
                            // Only a real crash latches the GPU off (the
                            // periodic re-probe can lift it later). A
                            // deliberate kill must not cost 10 minutes of
                            // CPU-only service; an unattributable failure
                            // (worker already gone) means a deliberate
                            // taker was involved, so no latch either — the
                            // power watcher still latches a silently-dead
                            // worker it finds on its own.
                            let crashed = failed.as_deref().is_some_and(|w| !w.was_stopped());
                            if crashed {
                                ctx.gpu_ok.store(false, Ordering::SeqCst);
                            }
                            eprintln!(
                                "gpu-worker: request failed ({err}); \
                                 retrying this take on the serving engine"
                            );
                            match fallback_target(
                                &ctx,
                                failed.as_ref(),
                                allow_gpu,
                                &mut model_name,
                                &mut engine_flipped,
                            ) {
                                None => {
                                    eprintln!("no engine available for the retry");
                                    return Outcome::Error;
                                }
                                Some(Retry::Cpu(t)) => match on_cpu(&t) {
                                    Ok(text) => break (text, "cpu".to_string()),
                                    Err(e) => {
                                        eprintln!("transcribe failed: {e}");
                                        return Outcome::Error;
                                    }
                                },
                                Some(Retry::Gpu(w)) => {
                                    match on_gpu(&w) {
                                        Ok(text) => break (text, "gpu".to_string()),
                                        Err(e) => {
                                            // One GPU retry per take; the
                                            // next round goes CPU-ward.
                                            err = e;
                                            failed = Some(w);
                                            allow_gpu = false;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        };
        if engine_flipped {
            // chip: GPU -> CPU, immediately (after releasing the lock)
            push_panel(&app, "tiroSetEngine", engine_dict(&ctx));
        }
        // STATE-2: a cancel issued during transcription aborts before copy/write.
        if ctx.cancel_xscribe.load(Ordering::SeqCst)
            || ctx.session.load(Ordering::SeqCst) != session
        {
            eprintln!("transcription discarded (cancelled / superseded)");
            return Outcome::Noop;
        }
        let Transcript {
            text: mut verbatim,
            words: timed,
        } = transcript;
        if verbatim.is_empty() {
            return Outcome::Empty;
        }
        // Speaker separation: turns from the audio, merged onto the timed
        // words. Progress rides the import panel's "transcribing" phase as
        // a step + percentage. Any failure keeps the plain transcript.
        let mut speakers = 0usize;
        if let Some(sep) = separate.as_ref().filter(|_| !timed.is_empty()) {
            let step = |step: &str, pct: i64| {
                push_import(
                    &app,
                    json!({
                        "phase": "transcribing", "name": sep.name, "secs": secs,
                        "step": step, "pct": pct,
                    }),
                );
            };
            let models_dir = app_dir().join("models");
            let mut last_pct: i64 = -1;
            let models = if crate::diarize::models_installed(&models_dir) {
                Ok(())
            } else {
                step("downloading speaker models", 0);
                crate::diarize::ensure_models(&models_dir, &mut |done, total| {
                    if let Some(total) = total.filter(|t| *t > 0) {
                        let pct = (done * 100 / total) as i64;
                        if pct > last_pct {
                            last_pct = pct;
                            step("downloading speaker models", pct);
                        }
                    }
                    !ctx.cancel_xscribe.load(Ordering::SeqCst)
                })
                .map(|_| ())
            };
            let turns = models.and_then(|()| {
                step("separating speakers", 0);
                last_pct = -1;
                let started = Instant::now();
                let turns = crate::diarize::diarize_in(&models_dir, &audio16, sep.speakers, |p| {
                    let pct = (p * 100.0) as i64;
                    if pct > last_pct {
                        last_pct = pct;
                        step("separating speakers", pct);
                    }
                });
                if let Ok(t) = &turns {
                    eprintln!(
                        "speakers: {} turns in {:.1}s for {secs:.1}s of audio",
                        t.len(),
                        started.elapsed().as_secs_f64()
                    );
                }
                turns
            });
            match turns {
                Ok(turns) => {
                    let labelled = crate::diarize::speaker_text(&timed, &turns);
                    if labelled.speakers > 0 {
                        verbatim = labelled.text;
                        speakers = labelled.speakers;
                    } else {
                        eprintln!("speakers: no turns found; keeping the plain transcript");
                    }
                }
                Err(e) if e == transcribe::DOWNLOAD_CANCELLED => {}
                Err(e) => {
                    eprintln!("speaker separation failed ({e}); keeping the plain transcript")
                }
            }
            // A cancel during the separation phase still discards the take.
            if ctx.cancel_xscribe.load(Ordering::SeqCst)
                || ctx.session.load(Ordering::SeqCst) != session
            {
                eprintln!("transcription discarded (cancelled / superseded)");
                return Outcome::Noop;
            }
        }
        // STATE-3: never copy "" — all-fillers falls back to verbatim.
        // Vocabulary corrections apply to the clipboard/clean layer only;
        // the verbatim transcript below is logged unchanged. A separated
        // take is cleaned paragraph by paragraph so the "Speaker N:"
        // labels and the blank lines between speakers survive.
        let clean_body = |body: &str| {
            crate::vocab::apply_corrections(
                &clipboard::clipboard_text(body, &cleanup_mode),
                &corrections,
            )
        };
        let text = if speakers > 0 {
            crate::diarize::map_paragraphs(&verbatim, clean_body)
        } else {
            clean_body(&verbatim)
        };
        if let Err(e) = clipboard::copy(&text) {
            eprintln!("clipboard copy failed: {e}");
            return Outcome::CopyFail;
        }
        clean = Some(text.clone());
        let cfg = lock(&ctx.cfg);
        let model_for_log = if model_name.is_empty() {
            cfg.get("model")
        } else {
            model_name
        };
        match store::write_log(
            &cfg,
            &verbatim,
            &text,
            &mic,
            &model_for_log,
            &device,
            secs,
            speakers,
        ) {
            Ok((vault, r)) => {
                is_vault = vault;
                rec = Some(r);
            }
            Err(e) => {
                // clipboard already has the text; still finish "done"
                eprintln!("log write failed (unexpected): {e}");
            }
        }
        Outcome::Done
    });
    let outcome = std::panic::catch_unwind(worker).unwrap_or_else(|_| {
        eprintln!("transcribe worker panicked; treating as transcription error");
        Outcome::Error
    });
    // Only clear the in-flight flag if we are still the current session.
    if ctx.session.load(Ordering::SeqCst) == session {
        ctx.xscribing.store(false, Ordering::SeqCst);
    }
    finish(&app, &ctx, outcome, clean, rec, is_vault, session);
    // The take is over: hand the graphics card back unless another take
    // is already under way. (An import clears its own flag after this
    // returns and releases there.)
    release_gpu(&app);
    outcome
}

/// `_finish`: resolve pill/cue/panel after a take, never clobbering a newer
/// recording's pill (STATE-1).
fn finish(
    app: &AppHandle,
    ctx: &AppCtx,
    outcome: Outcome,
    clean: Option<String>,
    rec: Option<store::Rec>,
    is_vault: bool,
    session: u64,
) {
    if matches!(outcome, Outcome::Noop) {
        return;
    }
    let stale =
        ctx.recording.load(Ordering::SeqCst) || ctx.session.load(Ordering::SeqCst) != session;
    if !stale {
        // a newer recording owns the tray, otherwise this take is over
        crate::set_tray_state(app, "idle");
    }
    // Consume the armed paste — for ANY outcome, so a failed take can't leave
    // it lingering — but only while this take's session is still current; a
    // superseded take must never paste (its swap here targets a dead id).
    let wants_paste = !stale && ctx.paste_session.swap(0, Ordering::SeqCst) == session;

    if let (Outcome::Done, Some(clean)) = (&outcome, &clean) {
        play(ctx, "done");
        eprintln!("✓ Copied: {clean}");
        {
            let cfg = lock(&ctx.cfg);
            if let Some(rec) = &rec {
                push_panel(app, "tiroAddEntry", store::entry_from_rec(rec, &cfg));
            }
            let path = store::log_dir(&cfg)
                .map(|(p, _)| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            push_panel(
                app,
                "tiroSetStorage",
                json!({ "fallback": !is_vault, "path": path }),
            );
        }
        if stale {
            return; // a newer recording owns the pill now
        }
        if wants_paste && !inject_paste(app, ctx, clean) {
            // Injection failed — the text is safely on the clipboard; say so
            // instead of the normal done pill, then hide on the done timing.
            show_pill(app, ctx, "error", Some("On clipboard"));
            arm_pill_hide(app, ctx, 1100);
            return;
        }
        show_pill(app, ctx, "done", None);
        arm_pill_hide(app, ctx, 1100);
        return;
    }

    if stale {
        return;
    }

    match outcome {
        Outcome::Error => {
            play(ctx, "error");
            eprintln!("(transcription error)");
            show_pill(app, ctx, "error", Some("Transcription failed"));
            arm_pill_hide(app, ctx, 2000);
        }
        Outcome::Model => {
            play(ctx, "error");
            eprintln!("(model not ready)");
            show_pill(app, ctx, "error", Some("Model not ready"));
            arm_pill_hide(app, ctx, 2000);
        }
        Outcome::CopyFail => {
            play(ctx, "error");
            eprintln!("(clipboard copy failed)");
            show_pill(app, ctx, "error", Some("Copy failed"));
            arm_pill_hide(app, ctx, 2000);
        }
        _ => {
            play(ctx, "cancel");
            eprintln!("(no speech detected)");
            hide_pill(app, ctx);
        }
    }
}

/// `cancel_dictation`: discard the current recording, or flag an in-flight
/// transcription to abort; idle press is a no-op.
pub fn cancel_record(app: &AppHandle) {
    let ctx = app.state::<AppCtx>();
    if ctx.busy.load(Ordering::SeqCst) {
        return;
    }
    if ctx.capturing.load(Ordering::SeqCst) {
        cancel_system_capture(app, &ctx);
        return;
    }
    if !ctx.recording.load(Ordering::SeqCst) {
        if !ctx.xscribing.load(Ordering::SeqCst) {
            return;
        }
        ctx.cancel_xscribe.store(true, Ordering::SeqCst);
        ctx.paste_session.store(0, Ordering::SeqCst); // cancelled take never pastes
        crate::set_tray_state(app, "idle");
        hide_pill(app, &ctx);
        play(&ctx, "cancel");
        eprintln!("transcription cancelled");
        return;
    }
    ctx.recording.store(false, Ordering::SeqCst);
    let _ = lock(&ctx.rec_tx).send(RecCmd::Cancel);
    crate::set_tray_state(app, "idle");
    push_panel(app, "tiroSetRecording", json!(false));
    hide_pill(app, &ctx);
    play(&ctx, "cancel");
    eprintln!("recording cancelled");
    release_gpu(app);
}

#[cfg(test)]
mod app_dir_tests {
    use super::{adopt_strays_into, dev_crate_root, dir_is_writable};
    use std::fs;
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    #[test]
    fn write_probe_reports_writable_and_leaves_nothing_behind() {
        let dir = TempDir::new().unwrap();
        assert!(dir_is_writable(dir.path()));
        assert!(fs::read_dir(dir.path()).unwrap().next().is_none());
        // a directory that does not exist cannot take the probe
        assert!(!dir_is_writable(&dir.path().join("missing")));
    }

    fn set_mtime(path: &std::path::Path, when: SystemTime) {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    #[test]
    fn dev_crate_root_walks_out_of_the_target_tree() {
        let dir = TempDir::new().unwrap();
        let crate_dir = dir.path().join("src-tauri");
        let exe_dir = crate_dir.join("target").join("release");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::write(crate_dir.join("Cargo.toml"), "[package]\n").unwrap();
        assert_eq!(dev_crate_root(&exe_dir), Some(crate_dir.clone()));
        // test binaries live one level deeper (target/<profile>/deps)
        let deps = exe_dir.join("deps");
        fs::create_dir_all(&deps).unwrap();
        assert_eq!(dev_crate_root(&deps), Some(crate_dir));
    }

    #[test]
    fn dev_crate_root_is_none_outside_a_cargo_tree() {
        let dir = TempDir::new().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        assert_eq!(dev_crate_root(&bin), None, "installed exe: no crate root");
        // a `target` dir without Cargo.toml next to it is not a cargo tree
        let odd = dir.path().join("target").join("release");
        fs::create_dir_all(&odd).unwrap();
        assert_eq!(dev_crate_root(&odd), None);
    }

    #[test]
    fn strays_adopt_newest_and_never_clobber_canonical() {
        let root = TempDir::new().unwrap();
        let canonical = root.path().join("canonical");
        let old_cwd = root.path().join("old-cwd");
        let home = root.path().join("home");
        for d in [&canonical, &old_cwd, &home] {
            fs::create_dir_all(d).unwrap();
        }
        // canonical already has a config.ini -> must stay untouched
        fs::write(canonical.join("config.ini"), "[general]\ntheme = dark\n").unwrap();
        fs::write(old_cwd.join("config.ini"), "[general]\ntheme = light\n").unwrap();
        // vocab.txt exists in both strays -> the newest one wins
        fs::write(old_cwd.join("vocab.txt"), "old words\n").unwrap();
        fs::write(home.join("vocab.txt"), "new words\n").unwrap();
        let now = SystemTime::now();
        set_mtime(&old_cwd.join("vocab.txt"), now - Duration::from_secs(600));
        set_mtime(&home.join("vocab.txt"), now - Duration::from_secs(60));
        // corrections.txt only in the autostart-era home dir
        fs::write(home.join("corrections.txt"), "tyro => Tiro\n").unwrap();
        adopt_strays_into(&canonical, &[old_cwd.clone(), home.clone()]);
        assert_eq!(
            fs::read_to_string(canonical.join("config.ini")).unwrap(),
            "[general]\ntheme = dark\n",
            "existing canonical config must never be overwritten"
        );
        assert_eq!(
            fs::read_to_string(canonical.join("vocab.txt")).unwrap(),
            "new words\n",
            "most recently modified stray wins"
        );
        assert_eq!(
            fs::read_to_string(canonical.join("corrections.txt")).unwrap(),
            "tyro => Tiro\n"
        );
        // strays are copied, not moved
        assert!(old_cwd.join("vocab.txt").exists());
        assert!(home.join("vocab.txt").exists());
    }

    #[test]
    fn adoption_skips_the_canonical_dir_and_handles_nothing_to_do() {
        let root = TempDir::new().unwrap();
        let canonical = root.path().join("app");
        fs::create_dir_all(&canonical).unwrap();
        // canonical listed as its own candidate (CWD == app dir in dev
        // launches) must not self-copy or invent files
        adopt_strays_into(&canonical, std::slice::from_ref(&canonical));
        assert!(!canonical.join("config.ini").exists());
        assert!(!canonical.join("vocab.txt").exists());
        assert!(!canonical.join("corrections.txt").exists());
    }
}

#[cfg(test)]
mod lock_tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Instant;

    /// Regression guard for the tray-Restart freeze: `engine_dict` is
    /// reached from the main thread (get_state IPC) and must return
    /// promptly — with the last-known snapshot — while the engine lock is
    /// held by engine-length work (a transcription-era hold, a CPU model
    /// load, a GPU spawn). On the old shape `engine_dict` blocked on
    /// `lock(&ctx.engine)` and this test fails on the elapsed-time assert.
    #[test]
    fn engine_dict_returns_snapshot_while_engine_lock_is_held() {
        let ctx = AppCtx::new();
        {
            let mut engine = lock(&ctx.engine);
            engine.model_name = "large-v3-turbo".into();
            engine.device = "cpu".into();
            refresh_status(&ctx, &engine);
        }
        let ctx = &ctx;
        std::thread::scope(|s| {
            let (locked_tx, locked_rx) = channel();
            s.spawn(move || {
                // Simulate a load/take holding the engine lock for 3 s.
                let _engine = lock(&ctx.engine);
                locked_tx.send(()).expect("test channel");
                std::thread::sleep(Duration::from_secs(3));
            });
            locked_rx.recv().expect("holder thread locked");
            let t0 = Instant::now();
            let dict = engine_dict(ctx);
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "engine_dict blocked on the busy engine lock ({}s)",
                t0.elapsed().as_secs_f64()
            );
            assert_eq!(dict["model"], "large-v3-turbo", "snapshot model served");
            assert_eq!(dict["device"], "CPU", "snapshot device served");
        });
    }

    /// D1 decision table for the crash-fallback. The full interleaving
    /// (kill a live worker mid-request, install a replacement, drive the
    /// fallback) needs real worker child processes, which a headless test
    /// cannot spawn — so the extracted pure core carries the coverage.
    #[test]
    fn fallback_route_never_discards_a_recoverable_take() {
        use FallbackRoute::*;
        // Engine still serves the failed worker (or its empty slot):
        // reap + load CPU, regardless of anything else.
        assert_eq!(fallback_route(true, false, true, false), TeardownLoadCpu);
        assert_eq!(fallback_route(true, false, false, true), TeardownLoadCpu);
        // The D1 incident shape: a live replacement worker was installed
        // between the deliberate kill and the fallback's lock — the take
        // retries THROUGH it, it is not an error.
        assert_eq!(fallback_route(false, true, true, false), ReplacementGpu);
        // Replacement present but this take already burnt its GPU retry:
        // prefer a loaded CPU model; with none, give up rather than kill
        // a healthy worker.
        assert_eq!(fallback_route(false, true, false, true), ExistingCpu);
        assert_eq!(fallback_route(false, true, false, false), GiveUp);
        // Engine flipped to CPU meanwhile: retry there.
        assert_eq!(fallback_route(false, false, true, true), ExistingCpu);
        // Nothing serves at all: load CPU and retry.
        assert_eq!(fallback_route(false, false, true, false), TeardownLoadCpu);
        assert_eq!(fallback_route(false, false, false, false), TeardownLoadCpu);
    }

    /// D2: a teardown must refresh the chip snapshot IMMEDIATELY — the
    /// owner must never see the old model while a replacement load is
    /// still running. The device stays "gpu": the engine is still set to
    /// serve from the graphics card, and no worker between takes is the
    /// normal state, not a dead one.
    #[test]
    fn teardown_refreshes_the_chip_snapshot_at_once() {
        let ctx = AppCtx::new();
        {
            let mut engine = lock(&ctx.engine);
            engine.model_name = "large-v3-turbo".into();
            engine.device = "gpu".into();
        }
        *lock(&ctx.status) = EngineStatus {
            model: "large-v3-turbo".into(),
            device: "gpu".into(),
        };
        teardown_engine(&ctx);
        let s = lock(&ctx.status).clone();
        assert_eq!(s.model, "", "model falls back to the configured one");
        assert_eq!(s.device, "gpu", "standing by for the next take");
    }

    /// When the engine lock is free, `engine_dict` must serve (and cache)
    /// the LIVE truth, not a stale snapshot — a silently-changed engine
    /// shows through on the next idle read.
    #[test]
    fn engine_dict_refreshes_snapshot_when_engine_is_free() {
        let ctx = AppCtx::new();
        lock(&ctx.engine).model_name = "base.en".into();
        let dict = engine_dict(&ctx);
        assert_eq!(dict["model"], "base.en");
        assert_eq!(dict["device"], "CPU", "no live worker -> CPU");
        assert_eq!(lock(&ctx.status).model, "base.en", "snapshot refreshed");
    }

    /// The GPU worker may only be released when nothing records,
    /// transcribes or imports: each of those flags alone keeps it.
    #[test]
    fn worker_is_in_use_through_every_stage_of_a_take() {
        let ctx = AppCtx::new();
        assert!(!in_use(&ctx), "idle app holds nothing");
        for flag in [&ctx.recording, &ctx.busy, &ctx.xscribing, &ctx.importing] {
            flag.store(true, Ordering::SeqCst);
            assert!(in_use(&ctx));
            flag.store(false, Ordering::SeqCst);
        }
        assert!(!in_use(&ctx));
    }

    /// An armed GPU engine without a worker is the idle state and reads
    /// "GPU"; the CPU engine reads "CPU".
    #[test]
    fn chip_reads_gpu_while_standing_by() {
        let ctx = AppCtx::new();
        {
            let mut engine = lock(&ctx.engine);
            engine.model_name = "base.en".into();
            engine.device = "gpu".into();
        }
        assert_eq!(engine_dict(&ctx)["device"], "GPU");
        lock(&ctx.engine).device = "cpu".into();
        assert_eq!(engine_dict(&ctx)["device"], "CPU");
    }

    /// The exit path (`stop_worker`, main thread via tray Restart/Quit)
    /// must never wait on a busy engine lock either.
    #[test]
    fn stop_worker_shape_never_waits_on_a_busy_engine() {
        // stop_worker needs an AppHandle, so exercise the same primitive it
        // uses: try_lock on a lock held elsewhere must yield WouldBlock
        // immediately rather than queueing. This pins the contract that the
        // exit path is built on.
        let ctx = AppCtx::new();
        let ctx = &ctx;
        std::thread::scope(|s| {
            let (locked_tx, locked_rx) = channel();
            let (done_tx, done_rx) = channel::<()>();
            s.spawn(move || {
                let _engine = lock(&ctx.engine);
                locked_tx.send(()).expect("test channel");
                done_rx.recv().expect("release signal");
            });
            locked_rx.recv().expect("holder thread locked");
            let t0 = Instant::now();
            assert!(
                matches!(ctx.engine.try_lock(), Err(TryLockError::WouldBlock)),
                "expected WouldBlock from a busy engine lock"
            );
            assert!(t0.elapsed() < Duration::from_millis(500));
            done_tx.send(()).expect("test channel");
        });
    }
}
