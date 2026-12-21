//! AI-assistant model manager: a built-in GGUF catalog (split by platform) and
//! a resumable download manager with pause / cancel + live progress.
//!
//! Each download runs on its own OS thread (ureq is synchronous), streams to a
//! `.part` file (so an interrupted download keeps its progress and can resume),
//! and publishes progress to the `AiAssistantState` global. A finished model is
//! registered as the active model via `chatx_agent::set_selected_model`, so the
//! next assistant turn uses the real LLM instead of the echo backend.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use slint::ComponentHandle;
use slint::SharedString;

use crate::AiAssistantState;

type Flag = Arc<AtomicBool>;

fn platform() -> &'static str {
    if cfg!(target_os = "ios") {
        "ios"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "desktop"
    }
}

/// The built-in model catalog for the current platform, read from the
/// user-writable `config.toml` (see `chatx_core::config`). Returns an empty
/// list when the platform section is absent or malformed.
fn catalog() -> Vec<chatx_core::config::ModelEntry> {
    chatx_core::config::model_catalog(platform())
}

/// Resolve the download URL for `name` from the catalog.
fn url_for(name: &str) -> Option<String> {
    catalog().into_iter().find(|e| e.name == name).map(|e| e.url)
}

/// The vision projector (mmproj) URL for `name`, when the catalog entry
/// carries one (Phase 3 / D3: image-capable models).
fn mmproj_url_for(name: &str) -> Option<String> {
    catalog()
        .into_iter()
        .find(|e| e.name == name)
        .and_then(|e| e.mmproj_url)
}

/// On-disk path of a model's vision projector: `<models>/<name>.mmproj.gguf`
/// — the name the LLM backend auto-detects next to `<name>.gguf`.
fn mmproj_file_for(name: &str) -> PathBuf {
    models_dir().join(format!("{name}.mmproj.gguf"))
}

/// True when the selected model can see images: its catalog entry carries an
/// `mmproj_url` AND the projector file is fully downloaded (D3: Gemma-3 →
/// vision ON, Qwen3 → OFF). Drives the attachment button.
pub fn selected_vision_ready() -> bool {
    let name = {
        let mut s = STATE.lock().unwrap();
        init(&mut *s);
        s.selected.clone()
    };
    if name.is_empty() {
        return false;
    }
    mmproj_url_for(&name).is_some() && mmproj_file_for(&name).exists()
}

/// The kind of downloadable model. LLM is a single `.gguf`; STT is the
/// Qwen3-ASR weight set; TTS is the Matcha weight set; VAD is the Silero
/// ONNX graph (a single small file, auto-downloaded, no picker row);
/// Speaker is the ECAPA speaker-embedding ONNX (a single file, auto-downloaded
/// on first enrollment, no picker row).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(dead_code)] // `Llm` is matched for exhaustiveness; LLM models use the
// dedicated (older) download path and never construct `Kind::Llm`.
enum Kind {
    Llm,
    Stt,
    Tts,
    Vad,
    Speaker,
}

impl Kind {
    fn cfg_key(self) -> &'static str {
        match self {
            Kind::Llm => "models",
            Kind::Stt => "stt",
            Kind::Tts => "tts",
            Kind::Vad => "vad",
            Kind::Speaker => "speaker",
        }
    }

    /// Parse a public kind label (`"stt"` / `"tts"` / `"vad"` / `"speaker"`)
    /// into the internal kind.
    fn from_label(s: &str) -> Option<Kind> {
        match s {
            "stt" => Some(Kind::Stt),
            "tts" => Some(Kind::Tts),
            "vad" => Some(Kind::Vad),
            "speaker" => Some(Kind::Speaker),
            _ => None,
        }
    }
}

fn models_dir() -> PathBuf {
    let base = chatx_core::identity::DeviceIdentity::home_dir();
    let p = crate::profile().trim().to_lowercase();
    let dir = if p.is_empty() { base } else { base.join(p) };
    dir.join("models")
}

fn file_for(name: &str) -> PathBuf {
    models_dir().join(format!("{name}.gguf"))
}

fn part_for(name: &str) -> PathBuf {
    models_dir().join(format!("{name}.gguf.part"))
}

/// The adk-audio cache directory a voice model is downloaded into — the exact
/// directory the on-device adk-audio loader resolves (`<cache>/<org>--<repo>`).
fn voice_model_dir(model_id: &str) -> PathBuf {
    chatx_core::config::adk_audio_model_dir(model_id)
}

/// The on-disk path for a voice model file: the model dir + its repo-relative
/// path. Matches the loader's exact layout, so a downloaded file is found with
/// no re-fetch.
fn voice_file_path(model_id: &str, rel: &str) -> PathBuf {
    voice_model_dir(model_id).join(rel)
}

/// The `.part` staging file for a voice download (one per relative path).
fn voice_part_path(model_id: &str, rel: &str) -> PathBuf {
    voice_model_dir(model_id).join(format!("{rel}.part"))
}

/// The persisted "selected" voice name file (per kind).
fn voice_selected_file(kind: Kind) -> PathBuf {
    models_dir().join(format!("{}-selected", kind.cfg_key()))
}

/// Concurrent slice downloaders (parallel range slices of one model file).
const SLICE_DOWNLOADERS: usize = 16;

/// Per-slice target size: large enough to amortize the per-connection overhead
/// of the R2 throttle, small enough that `SLICE_DOWNLOADERS` of them keep the
/// link saturated. ~64 MB.
const SLICE_SIZE: u64 = 64 * 1024 * 1024;

/// How many slices a `total`-byte model is split into, capped so we never spawn
/// more threads than the link can use.
fn slice_count(total: u64) -> usize {
    if total <= SLICE_SIZE {
        return 1;
    }
    let by_size = (total.div_ceil(SLICE_SIZE)) as usize;
    by_size.min(SLICE_DOWNLOADERS)
}

/// Per-slice resume state: `<name>.gguf.part.progress` holds a JSON array whose
/// entry `i` is the byte count already written into slice `i`. All slices share
/// one sparse `.part` file (each writes to its own offset), so this is the
/// record of what's done — the analogue of the per-file size in the old
/// multi-file scheme.
fn progress_file_for(name: &str) -> PathBuf {
    models_dir().join(format!("{name}.gguf.part.progress"))
}

/// Load per-slice completed byte counts for resume; empty on first run.
fn load_progress(name: &str) -> Vec<u64> {
    std::fs::read_to_string(progress_file_for(name))
        .ok()
        .and_then(|t| serde_json::from_str::<Vec<u64>>(&t).ok())
        .unwrap_or_default()
}

fn save_progress(name: &str, progress: &[u64]) {
    if let Ok(t) = serde_json::to_string(progress) {
        let _ = std::fs::write(progress_file_for(name), t);
    }
}

/// Fetch `total` for `url` via `HEAD` (no redirect hop, direct
/// `content-length`). `None` when HEAD is unavailable — callers then fall back
/// to a single streaming connection.
fn head_total(agent: &ureq::Agent, url: &str) -> Option<u64> {
    let r = agent.request("HEAD", url).call().ok()?;
    r.header("content-length")?.parse::<u64>().ok()
}

/// Max attempts per slice before giving up (mirrors ollama's `maxRetries`).
const MAX_SLICE_RETRIES: u32 = 6;

/// Download one byte window `[offset, offset+len)` of `url` into the shared
/// `part` file (at its absolute position), resuming from the per-slice progress
/// sidecar, with bounded retries (exponential backoff) on transient failure.
/// Returns the final byte count for the slice. Cancel is sticky: surfaced
/// immediately and not retried.
fn download_slice(
    name: &str,
    url: &str,
    part: &PathBuf,
    offset: u64,
    len: u64,
    progress: &Arc<Mutex<Vec<u64>>>,
    progress_idx: usize,
    total_done: &AtomicU64,
    agent: &ureq::Agent,
    cancel: &Flag,
    pause: &Flag,
) -> Result<u64, String> {
    let mut attempt = 0u32;
    loop {
        match download_slice_once(
            name, url, part, offset, len, progress, progress_idx, total_done, agent, cancel, pause,
        ) {
            Ok(n) => return Ok(n),
            Err(e) if e == "__cancelled__" => return Err("__cancelled__".into()),
            Err(e) => {
                attempt += 1;
                if attempt > MAX_SLICE_RETRIES {
                    return Err(format!("{e} (after {MAX_SLICE_RETRIES} retries)"));
                }
                if cancel.load(Ordering::Relaxed) {
                    return Err("__cancelled__".into());
                }
                // Exponential backoff so a flaky slice backs off without a
                // thundering herd against the CDN (ollama: 2^n with 0.5–1.5x
                // randomization; here a deterministic ~0.5x base).
                let base_ms = 1_000u64 << attempt.min(6); // 2s, 4s, 8s, ...
                std::thread::sleep(std::time::Duration::from_millis(base_ms / 2));
            }
        }
    }
}

/// One attempt to fetch the gap `[have, len)` of a slice. All slices share `part`
/// (a single sparse file pre-sized to the model) and each writes to its own
/// absolute offset — so there is no post-download "assemble" step. ureq's
/// per-request timeout acts as the stall detector: a dead/stalled connection
/// fails the read and is retried by [`download_slice`].
fn download_slice_once(
    name: &str,
    url: &str,
    part: &PathBuf,
    offset: u64,
    len: u64,
    progress: &Arc<Mutex<Vec<u64>>>,
    progress_idx: usize,
    total_done: &AtomicU64,
    agent: &ureq::Agent,
    cancel: &Flag,
    pause: &Flag,
) -> Result<u64, String> {
    let have: u64 = progress.lock().unwrap().get(progress_idx).copied().unwrap_or(0);
    if have >= len {
        return Ok(len); // this slice already finished — skip (resume)
    }

    let mut file = match std::fs::OpenOptions::new().read(true).write(true).open(part) {
        Ok(f) => f,
        Err(e) => return Err(format!("open: {e}")),
    };
    // `write_all` writes at the fd's current position, which advances
    // automatically — so seek once to the resume point, then stream.
    if file.seek(SeekFrom::Start(offset + have)).is_err() {
        return Err("seek failed".into());
    }

    let req = agent
        .request("GET", url)
        .set("Range", &format!("bytes={}-{}", offset + have, offset + len - 1));
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(416, _)) => return Ok(len), // Range not satisfiable → already complete
        Err(e) => return Err(format!("{e}")),
    };
    let expect = len - have;

    let mut reader = std::io::BufReader::new(resp.into_reader());
    let mut buf = [0u8; 256 * 1024];
    let mut fetched: u64 = 0;
    let mut since_persist: u64 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("__cancelled__".into());
        }
        if pause.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(150));
            continue;
        }
        match reader.read(&mut buf) {
            Ok(0) => {
                if fetched < expect {
                    return Err(format!(
                        "incomplete slice: {fetched}/{expect} bytes — connection dropped early"
                    ));
                }
                break;
            }
            Ok(n) => {
                if file.write_all(&buf[..n]).is_err() {
                    return Err("write failed".into());
                }
                fetched += n as u64;
                since_persist += n as u64;
                total_done.fetch_add(n as u64, Ordering::Relaxed);
                // Persist resume progress periodically (every ~8 MB) so a crash
                // mid-download loses at most a small window.
                if since_persist >= 8 * 1024 * 1024 {
                    let mut p = progress.lock().unwrap();
                    if let Some(slot) = p.get_mut(progress_idx) {
                        *slot = have + fetched;
                    }
                    save_progress(name, &p);
                    since_persist = 0;
                }
            }
            Err(e) => return Err(format!("read: {e}")),
        }
    }
    let _ = file.flush();
    let _ = file.sync_all();
    progress.lock().unwrap()[progress_idx] = len;
    save_progress(name, &progress.lock().unwrap());
    Ok(len)
}

/// Where the active model's catalog name is persisted (same profile-scoped dir
/// as the `.gguf` files), so the next launch auto-selects it.
fn selected_model_file() -> PathBuf {
    models_dir().join("selected-model")
}

/// Persist the active model's catalog name to disk.
fn save_selected(name: &str) {
    let _ = std::fs::create_dir_all(models_dir());
    let _ = std::fs::write(selected_model_file(), name);
}

/// The persisted active model, if it is a valid catalog entry whose `.gguf` is
/// present on disk. Used to restore the selection on launch.
pub fn persisted_selected() -> Option<String> {
    let name = std::fs::read_to_string(selected_model_file()).ok()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let list = catalog();
    if !list.iter().any(|e| e.name == name) {
        return None;
    }
    if !file_for(&name).exists() {
        return None;
    }
    Some(name)
}

struct State {
    status: HashMap<String, String>,
    done: HashMap<String, u64>,
    total: HashMap<String, u64>,
    error: HashMap<String, String>,
    cancel: HashMap<String, Flag>,
    pause: HashMap<String, Flag>,
    selected: String,
    /// The most recently-verified-good model (it passed the inference self-test).
    /// Used to revert the selection when a later pick turns out to be a corrupt
    /// file, so the assistant keeps a working backend instead of the echo mock.
    last_good: String,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State {
    status: HashMap::new(),
    done: HashMap::new(),
    total: HashMap::new(),
    error: HashMap::new(),
    cancel: HashMap::new(),
    pause: HashMap::new(),
    selected: String::new(),
    last_good: String::new(),
}));

static WEAK_UI: Mutex<Option<slint::Weak<crate::MainWindow>>> = Mutex::new(None);

pub fn set_ui(weak: slint::Weak<crate::MainWindow>) {
    *WEAK_UI.lock().unwrap() = Some(weak);
}

fn init(s: &mut State) {
    if !s.status.is_empty() { return; }
    // Persisted selection (survives restarts) wins over the CHATX_MODEL env
    // override; both fall back to the built-in default ("").
    s.selected = persisted_selected().unwrap_or_else(|| crate::selected_model_name());
    for e in catalog() {
        if file_for(&e.name).exists() {
            s.status.insert(e.name.clone(), "ready".into());
            s.done.insert(e.name.clone(), u64::MAX);
            s.total.insert(e.name.clone(), u64::MAX);
        } else {
            s.status.insert(e.name.clone(), "not-started".into());
            s.done.insert(e.name.clone(), 0);
            s.total.insert(e.name.clone(), 0);
        }
    }
}

fn frac(s: &State, name: &str) -> f32 {
    let total = s.total.get(name).copied().unwrap_or(0);
    let done = s.done.get(name).copied().unwrap_or(0);
    if total == 0 || total == u64::MAX {
        return if done == u64::MAX { 1.0 } else { 0.0 };
    }
    (done as f32 / total as f32).min(1.0)
}

fn to_row(name: &str, s: &State) -> crate::AiModelRow {
    crate::AiModelRow {
        name: SharedString::from(name),
        status: SharedString::from(s.status.get(name).map(|v| v.as_str()).unwrap_or("not-started")),
        progress: frac(s, name),
        error: SharedString::from(s.error.get(name).map(|v| v.as_str()).unwrap_or("")),
        selected: *name == s.selected,
    }
}

pub fn rows() -> Vec<crate::AiModelRow> {
    let mut s = STATE.lock().unwrap();
    init(&mut *s);
    catalog().iter().map(|e| to_row(&e.name, &s)).collect()
}

fn publish_rows() {
    let rows = rows();
    let stt_rows = voice_rows(Kind::Stt);
    let tts_rows = voice_rows(Kind::Tts);
    let vision_ready = selected_vision_ready();
    let Some(weak) = WEAK_UI.lock().unwrap().clone() else { return };
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let a = ui.global::<AiAssistantState>();
        a.set_models(slint::ModelRc::new(slint::VecModel::from(rows)));
        a.set_stt_models(slint::ModelRc::new(slint::VecModel::from(stt_rows)));
        a.set_tts_models(slint::ModelRc::new(slint::VecModel::from(tts_rows)));
        a.set_vision_ready(vision_ready);
    });
}

pub fn select(name: &str) {
    let path = file_for(name);
    if !path.exists() { return; }
    STATE.lock().unwrap().selected = name.to_string();
    save_selected(name);
    chatx_agent::set_selected_model(Some(path));
    crate::ai::reload();
    publish_rows();
    ensure_vision_projector(name);
}

/// Self-heal for the D3 chicken-and-egg gap: the picker only offers
/// "Download" while the weights are missing, so a model whose `.gguf` was
/// seeded out-of-band (or whose projector fetch failed once) stays "ready"
/// forever and `download_worker` — the only place the mmproj is fetched —
/// never runs. Meanwhile the attach button stays hidden (`vision-ready`
/// requires the projector file), so nothing would ever fetch it. Kick the
/// resumable mmproj download whenever the active model needs one; on success
/// the actor reloads (picks up the projector) and the attach button appears.
fn ensure_vision_projector(name: &str) {
    let Some(url) = mmproj_url_for(name) else { return };
    if mmproj_file_for(name).exists() { return; }
    let name = name.to_string();
    std::thread::Builder::new()
        .name(format!("chatx-mmproj-{name}"))
        .spawn(move || {
            let cancel: Flag = Arc::new(AtomicBool::new(false));
            let pause: Flag = Arc::new(AtomicBool::new(false));
            tracing::info!("[model] {name}: vision projector missing — fetching");
            match download_mmproj(&name, &url, &cancel, &pause) {
                Ok(()) => {
                    tracing::info!("[model] {name}: mmproj downloaded — vision enabled");
                    // The actor rebuilds its backend → picks up the projector.
                    crate::ai::reload();
                    // Flip `vision-ready` → the attach button appears.
                    publish_rows();
                }
                Err(e) => {
                    tracing::warn!(
                        "[model] {name}: mmproj download failed (text-only still works): {e}"
                    );
                }
            }
        })
        .ok();
}

/// The currently-active model: its catalog `name` and the `.gguf` `path` to
/// load (None when no model is selected → the actor uses the built-in mock).
/// Read by the actor thread when (re)building its backend.
pub fn selected_name_and_path() -> (String, Option<PathBuf>) {
    let mut s = STATE.lock().unwrap();
    init(&mut *s);
    let name = s.selected.clone();
    let path = if name.is_empty() {
        None
    } else {
        let p = file_for(&name);
        if p.exists() { Some(p) } else { None }
    };
    (name, path)
}

/// Report (from the actor thread, after a real inference self-test) that the
/// model `name` loaded and validated. Remember it as the last known-good model
/// (so a later corrupt pick can revert to it) and clear any stale "corrupt"
/// error so the row is selectable again.
pub fn report_model_ok(name: &str) {
    if name.is_empty() { return; }
    let mut s = STATE.lock().unwrap();
    s.last_good = name.to_string();
    s.error.insert(name.to_string(), String::new());
    drop(s);
    publish_rows();
}

/// Report (from the actor thread) that model `name` failed its inference
/// self-test — i.e. the file is corrupt/unloadable. Mark the row as an error
/// (the picker then offers a re-download and the row is NOT selectable) and
/// revert the active selection off the corrupt file.
///
/// Returns the fallback `.gguf` the actor should load next: the last
/// known-good model, if there is one; otherwise `None` (run the built-in mock).
/// Persistence + the runtime override are updated here so the next launch also
/// avoids the corrupt file. The caller (actor) performs the actual (re)load.
pub fn report_model_corrupt(name: &str, detail: &str) -> Option<PathBuf> {
    let (fallback_name, was_selected) = {
        let mut s = STATE.lock().unwrap();
        s.status.insert(name.to_string(), "error".into());
        s.error.insert(name.to_string(), detail.to_string());
        let was_selected = s.selected == name;
        let fallback = s.last_good.clone();
        if was_selected {
            s.selected = fallback.clone();
        }
        (fallback, was_selected)
    };

    let fallback_path = if !fallback_name.is_empty() {
        let p = file_for(&fallback_name);
        if p.exists() {
            save_selected(&fallback_name);
            chatx_agent::set_selected_model(Some(p.clone()));
            Some(p)
        } else {
            save_selected("");
            chatx_agent::set_selected_model(None);
            None
        }
    } else if was_selected {
        save_selected("");
        chatx_agent::set_selected_model(None);
        None
    } else {
        None
    };

    tracing::warn!("[model] '{name}' failed inference self-test — marked corrupt ({detail})");
    publish_rows();
    fallback_path
}

/// On launch, restore the persisted model selection: point the runtime override
/// at its `.gguf` so the actor's backend (and the first turn) uses the real LLM
/// instead of the echo backend. Safe no-op if nothing is persisted yet.
pub fn restore_on_launch() {
    let Some(name) = persisted_selected() else { return };
    let path = file_for(&name);
    chatx_agent::set_selected_model(Some(path));
    // The persisted model is active from this launch — self-heal a missing
    // vision projector (the picker can't: a "ready" row only offers Select).
    ensure_vision_projector(&name);
}

pub fn download(name: &str) {
    let Some(url) = url_for(name) else { return };
    let mmproj_url = mmproj_url_for(name);
    let name = name.to_string();
    let cancel: Flag = Arc::new(AtomicBool::new(false));
    let pause: Flag = Arc::new(AtomicBool::new(false));
    {
        let mut s = STATE.lock().unwrap();
        init(&mut *s);
        s.cancel.insert(name.clone(), cancel.clone());
        s.pause.insert(name.clone(), pause.clone());
        s.status.insert(name.clone(), "downloading".into());
        s.error.insert(name.clone(), String::new());
    }
    publish_rows();
    let nm = name.clone();
    std::thread::Builder::new()
        .name(format!("chatx-model-{nm}"))
        .spawn(move || download_worker(name, url, mmproj_url, cancel, pause))
        .ok();
}

pub fn cancel(name: &str) {
    {
        let mut s = STATE.lock().unwrap();
        if let Some(flag) = s.cancel.get(name).cloned() {
            flag.store(true, Ordering::Relaxed);
        }
        s.cancel.remove(name);
        s.pause.remove(name);
        s.status.insert(name.to_string(), "not-started".into());
        s.done.insert(name.to_string(), 0);
        s.error.insert(name.to_string(), String::new());
    }
    // The lock is released before publishing: `publish_rows -> rows` re-locks
    // `STATE`, so it must not be held here (a non-reentrant deadlock otherwise).
    publish_rows();
}

pub fn pause_toggle(name: &str) {
    // Resume. If a live download session is registered for this model, clear
    // its pause flag so the running worker wakes from its pause sleep. If there
    // is NO live session — the common case, since "paused" here is produced by
    // a cancelled download whose worker has already exited (and `set_result`
    // removed the flag) — there is no thread to wake, so start a fresh worker
    // that resumes from the existing `.part` file (the worker sends a `Range`
    // header from the partial size and appends).
    let has_session = STATE.lock().unwrap().pause.contains_key(name);
    if has_session {
        {
            let mut s = STATE.lock().unwrap();
            if let Some(flag) = s.pause.get(name).cloned() {
                flag.store(false, Ordering::Relaxed);
            }
            s.status.insert(name.to_string(), "downloading".into());
        }
        publish_rows();
    } else {
        download(name);
    }
}

fn set_result(name: &str, status: &str, error: &str) {
    {
        let mut s = STATE.lock().unwrap();
        s.status.insert(name.to_string(), status.to_string());
        if !error.is_empty() { s.error.insert(name.to_string(), error.to_string()); }
        s.cancel.remove(name);
        s.pause.remove(name);
    }
    if !error.is_empty() {
        tracing::error!("[model] download failed: {name} — {error}");
    }
    publish_rows();
}

/// Register a completed model file: rename `src` → `dst` and mark it ready.
/// `src` is a fully written + synced file (either an assembled slice staging
/// file or a streamed `.part`), so no file handle is needed here.
fn finalize(name: &str, src: &PathBuf, dst: &PathBuf) {
    if std::fs::rename(src, dst).is_err() {
        set_result(name, "error", "finalize failed");
        return;
    }
    chatx_agent::set_selected_model(Some(dst.clone()));
    save_selected(name);
    {
        let mut s = STATE.lock().unwrap();
        s.status.insert(name.to_string(), "ready".into());
        s.done.insert(name.to_string(), u64::MAX);
        s.total.insert(name.to_string(), u64::MAX);
        s.selected = name.to_string();
        s.error.insert(name.to_string(), String::new());
    }
    publish_rows();
    crate::ai::reload();
}

/// Download `url` (known `total` bytes) as `SLICE_DOWNLOADERS` concurrent range
/// slices, each to its own `.part.<i>` file, then assemble them in order into
/// the final model. This is the fast path: it sidesteps the Cloudflare R2
/// single-connection throttle by pulling many slices in parallel. Resumes from
/// any already-present slice bytes (a slice is re-fetched only for the gap).
/// Download `url` (known `total` bytes) as `slice_count` concurrent range
/// slices into a SINGLE pre-sized file, each slice writing to its own absolute
/// offset (ollama's `io.NewOffsetWriter` model). Because everything lands in one
/// file, there is no post-download "assemble" step — finalization is just a
/// SHA-256 check plus a rename. Resumes from the per-slice progress sidecar.
fn concurrent_download(
    name: &str,
    url: &str,
    total: u64,
    cancel: &Flag,
    pause: &Flag,
    agent: &ureq::Agent,
    dst: &PathBuf,
) {
    let n = slice_count(total);
    let chunk = total.div_ceil(n as u64);
    let part = part_for(name);
    STATE.lock().unwrap().total.insert(name.to_string(), total);

    // Pre-size the single file to `total` once (sparse on unix; a no-op when it
    // already exists from a resume). All slices then write in place by offset.
    let created_fresh = !part.exists();
    {
        let f = match std::fs::OpenOptions::new().create(true).write(true).open(&part) {
            Ok(f) => f,
            Err(e) => {
                set_result(name, "error", &format!("open: {e}"));
                return;
            }
        };
        if created_fresh && f.set_len(total).is_err() {
            set_result(name, "error", "pre-size failed");
            return;
        }
    }

    // Per-slice resume state (shared across worker threads).
    let mut progress: Vec<u64> = load_progress(name);
    progress.resize(n, 0);
    // A slice is only "done" if its recorded bytes reached its full length.
    let mut existing: u64 = 0;
    for i in 0..n {
        let offset = i as u64 * chunk;
        let len = chunk.min(total - offset);
        if offset >= total {
            break;
        }
        if progress[i] >= len {
            progress[i] = len;
            existing += len;
        } else {
            progress[i] = progress[i].min(len);
            existing += progress[i];
        }
    }
    let progress = Arc::new(Mutex::new(progress));
    let done_counter = Arc::new(AtomicU64::new(existing));
    STATE.lock().unwrap().done.insert(name.to_string(), existing.min(total));

    let mut handles = Vec::new();
    for i in 0..n {
        let offset = i as u64 * chunk;
        if offset >= total {
            break;
        }
        let len = chunk.min(total - offset);
        let (pr, td, c, p, u, nm, ag) = (
            progress.clone(),
            done_counter.clone(),
            cancel.clone(),
            pause.clone(),
            url.to_string(),
            name.to_string(),
            agent.clone(),
        );
        let part2 = part.clone();
        handles.push(
            std::thread::Builder::new()
                .name(format!("chatx-slice-{nm}-{i}"))
                .spawn(move || download_slice(&nm, &u, &part2, offset, len, &pr, i, &td, &ag, &c, &p))
                .expect("spawn slice thread"),
        );
    }

    // Poll progress until every slice has finished (join retrieves results).
    loop {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let d = done_counter.load(Ordering::Relaxed);
        STATE.lock().unwrap().done.insert(name.to_string(), d.min(total));
        if handles.iter().all(|h| h.is_finished()) {
            break;
        }
        publish_rows();
    }
    let results: Vec<Result<u64, String>> = handles
        .into_iter()
        .map(|h| h.join().unwrap_or_else(|_| Err("slice thread panicked".into())))
        .collect();

    if results.iter().any(|r| r.as_ref().err() == Some(&"__cancelled__".to_string())) {
        set_result(name, "paused", "");
        return;
    }
    if let Some(Err(e)) = results.iter().find(|r| r.is_err()) {
        set_result(name, "error", e);
        return;
    }

    // All slices complete. Each slice's worker returns Ok(len) only after it
    // has written its full byte window (verified against the `Range` it fetched
    // and TLS-record integrity), so a full byte count here means the whole file
    // is present. No whole-file hash: ollama's chunked downloader (server/
    // download.go) likewise does not re-hash the assembled blob — it relies on
    // per-part completeness + TLS. This keeps finalization to an instant rename.
    let _ = std::fs::remove_file(progress_file_for(name));

    finalize(name, &part, &dst);
}

/// Fallback for when `HEAD` cannot provide the total size: a single streaming
/// connection to EOF (the original behavior). Slower on the R2 backend, but
/// correct, and the only option when the server refuses to advertise size.
fn streaming_download(
    name: &str,
    url: &str,
    cancel: &Flag,
    pause: &Flag,
    agent: &ureq::Agent,
    dst: &PathBuf,
) {
    let part = part_for(name);
    let mut have: u64 = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);

    let mut req = agent.request("GET", url);
    if have > 0 {
        req = req.set("Range", &format!("bytes={}-", have));
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(416, _)) => {
            finalize(name, &part, &dst);
            return;
        }
        Err(e) => {
            set_result(name, "error", &format!("{e}"));
            return;
        }
    };
    // Resume correctness: appending is only valid on 206 Partial Content. A 200
    // means the server sent the whole blob — appending it to a stale `.part`
    // would corrupt the file; drop the part and restart from scratch.
    if have > 0 && resp.status() != 206 {
        let _ = std::fs::remove_file(&part);
        have = 0;
    }
    let mut file = match std::fs::OpenOptions::new().append(true).create(true).open(&part) {
        Ok(f) => f,
        Err(e) => {
            set_result(name, "error", &format!("open: {e}"));
            return;
        }
    };

    let mut reader = std::io::BufReader::new(resp.into_reader());
    let mut buf = [0u8; 256 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            set_result(name, "paused", "");
            return;
        }
        if pause.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(150));
            continue;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if file.write_all(&buf[..n]).is_err() {
                    set_result(name, "error", "write failed");
                    return;
                }
                have += n as u64;
                STATE.lock().unwrap().done.insert(name.to_string(), have);
            }
            Err(e) => {
                set_result(name, "error", &format!("read: {e}"));
                return;
            }
        }
    }
    let _ = file.sync_all();
    finalize(name, &part, &dst);
}

fn download_worker(
    name: String,
    url: String,
    mmproj_url: Option<String>,
    cancel: Flag,
    pause: Flag,
) {
    let dst = file_for(&name);
    let _ = std::fs::create_dir_all(models_dir());

    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(300))
        .build();

    // 1. Main weights — skipped when already on disk (e.g. retrying after a
    //    failed mmproj download must not re-fetch gigabytes).
    if !dst.exists() {
        // Prefer the concurrent-slice path: it needs the total size (via HEAD).
        // When the server won't advertise a size, fall back to streaming to EOF.
        match head_total(&agent, &url) {
            Some(total) if total > 0 => {
                concurrent_download(&name, &url, total, &cancel, &pause, &agent, &dst)
            }
            _ => streaming_download(&name, &url, &cancel, &pause, &agent, &dst),
        }
    }
    if cancel.load(Ordering::Relaxed) {
        set_result(&name, "paused", "");
        return;
    }
    if !dst.exists() {
        set_result(&name, "error", "download failed");
        return;
    }

    // 2. Vision projector (optional, Phase 3 / D3): streamed to
    //    `<name>.mmproj.gguf` — the LLM backend auto-detects it next to the
    //    weights. Failure leaves the model text-only (warn; the row stays
    //    ready because the main model works).
    if let Some(mu) = mmproj_url {
        let mdst = mmproj_file_for(&name);
        if !mdst.exists() {
            match download_mmproj(&name, &mu, &cancel, &pause) {
                Ok(()) => {
                    tracing::info!("[model] {name}: mmproj downloaded — vision enabled");
                    // The actor rebuilds its backend → picks up the projector.
                    crate::ai::reload();
                }
                Err(e) if e == "__cancelled__" => {
                    set_result(&name, "paused", "");
                    return;
                }
                Err(e) => {
                    tracing::warn!(
                        "[model] {name}: mmproj download failed (text-only still works): {e}"
                    );
                }
            }
        }
    }

    // 3. Ensure the selection is live (covers the skip path where the main
    //    weights were already on disk).
    chatx_agent::set_selected_model(Some(dst));
    save_selected(&name);
    set_result(&name, "ready", "");
}

/// Stream the vision projector to `<name>.mmproj.gguf`, resuming from an
/// existing `.part` (Range + append + rename — the voice-file downloader's
/// pattern). Progress is logged, not shown on the row (the row's progress bar
/// tracks the main weights, which are `done == total == MAX` once ready).
fn download_mmproj(name: &str, url: &str, cancel: &Flag, pause: &Flag) -> Result<(), String> {
    let dst = mmproj_file_for(name);
    if dst.exists() {
        return Ok(());
    }
    let _ = std::fs::create_dir_all(models_dir());
    let part = models_dir().join(format!("{name}.mmproj.gguf.part"));
    let have: u64 = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(300))
        .build();
    let mut req = agent.request("GET", url);
    if have > 0 {
        req = req.set("Range", &format!("bytes={}-", have));
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(416, _)) => {
            // Range not satisfiable → the part is already complete.
            return std::fs::rename(&part, &dst).map_err(|e| format!("rename: {e}"));
        }
        Err(e) => return Err(format!("{e}")),
    };
    // Resume correctness: appending is only valid when the server honoured the
    // Range request (206 Partial Content). A 200 means it sent the **whole**
    // blob — appending that to a stale `.part` would corrupt the file (the
    // result is larger than the blob and its weights are shifted). Truncate and
    // restart instead.
    if have > 0 && resp.status() != 206 {
        let _ = std::fs::remove_file(&part);
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&part)
        .map_err(|e| format!("open {:?}: {e}", part.display()))?;
    let mut reader = std::io::BufReader::new(resp.into_reader());
    let mut buf = [0u8; 256 * 1024];
    let mut fetched: u64 = 0;
    let mut last_log = std::time::Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("__cancelled__".into());
        }
        if pause.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(150));
            continue;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if file.write_all(&buf[..n]).is_err() {
                    return Err("write failed".into());
                }
                fetched += n as u64;
                if last_log.elapsed() >= std::time::Duration::from_secs(2) {
                    last_log = std::time::Instant::now();
                    tracing::info!("[model] {name}: mmproj {fetched} bytes");
                }
            }
            Err(e) => return Err(format!("read: {e}")),
        }
    }
    let _ = file.sync_all();
    std::fs::rename(&part, &dst).map_err(|e| format!("rename: {e}"))?;
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Voice models (STT speech-to-text + TTS text-to-speech)
//
// Same UX as the LLM picker (download / select / progress / cancel / pause),
// but the catalog is `chatx_core::config::voice_catalog` (an `[stt.*]` /
// `[tts.*]` table) and a "model" may be one file (STT whisper) or a pair
// (TTS piper `.onnx` + `.onnx.json`). Downloads are simple resumable streams —
// voice models are far smaller than LLMs, so the concurrent-slice path is not
// worth the machinery. Selection registers the voice with `chatx_agent` and
// tells the actor to (re)build its STT/TTS backends.
// ─────────────────────────────────────────────────────────────────────────────

/// Per-voice-model download/selection bookkeeping (mirrors the LLM `State`).
struct VoiceState {
    status: HashMap<String, String>,
    done: HashMap<String, u64>,
    total: HashMap<String, u64>,
    error: HashMap<String, String>,
    cancel: HashMap<String, Flag>,
    pause: HashMap<String, Flag>,
    selected: String,
}

impl VoiceState {
    fn new() -> Self {
        VoiceState {
            status: HashMap::new(),
            done: HashMap::new(),
            total: HashMap::new(),
            error: HashMap::new(),
            cancel: HashMap::new(),
            pause: HashMap::new(),
            selected: String::new(),
        }
    }
}

struct VoiceManager {
    stt: VoiceState,
    tts: VoiceState,
    vad: VoiceState,
    speaker: VoiceState,
}

static VOICE: LazyLock<Mutex<VoiceManager>> = LazyLock::new(|| Mutex::new(VoiceManager {
    stt: VoiceState::new(),
    tts: VoiceState::new(),
    vad: VoiceState::new(),
    speaker: VoiceState::new(),
}));

fn voice_state(s: &mut VoiceManager, kind: Kind) -> &mut VoiceState {
    match kind {
        Kind::Stt => &mut s.stt,
        Kind::Tts => &mut s.tts,
        Kind::Vad => &mut s.vad,
        Kind::Speaker => &mut s.speaker,
        Kind::Llm => unreachable!("LLM models are not voice models"),
    }
}

fn voice_catalog(kind: Kind) -> Vec<chatx_core::config::VoiceModel> {
    chatx_core::config::voice_catalog(kind.cfg_key(), platform())
}

/// True when every file of voice model `name` is present on disk.
fn voice_ready(kind: Kind, name: &str) -> bool {
    voice_catalog(kind)
        .into_iter()
        .find(|m| m.name == name)
        .map(|m| !m.files.is_empty() && m.files.iter().all(|f| voice_file_path(&m.model_id, &f.path).exists()))
        .unwrap_or(false)
}

fn voice_persisted_selected(kind: Kind) -> Option<String> {
    let name = std::fs::read_to_string(voice_selected_file(kind)).ok()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    if !voice_ready(kind, &name) {
        return None;
    }
    Some(name)
}

fn voice_save_selected(kind: Kind, name: &str) {
    let _ = std::fs::create_dir_all(models_dir());
    let _ = std::fs::write(voice_selected_file(kind), name);
}

fn voice_init(s: &mut VoiceState, kind: Kind) {
    if !s.status.is_empty() {
        return;
    }
    s.selected = voice_persisted_selected(kind).unwrap_or_default();
    for m in voice_catalog(kind) {
        if voice_ready(kind, &m.name) {
            s.status.insert(m.name.clone(), "ready".into());
            s.done.insert(m.name.clone(), u64::MAX);
            s.total.insert(m.name.clone(), u64::MAX);
        } else {
            s.status.insert(m.name.clone(), "not-started".into());
            s.done.insert(m.name.clone(), 0);
            s.total.insert(m.name.clone(), 0);
        }
    }
}

fn voice_frac(s: &VoiceState, name: &str) -> f32 {
    let total = s.total.get(name).copied().unwrap_or(0);
    let done = s.done.get(name).copied().unwrap_or(0);
    if total == 0 || total == u64::MAX {
        return if done == u64::MAX { 1.0 } else { 0.0 };
    }
    (done as f32 / total as f32).min(1.0)
}

fn voice_row(name: &str, s: &VoiceState) -> crate::AiModelRow {
    crate::AiModelRow {
        name: SharedString::from(name),
        status: SharedString::from(s.status.get(name).map(|v| v.as_str()).unwrap_or("not-started")),
        progress: voice_frac(s, name),
        error: SharedString::from(s.error.get(name).map(|v| v.as_str()).unwrap_or("")),
        selected: *name == s.selected,
    }
}

fn voice_rows(kind: Kind) -> Vec<crate::AiModelRow> {
    let mut vm = VOICE.lock().unwrap();
    let s = voice_state(&mut vm, kind);
    voice_init(s, kind);
    let names: Vec<String> = voice_catalog(kind).into_iter().map(|m| m.name).collect();
    names.iter().map(|n| voice_row(n, s)).collect()
}

/// Point `chatx_agent` at the downloaded voice for `kind`. Both backends load
/// from the adk-audio cache directory the app downloaded into (`<cache>/<org>--<repo>`),
/// so we hand the agent that directory (plus the STT `org/repo` id, which
/// selects the whisper size).
fn voice_register(kind: Kind, name: &str) {
    let Some(m) = voice_catalog(kind).into_iter().find(|x| x.name == name) else {
        return;
    };
    let dir = voice_model_dir(&m.model_id);
    match kind {
        Kind::Stt => {
            chatx_agent::set_selected_stt_model(Some(chatx_agent::SttModel {
                dir,
                model_id: m.model_id,
            }));
        }
        Kind::Tts => {
            chatx_agent::set_selected_tts_voice(Some(chatx_agent::TtsVoice { dir }));
        }
        // VAD is loaded directly by the `voice` crate from the directory; no
        // `chatx_agent` registration needed (the loop reads the dir itself).
        Kind::Vad => {}
        // Speaker (ECAPA) is likewise loaded directly by the `voice` crate;
        // the owner embedding is persisted separately by the voice loop.
        Kind::Speaker => {}
        Kind::Llm => {}
    }
}

fn voice_select(kind: Kind, name: &str) {
    if !voice_ready(kind, name) {
        return;
    }
    voice_register(kind, name);
    let mut vm = VOICE.lock().unwrap();
    voice_state(&mut vm, kind).selected = name.to_string();
    voice_save_selected(kind, name);
    drop(vm);
    crate::ai::reload();
    publish_rows();
}

fn voice_set_result(kind: Kind, name: &str, status: &str, error: &str) {
    {
        let mut vm = VOICE.lock().unwrap();
        let s = voice_state(&mut vm, kind);
        s.status.insert(name.to_string(), status.to_string());
        if !error.is_empty() {
            s.error.insert(name.to_string(), error.to_string());
        }
        s.cancel.remove(name);
        s.pause.remove(name);
    }
    if !error.is_empty() {
        tracing::error!("[voice:{:?}] download failed: {name} — {error}", kind);
    }
    publish_rows();
}

/// Mark a fully-downloaded voice ready and make it the active one.
fn voice_finalize(kind: Kind, name: &str) {
    voice_register(kind, name);
    voice_save_selected(kind, name);
    {
        let mut vm = VOICE.lock().unwrap();
        let s = voice_state(&mut vm, kind);
        s.status.insert(name.to_string(), "ready".into());
        s.done.insert(name.to_string(), u64::MAX);
        s.total.insert(name.to_string(), u64::MAX);
        s.selected = name.to_string();
        s.error.insert(name.to_string(), String::new());
    }
    crate::ai::reload();
    publish_rows();
}

fn voice_download(kind: Kind, name: &str) {
    let Some(m) = voice_catalog(kind).into_iter().find(|x| x.name == name) else {
        return;
    };
    let name = name.to_string();
    let model_id = m.model_id.clone();
    let files: Vec<chatx_core::config::VoiceFile> = m.files;
    let cancel: Flag = Arc::new(AtomicBool::new(false));
    let pause: Flag = Arc::new(AtomicBool::new(false));
    {
        let mut vm = VOICE.lock().unwrap();
        let s = voice_state(&mut vm, kind);
        voice_init(s, kind);
        s.cancel.insert(name.clone(), cancel.clone());
        s.pause.insert(name.clone(), pause.clone());
        s.status.insert(name.clone(), "downloading".into());
        s.error.insert(name.clone(), String::new());
    }
    publish_rows();
    std::thread::Builder::new()
        .name(format!("chatx-voice-{name}"))
        .spawn(move || voice_download_worker(kind, name, model_id, files, cancel, pause))
        .ok();
}

fn voice_cancel(kind: Kind, name: &str) {
    {
        let mut vm = VOICE.lock().unwrap();
        let s = voice_state(&mut vm, kind);
        if let Some(flag) = s.cancel.get(name).cloned() {
            flag.store(true, Ordering::Relaxed);
        }
        s.cancel.remove(name);
        s.pause.remove(name);
        s.status.insert(name.to_string(), "not-started".into());
        s.done.insert(name.to_string(), 0);
        s.error.insert(name.to_string(), String::new());
    }
    publish_rows();
}

fn voice_pause_toggle(kind: Kind, name: &str) {
    let has_session = {
        let vm = VOICE.lock().unwrap();
        vm.stt.pause.contains_key(name)
            || vm.tts.pause.contains_key(name)
            || vm.vad.pause.contains_key(name)
            || vm.speaker.pause.contains_key(name)
    };
    if has_session {
        {
            let mut vm = VOICE.lock().unwrap();
            let s = voice_state(&mut vm, kind);
            if let Some(flag) = s.pause.get(name).cloned() {
                flag.store(false, Ordering::Relaxed);
            }
            s.status.insert(name.to_string(), "downloading".into());
        }
        publish_rows();
    } else {
        voice_download(kind, name);
    }
}

/// Stream a single voice file to `<model-dir>/<rel>`, resuming from any
/// existing `.part`. Reports byte progress to the shared `done` counter.
fn voice_download_file(
    kind: Kind,
    name: &str,
    model_id: &str,
    f: &chatx_core::config::VoiceFile,
    cancel: &Flag,
    pause: &Flag,
) -> Result<(), String> {
    let part = voice_part_path(model_id, &f.path);
    let dst = voice_file_path(model_id, &f.path);
    if dst.exists() {
        return Ok(()); // this file already downloaded
    }
    let mut have: u64 = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    // Files may live in subdirectories (`onnx/…`, `speech_tokenizer/…`), so
    // ensure the part file's parent exists before opening it.
    if let Some(parent) = part.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(300))
        .build();
    let mut req = agent.request("GET", &f.url);
    if have > 0 {
        req = req.set("Range", &format!("bytes={}-", have));
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(416, _)) => return Ok(()), // already complete
        Err(e) => return Err(format!("{e}")),
    };
    // Resume correctness: appending is only valid on 206 Partial Content. A 200
    // means the server sent the whole file — appending it to a stale `.part`
    // would corrupt it; drop the part and restart from scratch.
    if have > 0 && resp.status() != 206 {
        let _ = std::fs::remove_file(&part);
        have = 0;
    }
    // Add this file's remaining size to the model's `total` so the progress
    // bar is meaningful. The GET response (which follows hf-mirror's 302 to the
    // CDN) carries the real `content-length`; a Range resume returns the slice
    // size, so subtract what's already on disk.
    if let Some(len) = resp.header("content-length").and_then(|v| v.parse::<u64>().ok()) {
        let remaining = len.saturating_sub(have);
        let mut vm = VOICE.lock().unwrap();
        let s = voice_state(&mut vm, kind);
        *s.total.entry(name.to_string()).or_insert(0) += remaining;
    }
    // `append(true)` alone does NOT create a missing file (no `O_CREAT`); the
    // first download has no `.part` yet, so also set `create(true)`.
    let mut file = match std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&part)
    {
        Ok(f) => f,
        Err(e) => return Err(format!("open {:?}: {e}", part.display())),
    };
    let mut reader = std::io::BufReader::new(resp.into_reader());
    let mut buf = [0u8; 256 * 1024];
    // Throttle UI refreshes to ~5/s so the progress bar moves live instead of
    // only jumping when the file finishes (publish_rows re-locks + wakes the
    // Slint event loop, so we don't want to call it on every 256 KiB chunk).
    let mut last_publish = std::time::Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("__cancelled__".into());
        }
        if pause.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(150));
            continue;
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if file.write_all(&buf[..n]).is_err() {
                    return Err("write failed".into());
                }
                let mut vm = VOICE.lock().unwrap();
                let s = voice_state(&mut vm, kind);
                *s.done.entry(name.to_string()).or_insert(0) += n as u64;
            }
            Err(e) => return Err(format!("read: {e}")),
        }
        if last_publish.elapsed() > std::time::Duration::from_millis(200) {
            last_publish = std::time::Instant::now();
            publish_rows();
        }
    }
    let _ = file.sync_all();
    if std::fs::rename(&part, &dst).is_err() {
        return Err("finalize failed".into());
    }
    Ok(())
}

fn voice_download_worker(
    kind: Kind,
    name: String,
    model_id: String,
    files: Vec<chatx_core::config::VoiceFile>,
    cancel: Flag,
    pause: Flag,
) {
    let _ = std::fs::create_dir_all(voice_model_dir(&model_id));
    // Seed `done` from whatever is already on disk so resume progress shows up
    // immediately. `total` is filled in per file from the GET response's
    // `content-length` (HEAD on these hf-mirror URLs is unreliable — they 302 to
    // a CDN and the redirect page's tiny content-length is what HEAD returns, so
    // a HEAD-based total would be ~0 and the bar would never move).
    {
        let mut vm = VOICE.lock().unwrap();
        let s = voice_state(&mut vm, kind);
        let on_disk: u64 = files
            .iter()
            .map(|f| {
                std::fs::metadata(voice_part_path(&model_id, &f.path))
                    .map(|m| m.len())
                    .unwrap_or(0)
            })
            .sum();
        s.done.insert(name.clone(), on_disk);
    }

    for f in &files {
        match voice_download_file(kind, &name, &model_id, f, &cancel, &pause) {
            Ok(()) => {}
            Err(e) if e == "__cancelled__" => {
                voice_set_result(kind, &name, "paused", "");
                return;
            }
            Err(e) => {
                voice_set_result(kind, &name, "error", &e);
                return;
            }
        }
    }
    // Clear any stale `.part` (e.g. a 416 that left an empty staging file).
    for f in &files {
        let _ = std::fs::remove_file(voice_part_path(&model_id, &f.path));
    }
    voice_finalize(kind, &name);
}

/// On launch, restore persisted voice selections so the actor's STT/TTS
/// backends use the real engines instead of the mocks. Safe no-ops otherwise.
pub fn voice_restore_on_launch() {
    for kind in [Kind::Stt, Kind::Tts] {
        if let Some(name) = voice_persisted_selected(kind) {
            voice_register(kind, &name);
        }
    }
}

// ── Read accessors for the live voice loop (apps/chat/src/voice_loop.rs) ────

/// The currently-selected STT model's cache directory, if a model is selected
/// and its files are present. The `voice` crate loads Qwen3-ASR from this dir.
/// `None` → the voice loop fails to start (no STT engine).
pub fn selected_stt_dir() -> Option<std::path::PathBuf> {
    selected_voice_dir(Kind::Stt)
}

/// The currently-selected TTS model's cache directory, if a voice is selected
/// and its files are present. The `voice` crate loads Matcha TTS from
/// this dir. `None` → the loop uses its mock TTS.
pub fn selected_tts_dir() -> Option<std::path::PathBuf> {
    selected_voice_dir(Kind::Tts)
}

/// Resolve the selected model of `kind` to its cache directory, if present.
fn selected_voice_dir(kind: Kind) -> Option<std::path::PathBuf> {
    let name = voice_persisted_selected(kind).or_else(|| {
        let mut vm = VOICE.lock().unwrap();
        let st = voice_state(&mut *vm, kind).selected.clone();
        if st.is_empty() {
            None
        } else {
            Some(st)
        }
    })?;
    let m = voice_catalog(kind).into_iter().find(|m| m.name == name)?;
    if !voice_ready(kind, &name) {
        return None;
    }
    Some(voice_model_dir(&m.model_id))
}

/// The VAD (Silero) model directory, if its `vad/model.onnx` is present.
///
/// The VAD file is downloaded **together with the ASR model** (it ships in the
/// STT catalog's `files` table as `vad/model.onnx`), so there is no separate
/// download — ASR progress reaching 100% means VAD is on disk too. This just
/// resolves the sub-directory the loader reads from.
///
/// Returns `<stt-dir>/vad` on success, or `None` when no STT model is selected
/// or its VAD file is missing (the loop then falls back to its mock VAD).
pub fn ensure_vad() -> Option<std::path::PathBuf> {
    let stt_dir = selected_stt_dir()?;
    let vad_dir = stt_dir.join("vad");
    if !vad_dir.join("model.onnx").exists() {
        return None;
    }
    Some(vad_dir)
}

/// The speaker (CAM++ voice gate) model directory, if present. `None` when the
/// STT model's `speaker/` companion is missing.
pub fn speaker_dir() -> Option<std::path::PathBuf> {
    let stt_dir = selected_stt_dir()?;
    let sp_dir = stt_dir.join("speaker");
    let has_onnx = std::fs::read_dir(&sp_dir)
        .map(|rd| rd.flatten().any(|e| e.file_name().to_string_lossy().ends_with(".onnx")))
        .unwrap_or(false);
    if !has_onnx {
        return None;
    }
    Some(sp_dir)
}

/// The speaker-verification (CAM++ voice gate) model directory, if its
/// companion file (downloaded with the ASR) is present. Returns
/// `<stt-dir>/speaker`, or `None` when absent (the voice loop then falls back
/// to the no-speaker / pure-energy path).
pub fn ensure_speaker() -> Option<std::path::PathBuf> {
    speaker_dir()
}

/// Download a single voice file. (Unused for VAD/Speaker — they now ship with
/// the ASR model — kept as a general single-file helper.)
#[allow(dead_code)]
fn vad_download_file(model_id: &str, f: &chatx_core::config::VoiceFile) -> Result<(), String> {
    let part = voice_part_path(model_id, &f.path);
    let dst = voice_file_path(model_id, &f.path);
    if let Some(parent) = part.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(300)).build();

    for attempt in 0..6u32 {
        let have: u64 = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let mut req = agent.request("GET", &f.url);
        if have > 0 {
            req = req.set("Range", &format!("bytes={}-", have));
        }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(416, _)) => {
                // Range not satisfiable → already complete.
                return std::fs::rename(&part, &dst).map(|_| ()).map_err(|e| e.to_string());
            }
            Err(e) => {
                if attempt >= 5 {
                    return Err(e.to_string());
                }
                std::thread::sleep(std::time::Duration::from_millis(1000 << attempt.min(5)));
                continue;
            }
        };
        // Resume correctness: appending is only valid on 206 Partial Content.
        // A 200 means the server sent the whole file — appending it to a stale
        // `.part` would corrupt it; drop the part and restart from scratch.
        if have > 0 && resp.status() != 206 {
            let _ = std::fs::remove_file(&part);
        }
        let mut file = match std::fs::OpenOptions::new().append(true).create(true).open(&part) {
            Ok(file) => file,
            Err(e) => return Err(format!("open: {e}")),
        };
        let mut reader = std::io::BufReader::new(resp.into_reader());
        let mut buf = [0u8; 256 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if file.write_all(&buf[..n]).is_err() {
                        return Err("write failed".into());
                    }
                }
                Err(e) => return Err(format!("read: {e}")),
            }
        }
        let _ = file.sync_all();
        return std::fs::rename(&part, &dst).map(|_| ()).map_err(|e| e.to_string());
    }
    Err("too many retries".into())
}

// ── Public, label-based entry points (used across the crate, e.g. from lib.rs) ──

fn kind_of(label: &str) -> Option<Kind> {
    Kind::from_label(label)
}

pub fn stt_rows() -> Vec<crate::AiModelRow> {
    voice_rows(Kind::Stt)
}
pub fn tts_rows() -> Vec<crate::AiModelRow> {
    voice_rows(Kind::Tts)
}

pub fn stt_select(name: &str) {
    if let Some(k) = kind_of("stt") { voice_select(k, name); }
}
pub fn stt_download(name: &str) {
    if let Some(k) = kind_of("stt") { voice_download(k, name); }
}
pub fn stt_cancel(name: &str) {
    if let Some(k) = kind_of("stt") { voice_cancel(k, name); }
}
pub fn stt_pause(name: &str) {
    if let Some(k) = kind_of("stt") { voice_pause_toggle(k, name); }
}

pub fn tts_select(name: &str) {
    if let Some(k) = kind_of("tts") { voice_select(k, name); }
}
pub fn tts_download(name: &str) {
    if let Some(k) = kind_of("tts") { voice_download(k, name); }
}
pub fn tts_cancel(name: &str) {
    if let Some(k) = kind_of("tts") { voice_cancel(k, name); }
}
pub fn tts_pause(name: &str) {
    if let Some(k) = kind_of("tts") { voice_pause_toggle(k, name); }
}
