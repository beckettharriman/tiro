//! The `tiro-gpu-worker --gpu-worker` child: GPU Whisper inference in a
//! disposable process, ported from the original's gpu_worker.py. It lives
//! in its own executable (src/bin/tiro-gpu-worker.rs) so that the app
//! binary never links a GPU backend.
//!
//! WHY THIS EXISTS (POWER_AND_DGPU.md, "Fix 2"): the first time a process
//! touches the GPU, the driver creates a per-process context that lives
//! until the PROCESS EXITS — freeing the model frees VRAM but not the
//! context, and while any process holds one the discrete GPU can't reach
//! D3cold (~7 W of pure battery drain, measured). So the main Tiro process
//! must NEVER initialize a GPU context (CUDA then, Vulkan now). Instead it
//! spawns this worker on AC and simply kills it on the AC->battery flip:
//! the context dies with the process and the dGPU powers down within
//! seconds. No app restart, no UI interruption.
//!
//! PROTOCOL (parent <-> worker over stdin/stdout, binary, little-endian):
//!
//!   startup   argv: --gpu-worker --model NAME --models-dir DIR
//!             [--device gpu|cpu] [--compute-type CT] [--gpu-device N]
//!             (--device cpu exists so the protocol can be tested on
//!             battery without waking the dGPU; --gpu-device is the
//!             whisper.cpp GPU/IGPU-counted index on multi-GPU machines,
//!             the same counting `--gpu-enum` reports). The worker loads the
//!             model, warms up on 1 s of silence, then writes exactly ONE
//!             newline-terminated JSON line to stdout:
//!               {"ready": true,  "model": ..., "device": ...}  -> serving
//!               {"ready": false, "error": "..."} (then exit 1) -> failed
//!
//!   request   <u32 header_len> <header JSON, utf-8> <float32 PCM bytes>
//!             header = {"samples": N, "beam": int, "vocab": str|null,
//!             "language": "en", "words": bool}; N little-endian f32
//!             samples @ 16 kHz. "words" (optional, default false) asks
//!             for word timestamps — a take that will be separated into
//!             speakers afterwards.
//!
//!   response  <u32 len> <JSON, utf-8>
//!             {"ok": true, "segments": ["text", ...],
//!              "words": [{"text": "Hi", "t0": 0, "t1": 24}, ...]} or
//!             {"ok": false, "error": "..."}
//!             "words" (centiseconds) is present only when requested.
//!
//!   shutdown  EOF on stdin -> clean exit 0. This is the orphan safety
//!             net: if the parent dies for ANY reason its end of the pipe
//!             closes, the blocking read returns EOF, and we exit — no
//!             orphaned process keeping the GPU awake. One request at a
//!             time; no threads.
//!
//! stdout carries ONLY protocol bytes. Diagnostics go to gpu_worker.log
//! in the working directory.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::transcribe::{self, Transcriber};

const LOG_FILE: &str = "gpu_worker.log";

/// Where gpu_worker.log lives: next to the models folder, i.e. the app
/// directory, whatever the working directory of the process is. The log
/// used to be opened relative to the CWD, so a worker spawned by an app
/// that was launched from a shortcut or the autostart entry wrote its log
/// into System32 (where the write fails silently) and the file next to
/// config.ini stopped moving.
static LOG_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

fn set_log_dir(models_dir: Option<&Path>) {
    let dir = models_dir
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let _ = LOG_PATH.set(dir.join(LOG_FILE));
}

/// Timestamped line to gpu_worker.log; failure-safe (logging must never
/// take the worker down — the parent treats our death as GPU-unavailable).
fn log(msg: &str) {
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let line = format!("{stamp} [pid {}] {msg}\n", std::process::id());
    let path = LOG_PATH
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from(LOG_FILE));
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Read exactly n bytes; None on EOF or a half-frame (parent died
/// mid-write — the only sane response is a clean exit).
fn read_exact(stdin: &mut impl Read, n: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; n];
    match stdin.read_exact(&mut buf) {
        Ok(()) => Some(buf),
        Err(_) => None,
    }
}

/// Length-prefixed JSON response on stdout. An error means the parent is
/// gone — the caller exits, which is exactly right.
fn send(stdout: &mut impl Write, obj: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(obj)?;
    stdout.write_all(&(payload.len() as u32).to_le_bytes())?;
    stdout.write_all(&payload)?;
    stdout.flush()
}

/// One newline-terminated readiness JSON line.
fn send_line(obj: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(format!("{obj}\n").as_bytes());
    let _ = out.flush();
}

struct Opts {
    model: Option<String>,
    models_dir: Option<PathBuf>,
    device: String,
    compute_type: String,
    /// whisper.cpp GPU/IGPU-counted device index (multi-GPU machines);
    /// 0 — the first usable device — when absent or unparseable.
    gpu_device: i32,
    /// The chosen device by name. Wins over `gpu_device` when a device of
    /// that name exists: the order devices are listed in is not stable
    /// between processes (the Vulkan loader on a hybrid laptop sorts them
    /// by the OS's current adapter preference), so an index taken from an
    /// earlier listing can name the other card by the time this process
    /// starts.
    gpu_device_name: Option<String>,
}

/// Tiny manual parse: an arg error must produce a JSON failure line on
/// stdout, never usage text.
fn parse_args(argv: &[String]) -> Opts {
    let mut opts = Opts {
        model: None,
        models_dir: None,
        device: "gpu".into(),
        compute_type: "int8".into(),
        gpu_device: 0,
        gpu_device_name: None,
    };
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--model" if i + 1 < argv.len() => {
                opts.model = Some(argv[i + 1].clone());
                i += 2;
            }
            "--models-dir" if i + 1 < argv.len() => {
                opts.models_dir = Some(PathBuf::from(&argv[i + 1]));
                i += 2;
            }
            "--device" if i + 1 < argv.len() => {
                opts.device = argv[i + 1].to_lowercase();
                i += 2;
            }
            "--compute-type" if i + 1 < argv.len() => {
                opts.compute_type = argv[i + 1].clone();
                i += 2;
            }
            "--gpu-device" if i + 1 < argv.len() => {
                opts.gpu_device = argv[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--gpu-device-name" if i + 1 < argv.len() => {
                opts.gpu_device_name = Some(argv[i + 1].clone());
                i += 2;
            }
            _ => i += 1,
        }
    }
    opts
}

fn load(opts: &Opts) -> Result<Transcriber, String> {
    let name = opts.model.as_deref().ok_or("--model is required")?;
    let models_dir = opts
        .models_dir
        .as_deref()
        .ok_or("--models-dir is required")?;
    let use_gpu = opts.device == "gpu";
    if use_gpu && !cfg!(any(feature = "gpu", feature = "metal")) {
        // Built without a GPU backend: claiming a GPU here would just
        // serve silent CPU inference while the chip says GPU. Fail loudly
        // so the parent latches GPU off and serves on CPU honestly.
        return Err("worker built without GPU support (rebuild it with --features gpu for Vulkan, or --features metal on macOS)".into());
    }
    let model_path = transcribe::ensure_model(models_dir, name, &opts.compute_type)?;
    let vad_path = match transcribe::ensure_vad_model(models_dir) {
        Ok(p) => Some(p),
        Err(e) => {
            log(&format!("VAD model unavailable ({e}); continuing without"));
            None
        }
    };
    let gpu_device = if use_gpu {
        device_index(opts)
    } else {
        opts.gpu_device
    };
    let t = Transcriber::load_on(&model_path, vad_path, use_gpu, gpu_device)?;
    // Warm-up on 1 s of silence: pays kernel/pipeline init NOW instead of
    // on the first real dictation, and proves the device works before we
    // claim readiness.
    t.warm_up()?;
    Ok(t)
}

/// The device index to load on: the named device as THIS process lists
/// it, else the index the parent passed.
fn device_index(opts: &Opts) -> i32 {
    let Some(name) = opts.gpu_device_name.as_deref().filter(|n| !n.is_empty()) else {
        return opts.gpu_device;
    };
    let devices = crate::hw::enum_devices_in_process();
    match pick_device(&devices, name, opts.gpu_device) {
        Some(index) => {
            if index != opts.gpu_device {
                log(&format!(
                    "device {name:?} is index {index} here, not {}; following the name",
                    opts.gpu_device
                ));
            }
            index
        }
        None => {
            log(&format!(
                "device {name:?} not listed; using index {}",
                opts.gpu_device
            ));
            opts.gpu_device
        }
    }
}

/// Index of the device called `name`. Two identical cards share a name:
/// then the passed index decides, when it is one of them.
fn pick_device(devices: &[crate::hw::GpuDevice], name: &str, index: i32) -> Option<i32> {
    let named: Vec<usize> = devices
        .iter()
        .filter(|d| d.name == name)
        .map(|d| d.index)
        .collect();
    let chosen = match usize::try_from(index) {
        Ok(passed) if named.contains(&passed) => passed,
        _ => *named.first()?,
    };
    i32::try_from(chosen).ok()
}

/// Entry point for `tiro-gpu-worker --gpu-worker ...`; returns the process
/// exit code.
pub fn run(argv: &[String]) -> i32 {
    let opts = parse_args(argv);
    set_log_dir(opts.models_dir.as_deref());
    log(&format!(
        "starting: model={:?} device={:?} gpu_device={} models_dir={:?} gpu_built={}",
        opts.model,
        opts.device,
        opts.gpu_device,
        opts.models_dir,
        cfg!(any(feature = "gpu", feature = "metal"))
    ));

    let transcriber = match load(&opts) {
        Ok(t) => t,
        Err(e) => {
            log(&format!("LOAD FAILED: {e}"));
            send_line(&json!({ "ready": false, "error": e }));
            return 1;
        }
    };
    let model_name = opts.model.as_deref().unwrap_or_default();
    send_line(&json!({ "ready": true, "model": model_name, "device": opts.device }));
    log(&format!("ready: {model_name:?} on {}", opts.device));

    // Serve one request at a time until stdin closes (EOF: parent closed
    // the pipe or died — exit cleanly).
    let mut stdin = std::io::stdin().lock();
    while let Some(raw) = read_exact(&mut stdin, 4) {
        let hlen = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
        let Some(hdr) = read_exact(&mut stdin, hlen) else {
            break;
        };
        let Ok(req) = serde_json::from_slice::<Value>(&hdr) else {
            // A malformed frame means the stream is desynced; there is no
            // way to find the next frame boundary, so die and let the
            // parent's CPU fallback take over.
            log("PROTOCOL ERROR: bad header JSON");
            break;
        };
        let samples = req["samples"].as_u64().unwrap_or(0) as usize;
        let Some(pcm) = read_exact(&mut stdin, samples * 4) else {
            break;
        };
        let audio: Vec<f32> = pcm
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| f32::from_le_bytes(*b))
            .collect();
        let beam = req["beam"].as_u64().unwrap_or(5) as usize;
        let vocab = req["vocab"].as_str().filter(|v| !v.is_empty());
        let words = req["words"].as_bool().unwrap_or(false);

        // Report a failure but stay alive — one bad request shouldn't cost
        // the parent a worker respawn.
        let result = if words {
            transcriber.transcribe_words(&audio, beam, vocab)
        } else {
            transcriber
                .transcribe(&audio, beam, vocab)
                .map(transcribe::Transcript::plain)
        };
        let reply = match result {
            Ok(t) if words => json!({ "ok": true, "segments": [t.text], "words": t.words }),
            Ok(t) => json!({ "ok": true, "segments": [t.text] }),
            Err(e) => {
                log(&format!("TRANSCRIBE ERROR: {e}"));
                json!({ "ok": false, "error": e })
            }
        };
        let mut out = std::io::stdout().lock();
        if send(&mut out, &reply).is_err() {
            break; // parent gone mid-reply
        }
    }
    log("exiting (stdin closed)");
    0
}

#[cfg(test)]
mod device_tests {
    use super::pick_device;
    use crate::hw::GpuDevice;

    fn dev(index: usize, name: &str) -> GpuDevice {
        GpuDevice {
            index,
            name: name.into(),
            kind: "discrete".into(),
            vram_bytes: 0,
        }
    }

    /// The listing order flips between processes on hybrid laptops: the
    /// name decides, whatever index the parent remembered.
    #[test]
    fn the_name_wins_over_a_stale_index() {
        let flipped = [dev(0, "AMD Radeon 780M"), dev(1, "NVIDIA RTX 4070")];
        assert_eq!(pick_device(&flipped, "NVIDIA RTX 4070", 0), Some(1));
        assert_eq!(pick_device(&flipped, "NVIDIA RTX 4070", 1), Some(1));
        assert_eq!(pick_device(&flipped, "AMD Radeon 780M", 1), Some(0));
        // unknown name: the caller falls back to the index it was given
        assert_eq!(pick_device(&flipped, "Gone", 1), None);
        assert_eq!(pick_device(&[], "NVIDIA RTX 4070", 0), None);
    }

    /// Two identical cards: the passed index picks between them.
    #[test]
    fn twin_cards_keep_the_passed_index() {
        let twins = [dev(0, "RTX 4090"), dev(1, "RTX 4090")];
        assert_eq!(pick_device(&twins, "RTX 4090", 1), Some(1));
        assert_eq!(pick_device(&twins, "RTX 4090", 0), Some(0));
        assert_eq!(pick_device(&twins, "RTX 4090", 5), Some(0));
    }
}
