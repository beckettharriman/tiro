//! Parent-side client for the `tiro-gpu-worker --gpu-worker` child
//! (PORTING_NOTES §6).
//!
//! The client spawns the sibling `tiro-gpu-worker` executable — the one
//! binary that links a GPU backend, see `worker_command` — and speaks the
//! framed stdin/stdout protocol (see gpu_worker.rs). A
//! dedicated reader thread owns the child's stdout and forwards frames
//! over a channel so every wait can carry a timeout: ready 30 s with a
//! cached model / 120 s when the worker may be downloading it, and per
//! request 2x realtime + 30 s. Stop is stdin-close (EOF -> clean child
//! exit), escalating to kill after 3 s. If this process dies uncleanly,
//! the pipes close on their own and the child's EOF exit is the orphan
//! safety net — no extra machinery needed.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::audio;
use crate::flow::lock;
use crate::transcribe::{Transcript, Word};

/// How long a worker may take to report ready when the model is already on
/// disk. This has to cover a cold Vulkan start: on an NVIDIA laptop whose
/// driver shader cache is cold, bringing large-v3-turbo up took 42 s
/// measured end to end (model upload plus pipeline compilation), and the
/// old 30 s limit killed the worker every time, leaving the app on the CPU
/// model without saying why.
pub const READY_TIMEOUT_CACHED: Duration = Duration::from_secs(120);
/// The same wait when the model may still have to be downloaded first.
pub const READY_TIMEOUT_DOWNLOAD: Duration = Duration::from_secs(300);

/// File name of the worker executable (`.exe` on Windows).
pub const WORKER_EXE: &str = "tiro-gpu-worker";

/// Where the worker lives: next to this executable. That is `/usr/bin`
/// for the deb/rpm, `usr/bin` inside the AppImage mount, the install dir
/// on Windows, `Contents/MacOS` in the app bundle and `target/<profile>`
/// for a cargo build.
pub fn worker_exe() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let dir = exe
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", exe.display()))?;
    Ok(dir.join(format!("{WORKER_EXE}{}", std::env::consts::EXE_SUFFIX)))
}

/// Is the GPU runtime the worker links against present? Only the Vulkan
/// LOADER is probed (`libvulkan.so.1` / `vulkan-1.dll`): loading a shared
/// library is not a GPU context — the loader touches no driver until an
/// instance is created, which only ever happens in the worker (design
/// rule 1). Without the loader the worker cannot even start (on Windows
/// the OS would put up a "vulkan-1.dll was not found" box for it), so the
/// app reports the GPU unavailable up front instead. macOS uses Metal,
/// which is always present.
pub fn gpu_runtime_check() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Ok(())
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let name = c"libvulkan.so.1";
        // SAFETY: a valid NUL-terminated name; the handle is closed again
        // right away and nothing from the library is called.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err("Vulkan runtime (libvulkan.so.1) is not installed".into());
        }
        unsafe { libc::dlclose(handle) };
        Ok(())
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::FreeLibrary;
        use windows_sys::Win32::System::LibraryLoader::{
            LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
        };
        let name: Vec<u16> = "vulkan-1.dll\0".encode_utf16().collect();
        // SAFETY: a valid NUL-terminated wide string; the module is freed
        // again right away and nothing from it is called.
        let handle = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if handle.is_null() {
            return Err("Vulkan runtime (vulkan-1.dll) is not installed".into());
        }
        unsafe { FreeLibrary(handle) };
        Ok(())
    }
}

/// A `Command` for the sibling worker, or why it cannot run: the file is
/// missing (a plain `cargo build`, see Cargo.toml) or the GPU runtime is.
/// Every caller treats the error as "GPU unavailable" and serves on CPU —
/// the worker is optional equipment, never a reason to crash.
pub fn worker_command() -> Result<Command, String> {
    let exe = worker_exe()?;
    if !exe.is_file() {
        return Err(format!(
            "{} is missing (build it with `cargo build --bin {WORKER_EXE} --features gpu`)",
            exe.display()
        ));
    }
    gpu_runtime_check()?;
    #[allow(unused_mut)]
    let mut cmd = Command::new(exe);
    #[cfg(target_os = "windows")]
    {
        // CREATE_NO_WINDOW, like the original's pythonw spawn.
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    Ok(cmd)
}

enum Frame {
    Ready(Value),
    Response(Value),
    /// stdout closed or went undecodable — the worker is done for.
    Dead(String),
}

/// The request pipe state: held for the WHOLE framed request/response, so
/// it lives under its own lock — a transcription-length hold that nothing
/// short-lived (alive checks, exit-path kills) may ever queue behind.
struct WorkerIo {
    stdin: Option<ChildStdin>,
    frames: Receiver<Frame>,
}

pub struct GpuWorker {
    /// Long-held per request (`transcribe`).
    io: Mutex<WorkerIo>,
    /// Always short-held: `try_wait` / `kill`. Kept separate from `io` so
    /// the exit path can kill a worker mid-request without waiting out the
    /// transcription (the tray Restart/Quit handlers run on the main
    /// thread, which must never block on take-length work).
    child: Mutex<Child>,
    /// Set by `stop()` before the pipes die: this worker was stopped ON
    /// PURPOSE (device swap, model change, shutdown). The crash-fallback
    /// reads it to tell a deliberate mid-take kill from a real crash —
    /// only the latter may latch the GPU off.
    stopped: AtomicBool,
    pub model: String,
}

fn read_frame(stdout: &mut impl Read) -> Result<Value, String> {
    let mut len = [0u8; 4];
    stdout
        .read_exact(&mut len)
        .map_err(|e| format!("worker stdout closed: {e}"))?;
    let mut payload = vec![0u8; u32::from_le_bytes(len) as usize];
    stdout
        .read_exact(&mut payload)
        .map_err(|e| format!("worker stdout closed mid-frame: {e}"))?;
    serde_json::from_slice(&payload).map_err(|e| format!("bad worker frame: {e}"))
}

/// `gpu_worker.err` beside the models folder, i.e. in the app directory
/// (the worker's own gpu_worker.log is anchored the same way).
fn worker_stderr_path(models_dir: &Path) -> std::path::PathBuf {
    models_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join("gpu_worker.err")
}

impl GpuWorker {
    /// Spawn the worker and wait for its readiness line. `device` is "gpu"
    /// in production; "cpu" lets the protocol be exercised without waking
    /// the dGPU (the original's `--device cpu` test hook). `gpu_device` is
    /// the chosen Vulkan device on multi-GPU machines (whisper.cpp's
    /// GPU/IGPU-counted index, as reported by `--gpu-enum`).
    pub fn spawn(
        model: &str,
        models_dir: &Path,
        compute_type: &str,
        device: &str,
        gpu_device: usize,
        gpu_name: &str,
        ready_timeout: Duration,
    ) -> Result<Self, String> {
        let mut cmd = worker_command()?;
        cmd.args([
            "--gpu-worker",
            "--model",
            model,
            "--models-dir",
            &models_dir.to_string_lossy(),
            "--compute-type",
            compute_type,
            "--device",
            device,
            "--gpu-device",
            &gpu_device.to_string(),
            // The name travels with the index: the worker lists the
            // devices itself and follows the name (see gpu_worker.rs).
            "--gpu-device-name",
            gpu_name,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
        // whisper.cpp and ggml narrate the load on stderr (device list,
        // backend chosen, each buffer allocated). Keep it in gpu_worker.err
        // next to gpu_worker.log so a worker that never reports ready can
        // be diagnosed from the files alone; a null stderr hid all of it.
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(worker_stderr_path(models_dir))
        {
            Ok(f) => {
                cmd.stderr(f);
            }
            Err(_) => {
                cmd.stderr(Stdio::null());
            }
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("worker spawn failed: {e}"))?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().ok_or("worker stdout missing")?;

        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            // First the newline-terminated readiness line ...
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(n) if n > 0 => match serde_json::from_str::<Value>(line.trim()) {
                    Ok(v) => {
                        let _ = tx.send(Frame::Ready(v));
                    }
                    Err(e) => {
                        let _ = tx.send(Frame::Dead(format!("bad ready line: {e}")));
                        return;
                    }
                },
                _ => {
                    let _ = tx.send(Frame::Dead("worker exited before ready".into()));
                    return;
                }
            }
            // ... then length-prefixed response frames until EOF.
            loop {
                match read_frame(&mut reader) {
                    Ok(v) => {
                        if tx.send(Frame::Response(v)).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Frame::Dead(e));
                        return;
                    }
                }
            }
        });

        let worker = Self {
            io: Mutex::new(WorkerIo { stdin, frames: rx }),
            child: Mutex::new(child),
            stopped: AtomicBool::new(false),
            model: model.to_string(),
        };
        // The io guard is a temporary: it drops at the end of this statement,
        // so the failure arms below can run `stop()`'s graceful path.
        let ready = lock(&worker.io).frames.recv_timeout(ready_timeout);
        match ready {
            Ok(Frame::Ready(v)) if v["ready"].as_bool() == Some(true) => Ok(worker),
            Ok(Frame::Ready(v)) => {
                let err = v["error"].as_str().unwrap_or("unknown load failure").into();
                worker.stop();
                Err(err)
            }
            Ok(Frame::Dead(e)) => {
                worker.stop();
                Err(e)
            }
            Ok(Frame::Response(_)) => {
                worker.stop();
                Err("worker sent a frame before ready".into())
            }
            Err(RecvTimeoutError::Timeout) => {
                worker.stop();
                Err(format!(
                    "worker not ready within {}s",
                    ready_timeout.as_secs()
                ))
            }
            Err(RecvTimeoutError::Disconnected) => {
                worker.stop();
                Err("worker reader died".into())
            }
        }
    }

    /// Still running? (A dead child must never show a green GPU chip.)
    /// Short-held `child` lock only — safe from any thread at any time,
    /// including while a request holds `io`.
    pub fn alive(&self) -> bool {
        matches!(lock(&self.child).try_wait(), Ok(None))
    }

    /// One framed request/response. On error or timeout the caller must
    /// treat this worker as lost (kill it and retry the SAME audio on CPU
    /// — a take can never be lost to the GPU path). Holds `io` for the
    /// whole request; concurrent callers serialize here.
    pub fn transcribe(
        &self,
        audio16: &[f32],
        beam: usize,
        vocab: Option<&str>,
    ) -> Result<String, String> {
        self.request(audio16, beam, vocab, false).map(|t| t.text)
    }

    /// `transcribe` with word timestamps in the reply (the worker's
    /// `words` request flag), for a take that gets its speakers separated.
    pub fn transcribe_words(
        &self,
        audio16: &[f32],
        beam: usize,
        vocab: Option<&str>,
    ) -> Result<Transcript, String> {
        self.request(audio16, beam, vocab, true)
    }

    fn request(
        &self,
        audio16: &[f32],
        beam: usize,
        vocab: Option<&str>,
        words: bool,
    ) -> Result<Transcript, String> {
        let header = serde_json::to_vec(&json!({
            "samples": audio16.len(),
            "beam": beam,
            "vocab": vocab,
            "language": "en",
            "words": words,
        }))
        .map_err(|e| e.to_string())?;
        let mut io = lock(&self.io);
        let stdin = io.stdin.as_mut().ok_or("worker stdin already closed")?;
        stdin
            .write_all(&(header.len() as u32).to_le_bytes())
            .and_then(|()| stdin.write_all(&header))
            .and_then(|()| {
                let mut pcm = Vec::with_capacity(audio16.len() * 4);
                for s in audio16 {
                    pcm.extend_from_slice(&s.to_le_bytes());
                }
                stdin.write_all(&pcm)
            })
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("worker write failed: {e}"))?;

        // 2x realtime + 30 s, like the original's per-request timeout.
        let secs = audio16.len() as f64 / audio::SAMPLE_RATE as f64;
        let timeout = Duration::from_secs_f64(secs * 2.0 + 30.0);
        match io.frames.recv_timeout(timeout) {
            Ok(Frame::Response(v)) => {
                if v["ok"].as_bool() == Some(true) {
                    let joined = v["segments"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .unwrap_or_default();
                    // A worker from before the `words` flag answers without
                    // the array: no timing, and the take stays unseparated
                    // rather than failing.
                    let words = if words && !v["words"].is_null() {
                        serde_json::from_value::<Vec<Word>>(v["words"].clone())
                            .map_err(|e| format!("bad words in worker reply: {e}"))?
                    } else {
                        Vec::new()
                    };
                    Ok(Transcript {
                        text: joined.trim().to_string(),
                        words,
                    })
                } else {
                    Err(v["error"].as_str().unwrap_or("worker error").to_string())
                }
            }
            Ok(Frame::Dead(e)) => Err(e),
            Ok(Frame::Ready(_)) => Err("unexpected ready frame".into()),
            Err(RecvTimeoutError::Timeout) => Err(format!(
                "worker timed out after {:.0}s",
                timeout.as_secs_f64()
            )),
            Err(RecvTimeoutError::Disconnected) => Err("worker reader died".into()),
        }
    }

    /// Stop the worker. Idle: close stdin (EOF -> clean child exit), then
    /// escalate to kill after 3 s. With a request in flight (`io` busy) the
    /// graceful path would mean waiting out a transcription — and the exit
    /// path runs on the main thread — so kill immediately instead: the
    /// dying pipes surface as an io error to the in-flight `transcribe`,
    /// whose caller retries the take on CPU (never-lose-a-take).
    /// Whether `stop()` ran (or started) on this worker — i.e. its death
    /// was deliberate, not a crash. Set BEFORE the pipes die, so by the
    /// time an in-flight request surfaces the resulting error this flag is
    /// already visible.
    pub fn was_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        let graceful = match self.io.try_lock() {
            Ok(mut io) => {
                drop(io.stdin.take());
                true
            }
            Err(TryLockError::Poisoned(p)) => {
                drop(p.into_inner().stdin.take());
                true
            }
            Err(TryLockError::WouldBlock) => false,
        };
        let mut child = lock(&self.child);
        if graceful {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                    Err(_) => break,
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for GpuWorker {
    fn drop(&mut self) {
        // Belt over the EOF suspenders: never leave a live child behind a
        // dropped handle (an orphaned worker keeps the dGPU awake).
        self.stop();
    }
}

/// `tiro --gpu-test <wav> [gpu|cpu]`: spawn the worker, transcribe the wav
/// through the framed protocol, stop the worker, and report — the client
/// counterpart of the worker's `--device cpu` test hook.
pub fn gpu_test(wav: &str, device: &str) {
    let (samples, rate) = match crate::transcribe::read_wav_mono(wav) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("wav read failed: {e}");
            return;
        }
    };
    let audio16 = audio::resample_to_16k(&samples, rate);
    // The app's silence gate (flow::transcribe_worker); TIRO_TEST_NO_GATE=1
    // skips it so a clip can be compared with and without.
    let audio16 = if std::env::var_os("TIRO_TEST_NO_GATE").is_some() {
        audio16
    } else {
        let (start, end) = audio::silence_bounds(&audio16);
        eprintln!(
            "silence gate: kept {:.2}s of {:.2}s",
            (end - start) as f64 / f64::from(audio::SAMPLE_RATE),
            audio16.len() as f64 / f64::from(audio::SAMPLE_RATE)
        );
        audio16[start..end].to_vec()
    };
    // Same default the app uses (prefer discrete, then VRAM) — on a
    // two-device machine (iGPU + dGPU) testing device 0 would silently
    // exercise the wrong card.
    let gpu_device = if device == "gpu" {
        crate::hw::default_gpu_index(&crate::hw::snapshot().gpus)
    } else {
        0
    };
    let gpu_name = crate::hw::gpu_name(gpu_device);
    eprintln!(
        "{} samples @16k, spawning worker on {device} (device index {gpu_device}) ...",
        audio16.len()
    );
    let t0 = Instant::now();
    // TIRO_TEST_MODEL / TIRO_TEST_MODELS_DIR pick the model and folder so
    // the test can exercise the exact model a user runs.
    let model = std::env::var("TIRO_TEST_MODEL").unwrap_or_else(|_| "base.en".to_string());
    let models_dir = std::env::var("TIRO_TEST_MODELS_DIR").unwrap_or_else(|_| "models".to_string());
    let worker = match GpuWorker::spawn(
        &model,
        Path::new(&models_dir),
        "int8",
        device,
        gpu_device,
        &gpu_name,
        READY_TIMEOUT_DOWNLOAD,
    ) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("spawn failed: {e}");
            return;
        }
    };
    eprintln!(
        "ready in {:.1}s; alive={}",
        t0.elapsed().as_secs_f64(),
        worker.alive()
    );
    let t1 = Instant::now();
    match worker.transcribe(&audio16, 5, None) {
        Ok(text) => eprintln!("[{:.1}s] text: {text}", t1.elapsed().as_secs_f64()),
        Err(e) => eprintln!("transcribe failed: {e}"),
    }
    worker.stop();
    eprintln!("stopped; alive={}", worker.alive());
}
