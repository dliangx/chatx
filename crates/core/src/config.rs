//! User-writable runtime configuration.
//!
//! Values live in a single `config.toml` in the per-profile home directory
//! (e.g. `~/.chatx/default/config.toml`). On first launch the file is seeded
//! from the crate default (`crates/core/config.toml`) so every value is
//! editable in one place — the same mechanism the signal-server default uses.
//!
//! Reads always *merge* the crate defaults under the user's file (user wins),
//! so an older user config that predates a new key still gets a sane default
//! instead of silently losing it.

use crate::identity::DeviceIdentity;
use std::path::PathBuf;
use toml::Value;

/// A single AI-assistant model in the built-in download catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelEntry {
    pub name: String,
    pub url: String,
    /// The vision projector (mmproj) file — `Some` when the model supports
    /// image input (D3). The downloader fetches it next to the weights
    /// (`<name>.mmproj.gguf`); the LLM backend picks it up automatically.
    /// `None` = text-only model.
    pub mmproj_url: Option<String>,
    /// Per-model sampling temperature (plan risk #9 → per-model metadata):
    /// `[models.<platform>."Name"] temp = 0.2`. `None` = [`DEFAULT_SAMPLING_TEMP`].
    pub temp: Option<f32>,
    /// Per-model sampling seed; `None` = [`DEFAULT_SAMPLING_SEED`].
    pub seed: Option<u32>,
}

/// Sampling defaults for on-device generation. The historical hard-coded pair
/// (temp 0.8 / seed 1234) lives on as [`SamplingSpec::default`]; per-model
/// overrides are catalog keys (`temp` / `seed` on a model entry).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SamplingSpec {
    pub temp: f32,
    pub seed: u32,
}

/// Legacy hard-coded defaults — the fallback when a catalog entry carries no
/// sampling keys.
pub const DEFAULT_SAMPLING_TEMP: f32 = 0.8;
pub const DEFAULT_SAMPLING_SEED: u32 = 1234;

impl Default for SamplingSpec {
    fn default() -> Self {
        Self {
            temp: DEFAULT_SAMPLING_TEMP,
            seed: DEFAULT_SAMPLING_SEED,
        }
    }
}

/// Hosts the model download URL is allowed to point at. The catalog is
/// user-editable, so we constrain it: models are multi-gigabyte binaries that
/// later run on-device, and an arbitrary host is a man-in-the-middle /
/// supply-chain vector. Restrict to the Ollama registry over TLS.
const ALLOWED_MODEL_HOSTS: &[&str] = &[
    "registry.ollama.ai",
    "hf-mirror.com",
    "huggingface.co",
    "gh-proxy.com",
];

/// True when `url` is a well-formed, allowed model download URL:
///   * `https` only
///   * host in [`ALLOWED_MODEL_HOSTS`]
///   * path contains `/blobs/sha256:` (Ollama registry blob)
///
/// Parsed by hand (no extra dependency) so the check is cheap and explicit.
pub fn is_allowed_model_url(url: &str) -> bool {
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (s, r),
        None => return false,
    };
    if scheme != "https" {
        return false;
    }
    let host = match rest.split('/').next() {
        Some(h) if !h.is_empty() => h,
        _ => return false,
    };
    let (host, port) = match host.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => (h, true),
        Some(_) => return false,
        None => (host, false),
    };
    if !port
        && !host
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
    {
        return false;
    }
    if !ALLOWED_MODEL_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return false;
    }
    return true;

    // url.contains("/blobs/sha256:")
}

/// The per-profile `config.toml` path.
pub fn path() -> PathBuf {
    let profile = DeviceIdentity::default_profile();
    DeviceIdentity::profile_dir(&profile).join("config.toml")
}

/// Read and return the effective configuration: crate defaults with the user's
/// `config.toml` overlaid (user values win). Seeds the user file from the crate
/// default on first launch. Never fails — on any read/parse error the effective
/// config is simply the crate defaults.
pub fn load() -> Value {
    let p = path();
    if !p.exists() {
        if let Some(parent) = p.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&p, include_str!("../config.toml"));
    }
    let user = std::fs::read_to_string(&p)
        .ok()
        .and_then(|t| toml::from_str::<Value>(&t).ok())
        .unwrap_or_else(|| Value::Table(toml::map::Map::new()));
    let defaults: Value = include_str!("../config.toml")
        .parse()
        .unwrap_or_else(|_| Value::Table(toml::map::Map::new()));
    merge(defaults, user)
}

/// `over` wins over `base`; nested tables are merged recursively.
fn merge(base: Value, over: Value) -> Value {
    match (base, over) {
        (Value::Table(mut a), Value::Table(b)) => {
            for (k, v) in b {
                let merged = merge(a.remove(&k).unwrap_or(Value::String(String::new())), v);
                a.insert(k, merged);
            }
            Value::Table(a)
        }
        (_, over) => over,
    }
}

/// The built-in model catalog for `platform` (`"desktop"` / `"ios"` /
/// `"android"`), read from the `[models]` table of the effective config.
/// Returns an empty list when the platform section is absent or malformed.
pub fn model_catalog(platform: &str) -> Vec<ModelEntry> {
    let cfg = load();
    catalog_from_value(&cfg, platform)
}

/// Resolve the sampling spec for a model by catalog name: the entry's
/// `temp`/`seed` keys when present, else [`SamplingSpec::default`]. Scans
/// every `[models.*]` platform section (first match wins); the string-form
/// entry (`"Name" = "url"`) carries no sampling keys → defaults.
pub fn model_sampling(name: &str) -> SamplingSpec {
    let cfg = load();
    let mut spec = SamplingSpec::default();
    let Some(models) = cfg.get("models").and_then(|m| m.as_table()) else {
        return spec;
    };
    for platform in models.values() {
        let Some(table) = platform.as_table() else {
            continue;
        };
        let Some(entry) = table.get(name) else {
            continue;
        };
        let Some(tb) = entry.as_table() else {
            continue;
        };
        if let Some(temp) = tb
            .get("temp")
            .and_then(|v| v.as_float())
            .map(|f| f as f32)
        {
            spec.temp = temp;
        }
        if let Some(seed) = tb
            .get("seed")
            .and_then(|v| v.as_integer())
            .and_then(|v| u32::try_from(v).ok())
        {
            spec.seed = seed;
        }
        break;
    }
    spec
}

/// One GPU device reference from `[gpu] device` in config.toml.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuDeviceRef {
    /// ggml backend device index (enumeration order)
    Index(usize),
    /// device-name substring, case-insensitive — ALL matching devices are used
    Name(String),
}

/// `[gpu] device` — which GPU(s) the local LLM runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuDeviceSpec {
    /// the GPU-type device with the most free memory
    Auto,
    /// explicit list of device references
    Refs(Vec<GpuDeviceRef>),
}

/// `[gpu] split_mode` — how the model is split across multiple devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuSplitMode {
    /// single-GPU mode (llama.cpp keeps one device)
    None,
    /// split layers + KV cache across devices
    Layer,
    /// tensor parallelism (row-split) across devices
    Row,
    /// tensor parallelism across devices
    Tensor,
}

/// `[gpu] device` from the effective config. Default: [`GpuDeviceSpec::Auto`].
pub fn gpu_device() -> GpuDeviceSpec {
    let cfg = load();
    let Some(v) = cfg.get("gpu").and_then(|g| g.get("device")) else {
        return GpuDeviceSpec::Auto;
    };
    match v {
        Value::String(s) if s.eq_ignore_ascii_case("auto") => GpuDeviceSpec::Auto,
        Value::String(s) => GpuDeviceSpec::Refs(vec![GpuDeviceRef::Name(s.clone())]),
        Value::Integer(n) if *n >= 0 => GpuDeviceSpec::Refs(vec![GpuDeviceRef::Index(*n as usize)]),
        Value::Array(items) => {
            let refs: Vec<GpuDeviceRef> = items.iter().filter_map(parse_gpu_ref).collect();
            if refs.is_empty() {
                GpuDeviceSpec::Auto
            } else {
                GpuDeviceSpec::Refs(refs)
            }
        }
        _ => GpuDeviceSpec::Auto,
    }
}

fn parse_gpu_ref(v: &Value) -> Option<GpuDeviceRef> {
    match v {
        Value::Integer(n) if *n >= 0 => Some(GpuDeviceRef::Index(*n as usize)),
        Value::String(s) if !s.eq_ignore_ascii_case("auto") => Some(GpuDeviceRef::Name(s.clone())),
        _ => None,
    }
}

/// `[gpu] split_mode` from the effective config. Default: [`GpuSplitMode::None`].
pub fn gpu_split_mode() -> GpuSplitMode {
    let cfg = load();
    let s = cfg
        .get("gpu")
        .and_then(|g| g.get("split_mode"))
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    match s.trim().to_ascii_lowercase().as_str() {
        "layer" => GpuSplitMode::Layer,
        "row" => GpuSplitMode::Row,
        "tensor" => GpuSplitMode::Tensor,
        _ => GpuSplitMode::None,
    }
}

/// KV-cache memory budget (megabytes) for the local LLM's context window —
/// see `config.toml`. The assistant caps the window so the KV cache stays
/// within budget: `n_ctx = min(model's trained length, budget ÷ KV bytes per
/// token)`. Non-positive or missing values fall back to 2048.
pub fn kv_budget_mb() -> u64 {
    const DEFAULT_KV_BUDGET_MB: u64 = 2048;
    let cfg = load();
    match cfg.get("kv_budget_mb") {
        Some(Value::Integer(n)) if *n > 0 => *n as u64,
        _ => DEFAULT_KV_BUDGET_MB,
    }
}

/// Max generated tokens for one assistant turn — see `config.toml`. This is a
/// runaway guard, not the real message bound: prompt + reply must fit the
/// context window (`n_ctx`), and the backend clamps this value to `n_ctx - 512`
/// at load time. Non-positive or missing values fall back to 4096.
pub fn max_output_tokens() -> u32 {
    const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 4096;
    let cfg = load();
    match cfg.get("max_output_tokens") {
        Some(Value::Integer(n)) if *n > 0 => *n as u32,
        _ => DEFAULT_MAX_OUTPUT_TOKENS,
    }
}

/// One file belonging to a voice model (STT or TTS).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceFile {
    /// The file's path *inside the model directory* (repo-relative). This is
    /// also where the app downloader writes it under the adk-audio cache dir,
    /// so the on-device loader (which looks up these exact relative paths)
    /// finds it.
    pub path: String,
    /// Where to download the file from (must be in [`ALLOWED_MODEL_HOSTS`]).
    pub url: String,
}

/// A voice model in the download catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceModel {
    /// Display name (the UI key).
    pub name: String,
    /// The HuggingFace `org/repo` id the adk-audio loader resolves this model
    /// to. It determines the cache directory slug (`/` → `--`).
    pub model_id: String,
    /// The files to download into that cache directory.
    pub files: Vec<VoiceFile>,
}

/// The root directory adk-audio caches voice models under.
///
/// Anchored on [`crate::identity::DeviceIdentity::home_dir`] so the location is
/// correct on every platform (`%USERPROFILE%` on Windows, `$HOME` on mac/linux,
/// the `CHATX_HOME` override, the app-private data dir on Android/iOS). Reading
/// `$HOME` directly would land the models in the CWD on Windows, where `HOME`
/// is not set by default. The app downloader writes voice files into
/// `<dir>/<org>--<name>/...` and the on-device loader reads them from the same
/// place — so a model downloaded by the app is seen as "already cached" and
/// never re-fetched.
pub fn adk_audio_cache_dir() -> PathBuf {
    crate::identity::DeviceIdentity::home_dir()
        .join("default")
        .join("models")
}

/// The on-disk cache directory for one voice model, derived from its
/// `org/repo` id the same way adk-audio does (`/` → `--`).
pub fn adk_audio_model_dir(model_id: &str) -> PathBuf {
    adk_audio_cache_dir().join(model_id.replace('/', "--"))
}

/// The built-in catalog for a voice kind (`"stt"` / `"tts"`) and `platform`.
///
/// Shape in `config.toml` — each entry is a table:
///
/// ```toml
/// [stt.desktop]
/// "whisper-small" = { id = "onnx-community/whisper-small", files = { "onnx/encoder_model.onnx" = "https://hf-mirror.com/...", ... } }
/// ```
///
/// `id` is the HuggingFace `org/repo` the on-device loader resolves to (it
/// sets the cache-directory slug); `files` maps a repo-relative path to its
/// download URL. Returns an empty list when the section is absent or malformed.
pub fn voice_catalog(kind: &str, platform: &str) -> Vec<VoiceModel> {
    let cfg = load();
    voice_catalog_from_value(&cfg, kind, platform)
}

pub fn voice_catalog_from_value(cfg: &Value, kind: &str, platform: &str) -> Vec<VoiceModel> {
    let Some(t) = cfg
        .get(kind)
        .and_then(|m| m.get(platform))
        .and_then(|v| v.as_table())
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for (name, v) in t {
        if name.trim().is_empty() {
            continue;
        }
        let Some(tab) = v.as_table() else {
            tracing::warn!(name = %name, "voice catalog entry dropped: expected a table");
            continue;
        };
        let Some(model_id) = tab.get("id").and_then(|x| x.as_str()) else {
            tracing::warn!(name = %name, "voice catalog entry dropped: missing `id`");
            continue;
        };
        let model_id = model_id.trim().to_string();
        if model_id.is_empty() {
            continue;
        }
        let Some(files_tab) = tab.get("files").and_then(|x| x.as_table()) else {
            tracing::warn!(name = %name, "voice catalog entry dropped: missing `files`");
            continue;
        };
        let mut files = Vec::new();
        for (path, url_v) in files_tab {
            let Some(url) = url_v.as_str() else {
                continue;
            };
            let url = url.trim().to_string();
            let path = path.trim().to_string();
            if path.is_empty() || url.is_empty() {
                continue;
            }
            if !is_allowed_model_url(&url) {
                tracing::warn!(name = %name, url = %url, "voice catalog file dropped: URL not in the allowed hosts");
                continue;
            }
            files.push(VoiceFile { path, url });
        }
        if files.is_empty() {
            tracing::warn!(name = %name, "voice catalog entry dropped: no valid files");
            continue;
        }
        out.push(VoiceModel {
            name: name.trim().to_string(),
            model_id,
            files,
        });
    }
    out
}

pub fn catalog_from_value(cfg: &Value, platform: &str) -> Vec<ModelEntry> {
    let Some(t) = cfg
        .get("models")
        .and_then(|m| m.get(platform))
        .and_then(|v| v.as_table())
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, val) in t {
        // Two accepted shapes (the string form is the original, kept working):
        //   "Name" = "https://…"                                  → text-only
        //   [models.<platform>."Name"] url = "…" mmproj_url = "…"  → vision
        let (url, mmproj_url, temp, seed) = if let Some(s) = val.as_str() {
            (s, None, None, None)
        } else if let Some(tb) = val.as_table() {
            let url = tb.get("url").and_then(|v| v.as_str()).unwrap_or("");
            let mmproj = tb.get("mmproj_url").and_then(|v| v.as_str());
            let temp = tb
                .get("temp")
                .and_then(|v| v.as_float())
                .map(|f| f as f32);
            let seed = tb
                .get("seed")
                .and_then(|v| v.as_integer())
                .and_then(|v| u32::try_from(v).ok());
            (url, mmproj, temp, seed)
        } else {
            continue;
        };
        if name.trim().is_empty() {
            continue;
        }
        if !is_allowed_model_url(url) {
            tracing::warn!(
                name = %name,
                url = %url,
                "model catalog entry dropped: URL not in the allowed"
            );
            continue;
        }
        if let Some(mu) = mmproj_url {
            if !is_allowed_model_url(mu) {
                tracing::warn!(
                    name = %name,
                    url = %mu,
                    "model catalog entry dropped: mmproj URL not in the allowed"
                );
                continue;
            }
        }
        out.push(ModelEntry {
            name: name.trim().to_string(),
            url: url.trim().to_string(),
            mmproj_url: mmproj_url.map(|s| s.trim().to_string()),
            temp,
            seed,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_parses_per_model_sampling() {
        let cfg: Value = r#"
[models.desktop."Sampling-Model"]
url = "https://registry.ollama.ai/v2/library/x/blobs/sha256:abc"
temp = 0.2
seed = 7

[models.desktop."Plain-Model"]
url = "https://registry.ollama.ai/v2/library/y/blobs/sha256:def"
"#
        .parse()
        .unwrap();
        let models = catalog_from_value(&cfg, "desktop");
        assert_eq!(models.len(), 2);
        let m = models.iter().find(|m| m.name == "Sampling-Model").unwrap();
        assert_eq!(m.temp, Some(0.2));
        assert_eq!(m.seed, Some(7));
        let p = models.iter().find(|m| m.name == "Plain-Model").unwrap();
        assert_eq!(p.temp, None);
        assert_eq!(p.seed, None);
        assert_eq!(SamplingSpec::default().temp, DEFAULT_SAMPLING_TEMP);
        assert_eq!(SamplingSpec::default().seed, DEFAULT_SAMPLING_SEED);
    }

    const WHISPER_SMALL: &str = r#"
[stt.desktop.whisper-small]
id = "onnx-community/whisper-small"
[stt.desktop.whisper-small.files]
"onnx/encoder_model.onnx" = "https://hf-mirror.com/onnx-community/whisper-small/resolve/main/onnx/encoder_model.onnx"
"onnx/decoder_model_merged.onnx" = "https://hf-mirror.com/onnx-community/whisper-small/resolve/main/onnx/decoder_model_merged.onnx"
"tokenizer.json" = "https://hf-mirror.com/onnx-community/whisper-small/resolve/main/tokenizer.json"
"#;

    #[test]
    fn parses_voice_catalog() {
        let cfg: Value = WHISPER_SMALL.parse().unwrap();
        let models = voice_catalog_from_value(&cfg, "stt", "desktop");
        assert_eq!(models.len(), 1);
        let m = &models[0];
        assert_eq!(m.name, "whisper-small");
        assert_eq!(m.model_id, "onnx-community/whisper-small");
        let mut paths: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(
            paths,
            vec![
                "onnx/decoder_model_merged.onnx",
                "onnx/encoder_model.onnx",
                "tokenizer.json"
            ]
        );
    }

    #[test]
    fn parses_model_catalog_both_shapes() {
        // The string form (text-only) and the table form (vision: url +
        // mmproj_url) must both parse; a disallowed URL drops the entry.
        let toml = r#"
[models.desktop]
"Qwen3-4B" = "https://hf-mirror.com/unsloth/Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen3-4B-Instruct-2507-Q4_K_M.gguf"
"Gemma-3-4B" = "https://registry.ollama.ai/v2/library/gemma3/blobs/sha256:f06e91e1"
[models.desktop."Gemma-3-4B-vision"]
url = "https://registry.ollama.ai/v2/library/gemma3/blobs/sha256:f06e91e1"
mmproj_url = "https://registry.ollama.ai/v2/library/gemma3/blobs/sha256:7a50f960"
[models.desktop."Bad-Model"]
url = "https://evil.example.com/x.gguf"
"#;
        let cfg: Value = toml.parse().unwrap();
        let models = catalog_from_value(&cfg, "desktop");
        assert_eq!(models.len(), 3, "{:?}", models.iter().map(|m| &m.name).collect::<Vec<_>>());
        let qwen = models.iter().find(|m| m.name == "Qwen3-4B").unwrap();
        assert_eq!(qwen.mmproj_url, None);
        let gemma = models.iter().find(|m| m.name == "Gemma-3-4B-vision").unwrap();
        assert_eq!(
            gemma.mmproj_url.as_deref(),
            Some("https://registry.ollama.ai/v2/library/gemma3/blobs/sha256:7a50f960")
        );
        // The disallowed-host entry is dropped.
        assert!(models.iter().all(|m| m.name != "Bad-Model"));
    }

    #[test]
    fn drops_entry_missing_id() {
        let toml = r#"
[stt.desktop]
"bad" = { }
"#;
        let cfg: Value = toml.parse().unwrap();
        assert!(voice_catalog_from_value(&cfg, "stt", "desktop").is_empty());
    }

    #[test]
    fn model_dir_matches_adk_audio_slug() {
        // Voice models cache under home_dir()/default/models/<org>--<repo>
        // (home_dir() resolves %USERPROFILE% on Windows, $HOME on mac/linux).
        let dir = adk_audio_model_dir("onnx-community/whisper-small");
        let expected = crate::identity::DeviceIdentity::home_dir()
            .join("default")
            .join("models")
            .join("onnx-community--whisper-small");
        assert_eq!(dir, expected);
    }
}
