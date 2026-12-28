//! Local GGUF backend via [`llama-cpp-2`](https://crates.io/crates/llama-cpp-2).
//!
//! Enabled with the `llama` feature. Runs the model fully on-device — no
//! network — which is what keeps chatx's "conversations never leave the
//! machine" property honest.
//!
//! This backend is **thread-confined**: it owns a `LlamaBackend` /
//! `LlamaModel` / context and must be used from one thread at a time. That
//! matches the [`crate::Llm`] contract (`generate` takes `&mut self`), and
//! the REPL in `apps/bot` runs it on a single dedicated thread.
//!
//! `generate` streams: every decoded text piece is delivered to the
//! `on_token` callback the moment it is produced (no buffering until the
//! turn ends), and the full reply text is returned at the end. This keeps
//! the non-`Send` model internals confined to the backend thread.
//!
//! The conversation is converted to a prompt with the **model's own chat
//! template** (`llama_model_chat_template` + `llama_chat_apply_template`), so
//! the role framing (`<system>/<user>/<assistant>`) is whatever the GGUF was
//! trained with — not a hand-rolled `<<user>>` tag the model may not know.

use std::num::NonZeroU32;
use std::path::Path;

use chatx_core::config::{
    gpu_device, gpu_split_mode, kv_budget_mb, max_output_tokens, model_sampling, GpuDeviceRef,
    GpuDeviceSpec, GpuSplitMode, SamplingSpec,
};
use crate::conversation::{Conversation, ImageRef};
use crate::{Error, Llm, Result};
use llama_cpp_2::context::params::{KvCacheType, LlamaContextParams};
use llama_cpp_2::context::LlamaContext;
// Aliased so our own public `LlamaBackend` struct doesn't shadow the
// runtime type it must hold (a same-named field would become self-referential).
use llama_cpp_2::llama_backend::LlamaBackend as LlamaRuntime;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::{LlamaModelParams, LlamaSplitMode};
use llama_cpp_2::model::{LlamaChatMessage, LlamaChatTemplate, LlamaModel};
use llama_cpp_2::mtmd::{mtmd_default_marker, MtmdBitmap, MtmdContext, MtmdContextParams, MtmdInputText};
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::LlamaToken;

/// Fallback context window when the GGUF carries no trained-length metadata.
const FALLBACK_N_CTX: u32 = 4096;

/// Cap on the context's logical batch (`n_batch`) — the chunk size for the
/// chunked prefill in `complete`. llama.cpp accepts at most `n_batch` tokens
/// per decode call; prompts longer than one chunk (a tool manifest alone can
/// run 6-8K tokens) are submitted in several calls with globally increasing
/// positions, so the effective prompt bound is `n_ctx`, not this. 4096 is a
/// moderate chunk size (fewer decode calls than the 2048 default).
const MAX_N_BATCH: u32 = 4096;

/// KV cache quantization — the resident-memory knob. The KV cache for a 32K
/// window on Qwen3-4B is ~4.7 GB at F16; Q8_0 halves it (~2.4 GB) with
/// negligible quality loss; Q4_0 would quarter it (~1.2 GB) at a slightly
/// larger quality cost. Quantized V cache requires flash attention —
/// llama.cpp's default AUTO policy enables it automatically (and Q4_0/Q8_0
/// block size 32 divides Qwen3's head_dim 128, which the K-cache check
/// requires).
const KV_CACHE_TYPE: KvCacheType = KvCacheType::Q8_0;

/// GBNF grammar that makes tool-call blocks structurally infallible (Track
/// A). It is wired up as a **lazy** sampler: decoding is unconstrained until
/// the model emits the [`crate::tools::TOOL_CALL_FENCE`] trigger (so plain
/// prose costs nothing), and from the trigger on every token must continue a
/// well-formed call —
///
/// ```tool
/// {"name": "<tool>", "args": {...}}
/// ```
///
/// — up to the closing fence, after which the grammar is complete and only
/// EOS can be sampled: the model stops and waits for tool results, exactly
/// what the manifest instructs. The malformed-JSON feedback loops that small
/// models fall into (Track B's failure mode) cannot occur inside a triggered
/// block. The grammar's first production must stay in sync with
/// [`crate::tools::TOOL_CALL_FENCE`] (a test checks it).
const TOOL_CALL_GRAMMAR: &str = r#"
root   ::= "```tool" [ \t\n]* obj [ \t\n]* "```"
obj    ::= "{" ( member ( "," member )* )? "}"
member ::= string ":" val
val    ::= obj | arr | string | number | "true" | "false" | "null"
arr    ::= "[" ( val ( "," val )* )? "]"
string ::= "\"" ( [^"\\\x00-\x1F] | "\\" ( ["\\/bfnrt"] | "u" [0-9a-fA-F] [0-9a-fA-F] [0-9a-fA-F] [0-9a-fA-F] ) )* "\""
number ::= "-"? ( "0" | [1-9] [0-9]* ) ( "." [0-9]+ )? ( [eE] [-+]? [0-9]+ )?
"#;

/// Schema-level tool-call grammar template (Track A upgrade): identical in
/// shape to [`TOOL_CALL_GRAMMAR`] except the call object's `"name"` value is
/// constrained to the registered tool names — a malformed name (null, missing
/// `blender.`-style prefix, garbage) is impossible at decode time once the
/// fence trigger fires. `__TOOL_NAMES__` is replaced with the quoted
/// alternation by [`tool_call_grammar`]; falls back to the generic grammar
/// when no tool names are known.
///
/// NOTE: llama.cpp's GBNF parser only allows `[a-zA-Z0-9-]` in rule names
/// (no underscores!) — `parse_name`/`is_word_char` in the vendored
/// llama-grammar.cpp. Rule names here are camelCase for that reason.
const TOOL_CALL_GRAMMAR_TEMPLATE: &str = r#"
root        ::= "```tool" [ \t\n]* call [ \t\n]* "```"
call        ::= "{" [ \t\n]* nameMember [ \t\n]* ( [ \t\n]* "," [ \t\n]* member )* [ \t\n]* "}"
nameMember  ::= "\"name\"" [ \t\n]* ":" [ \t\n]* toolName
toolName    ::= "\"" ( __TOOL_NAMES__ ) "\""
member      ::= string ":" val
val         ::= obj | arr | string | number | "true" | "false" | "null"
obj         ::= "{" ( member ( "," member )* )? "}"
arr         ::= "[" ( val ( "," val )* )? "]"
string      ::= "\"" ( [^"\\\x00-\x1F] | "\\" ( ["\\/bfnrt"] | "u" [0-9a-fA-F] [0-9a-fA-F] [0-9a-fA-F] ) )* "\""
number      ::= "-"? ( "0" | [1-9] [0-9]* ) ( "." [0-9]+ )? ( [eE] [-+]? [0-9]+ )?
"#;

/// Names that can ride inside a GBNF string literal unescaped: ASCII
/// alphanumerics plus `_.-:` (MCP server names come from user config).
fn is_schema_safe_name(n: &str) -> bool {
    !n.is_empty()
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ':'))
}

/// The grammar the tool-call sampler constrains with: schema-level when any
/// tool name is registered, generic [`TOOL_CALL_GRAMMAR`] otherwise.
fn tool_call_grammar() -> String {
    let safe: Vec<String> = crate::tools::active_tool_names()
        .into_iter()
        .filter(|n| is_schema_safe_name(n))
        .collect();
    if safe.is_empty() {
        return TOOL_CALL_GRAMMAR.to_string();
    }
    let alternation: Vec<String> = safe
        .iter()
        .map(|n| format!("\"{}\"", n))
        .collect();
    TOOL_CALL_GRAMMAR_TEMPLATE.replace("__TOOL_NAMES__", &alternation.join(" | "))
}

/// Minimal FNV-1a 64-bit hasher, used for the conversation content signature
/// (`content_sig`). Not cryptographic — it only needs to change whenever the
/// conversation's committed content changes.
struct Fnv64(u64);

impl Fnv64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    fn new() -> Self {
        Self(Self::OFFSET)
    }
    fn byte(&mut self, b: u8) {
        self.0 = (self.0 ^ u64::from(b)).wrapping_mul(Self::PRIME);
    }
    fn bytes(&mut self, bs: &[u8]) {
        for &b in bs {
            self.byte(b);
        }
    }
    fn finish(self) -> u64 {
        self.0
    }
}

/// Content signature of the conversation state the KV cache is synced with:
/// FNV-1a over (system prompt + every committed message's text).
///
/// `pending_reply` selects which state to sign:
/// - `None` — the state *at generate time*: the last history message is the
///   pending user tail and is **excluded** (it is being answered now).
/// - `Some(reply)` — the state *after the turn*: every history message is
///   committed and `reply` (the text the caller will commit as the assistant
///   message) is appended.
///
/// The two agree across consecutive turns: the signature stored after turn k
/// (`Some`) equals the signature checked at turn k+1 (`None`), because the
/// caller commits exactly `reply` as the next history message.
fn content_sig(sys: &str, history: &[crate::Message], pending_reply: Option<&str>) -> u64 {
    let mut h = Fnv64::new();
    h.bytes(sys.as_bytes());
    h.byte(0);
    let n = match pending_reply {
        Some(_) => history.len(),
        None => history.len().saturating_sub(1),
    };
    for m in &history[..n] {
        h.bytes(m.text.as_bytes());
        h.byte(0);
    }
    if let Some(r) = pending_reply {
        h.bytes(r.as_bytes());
        h.byte(0);
    }
    h.finish()
}

/// One completed exchange in the token-level stable history: a user message +
/// the assistant reply that followed it. Both are kept as **text** so the fast
/// path can verify the conversation still matches what the KV cache holds
/// (append-only); the cache itself holds the token IDs (user messages
/// tokenized once when sent, assistant replies recorded at sample time).
/// Reusing the cache's own token run for history is what keeps the incremental
/// path from ever diverging (BPE re-segmentation of rendered text was the
/// source of the rebuild storms).
#[derive(Debug, Clone)]
struct StableTurn {
    /// The user message text. Diagnostic only: the `conv_sig` content hash
    /// already verifies every committed message's text each turn, so this is
    /// not read back.
    #[allow(dead_code)]
    user_text: String,
    /// Sampled token IDs of the assistant reply (EOG excluded — it never
    /// re-enters a prompt). Kept for diagnostics; the cache's `consumed`
    /// vector is the source of truth.
    #[allow(dead_code)]
    assistant_tokens: Vec<LlamaToken>,
}

/// A local GGUF model loaded with `llama-cpp-2`.
pub struct LlamaBackend {
    /// Persistent decode context for the incremental text path, created on
    /// first use. Declared **first** on purpose: fields drop in declaration
    /// order, and the context's C-side state references the runtime and the
    /// model — `llama_free` on the context must run while both are alive.
    text_ctx: Option<LlamaContext<'static>>,
    /// The vision projector (mmproj), when the model ships one next to its
    /// weights (`<stem>.mmproj.gguf`) — Phase 3 (D3). `None` = text-only.
    /// Declared before `_runtime`/`model` for the same drop-order reason:
    /// the mtmd context's C-side state references both.
    mmproj: Option<MtmdContext>,
    _runtime: LlamaRuntime,
    /// Token-level stable history (option 3): completed exchanges whose token
    /// IDs the KV cache already holds. Each entry is one user message + the
    /// assistant reply that followed it. Because these are the *same* token
    /// IDs the cache holds (user messages tokenized once when sent, assistant
    /// replies recorded at sample time), the incremental path never has to
    /// re-tokenize rendered text — the BPE divergence that caused rebuild
    /// storms is gone. See `try_stable_turn`.
    stable_history: Vec<StableTurn>,
    /// Tokens already resident in `text_ctx`'s KV cache, in order: the system
    /// prompt prefix, every completed exchange from `stable_history`, and the
    /// current turn's user-message tail. Maintained as the single source of
    /// truth for the cache layout; `stable_history` mirrors its exchange
    /// boundaries.
    consumed: Vec<LlamaToken>,
    /// Content signature of the conversation the KV cache is synced with:
    /// an FNV-1a hash of (system prompt + every committed message's text).
    /// When the conversation changes outside the append-only flow (loaded
    /// from disk, replaced, reset, edited), the signature no longer matches
    /// and the fast path declines — the slow path rebuilds the cache and
    /// re-seeds the signature.
    conv_sig: Option<u64>,
    model: LlamaModel,
    /// The model's chat template, fetched once at load.
    chat_template: LlamaChatTemplate,
    /// Context window (tokens) the model is asked to run with.
    n_ctx: u32,
    /// Hard cap on generated tokens per turn (guard against runaway output).
    max_tokens: u32,
    /// Per-model sampling (temp/seed) — resolved from the catalog by model
    /// name at load time (plan risk #9 → per-model metadata); defaults to
    /// [`SamplingSpec::default`] when the entry carries no keys.
    sampling: SamplingSpec,
}

impl LlamaBackend {
    /// Load a GGUF file. `n_ctx` is the context window in tokens; pass **0**
    /// to derive it: `min(model's trained length, KV memory budget per token)`
    /// — the budget is `kv_budget_mb` in config.toml (default 2048 MB), with
    /// [`FALLBACK_N_CTX`] used when the GGUF carries no trained-length
    /// metadata. `max_tokens` caps the assistant's generated tokens per turn
    /// (a runaway guard, not the real bound — prompt + reply must fit `n_ctx`;
    /// it is clamped to `[256, n_ctx - 512]` here so any configured value
    /// keeps that invariant).
    pub fn load(
        path: impl AsRef<Path>,
        n_ctx: u32,
        max_tokens: u32,
    ) -> Result<Self> {
        let backend = LlamaRuntime::init().map_err(|e| Error::Model(e.to_string()))?;
        // [gpu] config: device selection + split mode. Resolution needs the
        // ggml backend enumeration, which is available once the runtime is up.
        let params = model_params_from_config();
        let model = LlamaModel::load_from_file(&backend, path.as_ref(), &params)
            .map_err(|e| Error::Model(format!("load model: {e}")))?;

        // Resolve the context window: an explicit value wins; 0 means "derive
        // from the model + memory budget": min(trained length, KV budget per
        // token). The budget knob is `kv_budget_mb` in config.toml.
        let n_ctx = if n_ctx == 0 {
            let train = model.n_ctx_train();
            let train = if train == 0 { FALLBACK_N_CTX } else { train };
            let budget_bytes = kv_budget_mb().saturating_mul(1024 * 1024);
            let per_token = Self::kv_bytes_per_token(&model);
            let capped = if per_token > 0 { budget_bytes / per_token } else { u64::MAX };
            train.min(u32::try_from(capped).unwrap_or(u32::MAX))
        } else {
            n_ctx
        }
        .max(512);

        // The output cap is a runaway guard, not the real message bound: prompt
        // + reply must fit n_ctx. Clamp it to [256, n_ctx - 512] so the
        // invariant prompt+generation ≤ n_ctx holds for any configured value.
        let max_tokens = max_tokens.min(n_ctx.saturating_sub(512)).max(256);

        // Fetch the model's own chat template once; the prompt for every
        // completion is rendered through it (see `complete`).
        let chat_template = model
            .chat_template(None)
            .map_err(|e| Error::Model(format!("no chat template: {e}")))?;

        // Vision projector auto-detection (needs the model handle — before it
        // is moved into `Self`).
        let mmproj = Self::load_mmproj(&model, path.as_ref());

        // Per-model sampling: catalog `temp`/`seed` keys matched by file stem
        // (= catalog name for downloaded models); defaults otherwise.
        let sampling = path
            .as_ref()
            .file_stem()
            .and_then(|s| s.to_str())
            .map(model_sampling)
            .unwrap_or_default();

        Ok(Self {
            text_ctx: None,
            _runtime: backend,
            stable_history: Vec::new(),
            consumed: Vec::new(),
            conv_sig: None,
            model,
            chat_template,
            n_ctx,
            max_tokens,
            mmproj,
            sampling,
        })
    }

    /// Bytes of KV cache one token occupies for this model under
    /// [`KV_CACHE_TYPE`]: `n_layer × n_head_kv × head_dim × 2 (K+V) ×
    /// element size`. Block-quantized types carry their per-block scale
    /// overhead; recurrent/state models (no KV heads) yield 0 and are left
    /// uncapped by the budget.
    fn kv_bytes_per_token(model: &LlamaModel) -> u64 {
        let n_layer = u64::from(model.n_layer());
        let n_head_kv = u64::from(model.n_head_kv());
        let head_dim = Self::model_head_dim(model);
        let elem = Self::kv_element_bytes(KV_CACHE_TYPE);
        ((n_layer * n_head_kv * head_dim * 2) as f64 * elem).ceil() as u64
    }

    /// The model's attention head dimension (the K/V cache row width). The
    /// GGUF metadata key is architecture-specific (`*.attention.key_length`
    /// on Qwen3/Gemma3, `*.attention.head_dim` on the Llama family), so it
    /// is enumerated by suffix; falls back to hidden÷heads, then 128.
    fn model_head_dim(model: &LlamaModel) -> u64 {
        for i in 0..model.meta_count() {
            if let Ok(key) = model.meta_key_by_index(i) {
                if key.ends_with(".attention.key_length") || key.ends_with(".attention.head_dim") {
                    if let Ok(v) = model.meta_val_str(&key) {
                        if let Ok(n) = v.trim().parse::<u64>() {
                            if n > 0 {
                                return n;
                            }
                        }
                    }
                }
            }
        }
        let n_head = u64::from(model.n_head());
        if n_head > 0 {
            model.n_embd() as u64 / n_head
        } else {
            128
        }
    }

    /// Bytes per KV-cache element for a cache type. Block-quantized types
    /// carry per-block scale overhead (Q8_0: 34 bytes per 32 elements);
    /// unmapped types fall back to F16's 2.0 (conservative: smaller window).
    fn kv_element_bytes(t: KvCacheType) -> f64 {
        match t {
            KvCacheType::F32 => 4.0,
            KvCacheType::F16 => 2.0,
            KvCacheType::Q4_0 => 18.0 / 32.0,
            KvCacheType::Q4_1 => 20.0 / 32.0,
            KvCacheType::Q5_0 => 22.0 / 32.0,
            KvCacheType::Q5_1 => 24.0 / 32.0,
            KvCacheType::Q8_0 => 34.0 / 32.0,
            KvCacheType::Q8_1 => 36.0 / 32.0,
            _ => 2.0,
        }
    }

    /// Phase 3 (D3): a vision model ships its projector (mmproj) file next to
    /// the weights — `<model-stem>.mmproj.gguf` in the same directory (the
    /// downloader writes exactly that name). Present → image input works;
    /// absent → text-only. A corrupt/unloadable mmproj degrades to text-only
    /// (warn) rather than failing the whole load.
    fn load_mmproj(model: &LlamaModel, model_path: &Path) -> Option<MtmdContext> {
        let Some(stem) = model_path.file_stem() else {
            return None;
        };
        let Some(dir) = model_path.parent() else {
            return None;
        };
        let mmproj_path = dir.join(format!("{}.mmproj.gguf", stem.to_string_lossy()));
        if !mmproj_path.exists() {
            return None;
        }
        let Some(mmproj_str) = mmproj_path.to_str() else {
            tracing::warn!("[llama] mmproj path is not valid UTF-8 — text-only");
            return None;
        };
        match MtmdContext::init_from_file(mmproj_str, model, &MtmdContextParams::default()) {
            Ok(ctx) => {
                tracing::info!("[llama] vision enabled (mmproj: {mmproj_str})");
                Some(ctx)
            }
            Err(e) => {
                tracing::warn!("[llama] mmproj load failed ({e}) — text-only");
                None
            }
        }
    }

    /// Load with the model's trained context window (GGUF metadata, capped by
    /// the KV memory budget) and the configured per-turn output cap
    /// (`max_output_tokens` in config.toml, default 4096).
    pub fn load_default(path: impl AsRef<Path>) -> Result<Self> {
        Self::load(path, 0, max_output_tokens())
    }

    /// Self-test a loaded backend: render a minimal prompt, decode it, and
    /// confirm the first-position logits form a *valid* distribution.
    ///
    /// A GGUF that is corrupt but still has a valid header (truncated weights,
    /// flipped bytes, a bad quant) **loads fine** yet produces all-NaN or
    /// all-zero logits on inference. `load` success therefore cannot tell a
    /// good model from a broken one — only an actual decode can. A healthy
    /// model yields logits with real spread; a corrupt one does not.
    pub(crate) fn self_test(&self) -> Result<()> {
        use std::num::NonZeroU32;
        let n_ctx = NonZeroU32::new(512).unwrap();
        let mut ctx = self
            .model
            .new_context(
                &self._runtime,
                LlamaContextParams::default().with_n_ctx(Some(n_ctx)),
            )
            .map_err(|e| Error::Model(format!("self-test: new context: {e}")))?;

        // Render a short prompt through the model's own chat template. We use
        // `render_messages` directly (not `fit_prompt`) because fit_prompt
        // reserves output headroom (`max_tokens`) and would reject even a
        // one-line prompt at a small context; the self-test only needs a valid
        // decode, not budgeting.
        let (prompt, _n) =
            self.render_messages("You are a helpful assistant.", &[crate::Message::user("hi")])?;

        let tokens = self.model.vocab().tokenize(prompt.as_bytes(), true, true);
        let mut batch = LlamaBatch::new(tokens.len().max(1), 1);
        let last = (tokens.len() - 1) as i32;
        for (i, t) in (0_i32..).zip(tokens) {
            batch
                .add(t, i, &[0], i == last)
                .map_err(|e| Error::Model(format!("self-test: batch: {e}")))?;
        }
        ctx.decode(&mut batch)
            .map_err(|e| Error::Model(format!("self-test: decode: {e}")))?;

        let logits = ctx.get_logits();
        let finite: Vec<f32> = logits.iter().copied().filter(|v| v.is_finite()).collect();
        if finite.is_empty() {
            return Err(Error::Model("corrupt model: logits are not finite".into()));
        }
        let max = finite.iter().cloned().fold(f32::MIN, f32::max);
        let min = finite.iter().cloned().fold(f32::MAX, f32::min);
        if (max - min) < 1e-4 {
            return Err(Error::Model("corrupt model: degenerate (constant) logits".into()));
        }
        Ok(())
    }

    /// Tokenize a rendered prompt (system + the given history messages) using
    /// the model's own chat template. Returns the prompt text and its real
    /// token count.
    fn render_messages(
        &self,
        system: &str,
        history: &[crate::Message],
    ) -> Result<(String, usize)> {
        // Vision models: one media marker per attached image, ahead of the
        // message text — `mtmd_tokenize` splits the rendered prompt on it and
        // swaps in the image embeddings. Text-only backends ignore images but
        // leave a note so the model doesn't silently hallucinate about them.
        let marker: &str = if self.mmproj.is_some() {
            mtmd_default_marker()
        } else {
            ""
        };
        let mut messages: Vec<LlamaChatMessage> = Vec::new();
        if !system.is_empty() {
            messages.push(LlamaChatMessage::new("system".into(), system.into())
                .map_err(|e| Error::Other(format!("system message: {e}")))?)
        }
        let mut image_paths: Vec<String> = Vec::new();
        for m in history {
            let role = match m.role {
                crate::Role::System => "system",
                crate::Role::User => "user",
                crate::Role::Assistant => "assistant",
            };
            let mut text = m.text.clone();
            if !m.images.is_empty() {
                if marker.is_empty() {
                    text = format!(
                        "[{} attached image(s) — this model cannot see images]\n{text}",
                        m.images.len()
                    );
                } else {
                    text = std::iter::repeat(marker)
                        .take(m.images.len())
                        .collect::<String>()
                        + &text;
                    image_paths
                        .extend(m.images.iter().map(|ir| ir.path.to_string_lossy().into_owned()));
                }
            }
            messages.push(LlamaChatMessage::new(role.into(), text)
                .map_err(|e| Error::Other(format!("message: {e}")))?)
        }

        let prompt = self
            .model
            .apply_chat_template(&self.chat_template, &messages, true)
            .map_err(|e| Error::Model(format!("apply chat template: {e}")))?;
        let tokens = if image_paths.is_empty() {
            self.model.vocab().tokenize(prompt.as_bytes(), true, true).len()
        } else {
            self.count_vision_tokens(&prompt, &image_paths)?
        };
        Ok((prompt, tokens))
    }

    /// Exact prompt token count for the vision path. mtmd tokenizes the
    /// prompt (markers → image chunks) against **placeholder** bitmaps —
    /// dimensions from the file header, zeroed pixels (the token count depends
    /// on dimensions only, so no pixel decode is wasted here).
    fn count_vision_tokens(&self, prompt: &str, image_paths: &[String]) -> Result<usize> {
        let mtmd = self
            .mmproj
            .as_ref()
            .ok_or_else(|| Error::Other("no mmproj context".into()))?;
        let bitmaps: std::result::Result<Vec<MtmdBitmap>, String> = image_paths
            .iter()
            .map(|p| {
                let (w, h) = image_dimensions(p)?;
                MtmdBitmap::from_image_data(w, h, &vec![0u8; (w as usize) * (h as usize) * 3])
                    .map_err(|e| format!("bitmap {p:?}: {e}"))
            })
            .collect();
        let bitmaps = bitmaps.map_err(Error::Model)?;
        let refs: Vec<&MtmdBitmap> = bitmaps.iter().collect();
        let chunks = mtmd
            .tokenize(
                MtmdInputText {
                    text: prompt.to_string(),
                    add_special: true,
                    parse_special: true,
                },
                &refs,
            )
            .map_err(|e| Error::Model(format!("mtmd tokenize (count): {e}")))?;
        Ok(chunks.total_tokens())
    }

    /// Build the prompt for `conversation`, dropping the **oldest** history
    /// turns (never the system prompt or the most recent turns) until the
    /// real tokenized prompt fits within the model's context window with room
    /// left for the generated reply. Uses the model's own tokenizer + `n_ctx`,
    /// so this is exact rather than a character estimate.
    ///
    /// Returns the prompt **and the images of the kept turns** (vision path:
    /// the caller decodes exactly these, in order — the prompt's media markers
    /// must match the bitmap count).
    fn fit_prompt_images(
        &self,
        conversation: &Conversation,
        hard_cap: i32,
    ) -> Result<(String, Vec<ImageRef>)> {
        let system = conversation.system().to_string();
        let all = conversation.history().to_vec();

        let (prompt, tokens) = self.render_messages(&system, &all)?;
        if tokens as i32 <= hard_cap {
            return Ok((prompt, kept_images(&all)));
        }

        // Eviction: the conversation outgrew the context window. Trim the
        // oldest turns down to half the cap — the headroom amortizes the
        // persistent-context rebuild (the incremental text path resets when
        // the rendered prompt stops extending the KV state). Always keep the
        // last turn (the current user message) so the model has immediate
        // context.
        let target = hard_cap / 2;
        let keep_min = all.len().min(1);
        let mut drop = 0usize;
        while drop < all.len().saturating_sub(keep_min) {
            let trimmed = &all[drop + 1..];
            if trimmed.is_empty() {
                break;
            }
            let (_p, t) = self.render_messages(&system, trimmed)?;
            if t as i32 <= target {
                let (p, _) = self.render_messages(&system, trimmed)?;
                return Ok((p, kept_images(trimmed)));
            }
            drop += 1;
        }

        // Even keeping only the last turn doesn't fit — the last turn itself
        // is too large for this model. Report a clear, actionable error.
        Err(Error::Model(format!(
            "the most recent message alone exceeds the model's context window ({} tokens); \
             start a new chat or use a larger model",
            self.n_ctx
        )))
    }

    /// Run one completion over `conversation`. Each decoded text piece is
    /// passed to `on_token` as it is generated; the full reply is returned.
    ///
    /// The sampler chain for tool-protocol generations: the lazy GBNF sampler
    /// (constrains a call block once the [`crate::tools::TOOL_CALL_FENCE`]
    /// trigger fires) ahead of the usual temp/dist pair. Falls back to the
    /// unconstrained chain when the grammar cannot be built.
    fn tool_call_sampler(&self) -> LlamaSampler {
        let grammar = tool_call_grammar();
        match LlamaSampler::grammar_lazy_patterns(
            &self.model,
            &grammar,
            "root",
            &[crate::tools::TOOL_CALL_FENCE.to_string()],
            &[],
        ) {
            Ok(grammar) => {
                tracing::debug!("[llama] tool-call grammar active");
                LlamaSampler::chain_simple([
                    grammar,
                    LlamaSampler::temp(self.sampling.temp),
                    LlamaSampler::dist(self.sampling.seed),
                ])
            }
            Err(e) => {
                tracing::warn!("[llama] tool-call grammar unavailable ({e}) — unconstrained");
                LlamaSampler::chain_simple([LlamaSampler::temp(self.sampling.temp), LlamaSampler::dist(self.sampling.seed)])
            }
        }
    }

    /// ## Token-level stable history (option 3)
    ///
    /// The persistent KV cache holds, in order: the system-prompt prefix, every
    /// completed exchange (user message + assistant reply) from
    /// [`stable_history`](Self::stable_history), and the *current* user
    /// message. Each turn we:
    ///
    /// 1. Render only the **new** user message through the chat template and
    ///    tokenize it — never the assistant replies (their sampled token IDs
    ///    are reused verbatim from `stable_history`, so BPE can never
    ///    diverge on them).
    /// 2. Splice that new token run into the cache after the last completed
    ///    exchange and decode it (incremental).
    /// 3. After generation, record the sampled assistant tokens into
    ///    `stable_history` so the next turn reuses them as-is.
    ///
    /// Eviction (context overflow), conversation replacement, and vision turns
    /// fall back to the old full-prefill path — correctness never depends on
    /// the fast path.
    fn complete(
        &mut self,
        conversation: &Conversation,
        on_token: &mut dyn FnMut(String),
    ) -> Result<String> {
        let n_ctx = NonZeroU32::new(self.n_ctx).unwrap_or(NonZeroU32::new(4096).unwrap());

        // Auto-clear the cancellation flag at the start of a new generation so
        // a stale cancel from a prior turn doesn't immediately abort this one.
        crate::begin_generation();

        // Track A: when the tool protocol is in effect (the system prompt
        // carries the manifest — marked by the fence constant), constrain
        // tool-call blocks with the lazy GBNF sampler so the JSON shape is
        // guaranteed at decode time. Plain chat keeps the unconstrained chain.
        let mut sampler = if conversation.system().contains(crate::tools::TOOL_CALL_FENCE) {
            self.tool_call_sampler()
        } else {
            LlamaSampler::chain_simple([LlamaSampler::temp(self.sampling.temp), LlamaSampler::dist(self.sampling.seed)])
        };

        // ── fast path: token-level stable history ─────────────────────────
        // Applies to text-only turns whose history is append-only on top of
        // what the KV cache already holds. Anything unexpected (vision images,
        // eviction, a replaced conversation) falls through to the full-prefill
        // path below, which is always correct.
        //
        // The gate is "the pending user message carries no images", NOT "the
        // model has no vision projector": a vision model answering a text-only
        // turn uses the token-level stable history exactly like a text-only
        // model — the projector is only needed when the turn actually carries
        // images. Gating on `mmproj.is_none()` instead disabled the fast path
        // entirely for vision models (every turn paid full render + tokenize +
        // the fragile `starts_with` incremental check).
        let pending_is_text = conversation
            .history()
            .last()
            .map(|m| m.images.is_empty())
            .unwrap_or(true);
        if pending_is_text {
            if let Some(result) = self.try_stable_turn(conversation, &mut sampler, on_token)? {
                return Ok(result);
            }
        }

        // ── slow path: full prompt render + incremental/rebuild ───────────
        // Hard cap on the rendered prompt: prompt + reply must fit the context
        // window. `max_tokens` is clamped to n_ctx - 512 at load time, so
        // reserving exactly max_tokens here keeps prompt+generation ≤ n_ctx for
        // any configured value. Exceeding the cap triggers eviction (see
        // `fit_prompt_images`), which rebuilds the persistent context.
        let hard_cap = self.n_ctx as i32 - self.max_tokens as i32;
        let (prompt, images) = self.fit_prompt_images(conversation, hard_cap)?;

        if self.mmproj.is_some() && !images.is_empty() {
            let mut ctx = self
                .model
                .new_context(&self._runtime, Self::context_params(n_ctx))
                .map_err(|e| Error::Model(format!("new context: {e}")))?;
            let mtmd = self
                .mmproj
                .as_mut()
                .ok_or_else(|| Error::Other("no mmproj context".into()))?;
            let mut discard = Vec::new();
            let (first_idx, n_cur0) = decode_vision_prompt(mtmd, &mut ctx, &prompt, &images)?;
            return self.run_generation(
                &mut ctx,
                &mut sampler,
                n_cur0,
                first_idx,
                on_token,
                &mut discard,
            );
        }

        // Text path: incremental decoding against the persistent context.
        let tokens_list = self.model.vocab().tokenize(prompt.as_bytes(), true, true);
        self.ensure_text_ctx(n_ctx)?;
        // The rendered prompt must extend what the KV cache already holds.
        // When it doesn't (history evicted / conversation replaced / a barge-in
        // shifted a token boundary), rebuild from scratch — the fast path is
        // an optimization, never a correctness requirement.
        if !self.consumed.is_empty() && !tokens_list.starts_with(&self.consumed) {
            tracing::debug!(
                "[llama] context REBUILD: prompt does not extend KV cache (consumed={}, prompt={})",
                self.consumed.len(),
                tokens_list.len(),
            );
            self.text_ctx = None;
            self.consumed.clear();
            self.stable_history.clear();
            self.ensure_text_ctx(n_ctx)?;
        }
        let start = self.consumed.len();
        if start > 0 {
            tracing::debug!(
                "[llama] incremental: {} new prompt tokens (cache had {})",
                tokens_list.len().saturating_sub(start),
                start,
            );
        }
        // `tokens_list` is the full rendered prompt; the cache already holds
        // its first `start` tokens (the `starts_with` check above), so only
        // the suffix is new — decode it at the absolute positions `start..`.
        self.decode_prompt_chunks(&tokens_list[start..], start)?;
        // The KV cache now holds exactly this prompt; the generation loop
        // appends its tokens to `consumed`.
        self.consumed.clear();
        self.consumed.extend_from_slice(&tokens_list);
        // Take the context and the tracker out of `self` so the generation
        // loop (which only needs `&self`) can append to the tracker without
        // borrow conflicts; restore both afterwards.
        let mut ctx = self.text_ctx.take().expect("text context");
        let mut gen_tokens = std::mem::take(&mut self.consumed);
        let result = self.run_generation(
            &mut ctx,
            &mut sampler,
            tokens_list.len() as i32,
            -1,
            on_token,
            &mut gen_tokens,
        );
        self.text_ctx = Some(ctx);
        self.consumed = gen_tokens;
        result
    }

    /// Token-level stable-history fast path for a text-only turn.
    ///
    /// Returns `Ok(Some(reply))` when the turn was handled entirely through the
    /// persistent KV cache; `Ok(None)` when the fast path does not apply and
    /// the caller must fall through to the full-prefill path (always correct).
    ///
    /// ## Cache layout (all token IDs, in order)
    ///
    /// ```text
    /// [sys prefix] [user0 asst0] [user1 asst1] ... [current user tail]
    /// ```
    ///
    /// - **sys prefix**: the system prompt rendered through the chat template
    ///   as a standalone message, decoded once when the cache is seeded.
    /// - **user_i**: the user message rendered through the template as a
    ///   standalone message (with the generation-prompt tail), tokenized
    ///   **once** when the turn is sent.
    /// - **asst_i**: the assistant reply's tokens, recorded **at sample time**
    ///   never re-tokenized. This is what eliminates the BPE divergence
    ///   that caused the rebuild storms: the cache always holds the exact
    ///   sampled token run, so the next turn never re-derives it.
    ///
    /// ## Sync check
    ///
    /// The conversation is trusted to be append-only on top of the cache when
    /// its signature `(system-prompt hash, history length)` matches what the
    /// cache was last synced to. A replaced/loaded/reset conversation fails
    /// the check, falling back to full-prefill rebuild. The old `starts_with`
    /// BPE comparison in the slow path remains as a last-resort net.
    fn try_stable_turn(
        &mut self,
        conversation: &Conversation,
        sampler: &mut LlamaSampler,
        on_token: &mut dyn FnMut(String),
    ) -> Result<Option<String>> {
        let history = conversation.history();
        // Shape: k completed (user, assistant) exchanges + one pending user
        // message. The last message must be the user turn being answered.
        if history.is_empty() || history.last().map(|m| m.role) != Some(crate::Role::User) {
            return Ok(None);
        }
        if history.len() != 2 * self.stable_history.len() + 1 {
            // History grew/shrank outside the append-only flow (loaded from
            // disk, replaced, reset): the cache no longer mirrors it.
            return Ok(None);
        }
        // Every completed exchange must start with a user message.
        for i in 0..self.stable_history.len() {
            if history[2 * i].role != crate::Role::User {
                return Ok(None);
            }
        }
        // System-prompt stability + content check: the cache holds the system
        // prefix and every committed message's tokens. A content hash of
        // (system prompt + all *committed* message texts — everything except
        // the pending user tail being answered now) catches any replacement:
        // a loaded/edited/reset conversation with different text fails here
        // even when its length coincidentally matches.
        let sys = conversation.system();
        // Committed = every message except the pending user tail being
        // answered now. The signature must match what the last successful
        // turn predicted (see `content_sig`).
        //
        // Bootstrap: a pristine backend (nothing decoded, no signature yet) is
        // the canonical append-only state — the fast path seeds its own cache
        // below. Without this, `conv_sig` starts as `None` and nothing else
        // ever sets it, so the check `None != Some(..)` rejects every first
        // turn and the fast path could never activate at all.
        let sig_ok = match self.conv_sig {
            None => self.consumed.is_empty(),
            Some(sig) => sig == content_sig(sys, history, None),
        };
        if !sig_ok {
            return Ok(None);
        }

        let n_ctx = NonZeroU32::new(self.n_ctx).unwrap_or(NonZeroU32::new(4096).unwrap());

        // -- seed the cache on the first fast-path turn ---------------------
        if self.consumed.is_empty() {
            self.text_ctx = None;
            self.stable_history.clear();
            self.ensure_text_ctx(n_ctx)?;
            // System prefix: render [system] standalone (no generation
            // prompt) and decode it. The template renders a lone system
            // message identically wherever it appears (role-tagged), so this
            // prefix is byte-for-byte what the full-prompt render would put
            // at this position.
            let sys_prompt = self
                .model
                .apply_chat_template(
                    &self.chat_template,
                    &[LlamaChatMessage::new("system".into(), sys.to_string())
                        .map_err(|e| Error::Other(format!("system message: {e}")))?],
                    false,
                )
                .map_err(|e| Error::Model(format!("apply chat template: {e}")))?;
            let sys_tokens = self.model.vocab().tokenize(sys_prompt.as_bytes(), true, true);
            self.decode_prompt_chunks(&sys_tokens, 0)?;
            self.consumed.extend_from_slice(&sys_tokens);
        }

        // -- token</think><tool_call>

        // -- token</think><tool_call>

        // -- token</think><tool_call>
        let new_user = &history[history.len() - 1];
        let tail_prompt = self
            .model
            .apply_chat_template(
                &self.chat_template,
                &[LlamaChatMessage::new("user".into(), new_user.text.clone())
                    .map_err(|e| Error::Other(format!("message: {e}")))?],
                true, // add_generation_prompt -> the assistant tail
            )
            .map_err(|e| Error::Model(format!("apply chat template: {e}")))?;
        let tail_tokens = self.model.vocab().tokenize(tail_prompt.as_bytes(), true, true);
        if tail_tokens.is_empty() {
            return Ok(None);
        }
        // Budget: cache + new tail + the max generation must fit the window.
        // Overflow declines so the slow path can evict (trim history) instead.
        let total = self.consumed.len() + tail_tokens.len();
        if total as i32 > self.n_ctx as i32 - self.max_tokens as i32 {
            return Ok(None);
        }

        // -- decode the new user tail into the persistent context -----------
        let start = self.consumed.len();
        self.decode_prompt_chunks(&tail_tokens, start)?;
        self.consumed.extend_from_slice(&tail_tokens);

        // -- generate ----------------------------------------------------
        let mut ctx = self.text_ctx.take().expect("text context");
        let mut gen_tokens = std::mem::take(&mut self.consumed);
        let result = self.run_generation(
            &mut ctx,
            sampler,
            (start + tail_tokens.len()) as i32,
            -1,
            on_token,
            &mut gen_tokens,
        );
        self.text_ctx = Some(ctx);
        // Snapshot the reply's tokens before `gen_tokens` moves into
        // `self.consumed`: `gen_tokens[start + tail_tokens.len()..]` is
        // exactly the assistant reply (EOG is never tracked).
        let asst_tokens: Vec<LlamaToken> =
            gen_tokens[start + tail_tokens.len()..].iter().copied().collect();
        self.consumed = gen_tokens;

        match result {
            Ok(full) => {
                self.stable_history.push(StableTurn {
                    user_text: new_user.text.clone(),
                    assistant_tokens: asst_tokens,
                });
                // Sync signature: the cache now holds one more exchange.
                // The signature covers the conversation as it will look next
                // turn: system prompt + every message of the history at
                // generate time + the reply just generated (which the caller
                // commits as the next committed message).
                self.conv_sig = Some(content_sig(sys, history, Some(full.as_str())));
                Ok(Some(full))
            }
            Err(e) => {
                // Generation failed/cancelled mid-way: the cache holds the new
                // tail but no complete reply. Invalidate the signature so the
                // next turn rebuilds rather than trusting a partial state.
                self.conv_sig = None;
                Err(e)
            }
        }
    }

    /// Context parameters shared by every context creation.
    fn context_params(n_ctx: NonZeroU32) -> LlamaContextParams {
        LlamaContextParams::default()
            .with_n_ctx(Some(n_ctx))
            // Raise the batch cap so a tool-calling prompt (system manifest +
            // tool results) fits the chunked decode; llama.cpp clamps it to
            // n_ctx itself, mirrored here for clarity.
            .with_n_batch(n_ctx.get().min(MAX_N_BATCH))
            // Quantized KV cache: halves the resident KV memory (see
            // `KV_CACHE_TYPE`). llama.cpp's AUTO flash-attention policy
            // upgrades itself to ENABLED because the V cache is quantized.
            .with_type_k(KV_CACHE_TYPE)
            .with_type_v(KV_CACHE_TYPE)
    }

    /// Create the persistent text context on first use (or after a rebuild).
    fn ensure_text_ctx(&mut self, n_ctx: NonZeroU32) -> Result<()> {
        if self.text_ctx.is_some() {
            return Ok(());
        }
        let ctx = self
            .model
            .new_context(&self._runtime, Self::context_params(n_ctx))
            .map_err(|e| Error::Model(format!("new context: {e}")))?;
        // SAFETY: `LlamaContext`'s lifetime parameter is PhantomData-only —
        // the binding stores raw C pointers (`Ptr<llama_context>`), and the
        // C-side runtime/model outlive the context (field declaration order:
        // `text_ctx` drops before `_runtime` and `model`). Erasing the
        // borrowed lifetime lets the context live inside `self`.
        self.text_ctx = Some(unsafe { std::mem::transmute(ctx) });
        Ok(())
    }

    /// Decode `tokens` into the persistent text context at the absolute
    /// positions `start..start+tokens.len()`, in chunks of at most `n_batch`
    /// (llama.cpp's per-call limit). `tokens` is exactly the slice to decode
    /// (the caller decides what is new); positions are global token indices.
    fn decode_prompt_chunks(&mut self, tokens: &[LlamaToken], start: usize) -> Result<()> {
        let n_batch = self
            .text_ctx
            .as_ref()
            .ok_or_else(|| Error::Other("no text context".into()))?
            .n_batch() as usize;
        let total = tokens.len();
        let mut i = 0;
        while i < total {
            let end = (i + n_batch).min(total);
            let mut batch = LlamaBatch::new(end - i, 1);
            for (j, token) in tokens[i..end].iter().enumerate() {
                // Logits are only needed for the very last prompt token (the
                // position the first generated token samples from); earlier
                // chunks need none.
                let want_logits = end == total && j == end - i - 1;
                batch
                    .add(*token, (start + i + j) as i32, &[0], want_logits)
                    .map_err(|e| Error::Model(format!("batch add: {e}")))?;
            }
            self.text_ctx
                .as_mut()
                .ok_or_else(|| Error::Other("no text context".into()))?
                .decode(&mut batch)
                .map_err(|e| Error::Model(format!("decode prompt: {e}")))?;
            i = end;
        }
        Ok(())
    }

    /// The generation loop (shared by the text and vision prompt-decode
    /// paths). `first_idx` = the output index sampled from after the prompt
    /// decode (text: the last prompt position; vision: `-1` = last row);
    /// `n_cur0` = the position of the first generated token.
    fn run_generation(
        &self,
        ctx: &mut LlamaContext<'_>,
        sampler: &mut LlamaSampler,
        mut n_cur: i32,
        first_idx: i32,
        on_token: &mut dyn FnMut(String),
        gen_out: &mut Vec<LlamaToken>,
    ) -> Result<String> {
        let mut decoder = encoding_rs::UTF_8.new_decoder();
        let mut out = String::new();
        let mut batch = LlamaBatch::new(1, 1);
        let mut first = true;
        for _ in 0..self.max_tokens {
            // Check for a cancellation request (e.g. barge-in interrupt).
            if crate::is_cancelled() {
                break;
            }
            let idx = if first { first_idx } else { 0 };
            first = false;
            // NB: no explicit `sampler.accept(token)` here — the C
            // `llama_sampler_sample` already accepts the sampled token into
            // the chain (llama-sampler.cpp). A second accept would double
            // every token, which corrupts stateful samplers (the grammar
            // runs a token ahead -> empty stacks -> C++ exception -> abort).
            let token = sampler.sample(ctx, idx);
            if self.model.vocab().is_eog(token) {
                break;
            }
            // Track generated tokens for the incremental path: the next turn's
            // rendered prompt must start with the prompt+generation this KV
            // cache holds. EOG is not tracked (it never re-enters a prompt).
            gen_out.push(token);
            let piece = self.model.vocab().token_to_piece(token, true, None);
            let mut chunk = String::with_capacity(decoder.max_utf8_buffer_length(piece.len()).unwrap_or(8));
            let (_, _, _) = decoder.decode_to_string(&piece, &mut chunk, false);
            out.push_str(&chunk);
            if !chunk.is_empty() {
                on_token(chunk);
            }

            batch.clear();
            batch
                .add(token, n_cur, &[0], true)
                .map_err(|e| Error::Model(format!("batch add gen: {e}")))?;
            n_cur += 1;
            ctx.decode(&mut batch)
                .map_err(|e| Error::Model(format!("decode gen: {e}")))?;
        }

        if out.is_empty() {
            return Err(Error::Empty);
        }
        Ok(out)
    }
}

/// Decode the vision prompt into the context via mtmd: real RGB bitmaps →
/// chunks (markers → image embeddings, text → tokens) → `eval_chunks`.
/// Returns `(first sample idx, first generation position)`. The idx is `-1`
/// (= last output row): the final decode was the last text chunk — the chat
/// template's assistant-turn tail — whose last position holds the next-token
/// logits.
fn decode_vision_prompt(
    mtmd: &mut MtmdContext,
    ctx: &mut LlamaContext<'_>,
    prompt: &str,
    images: &[ImageRef],
) -> Result<(i32, i32)> {
    let bitmaps: std::result::Result<Vec<MtmdBitmap>, String> = images
        .iter()
        .map(|ir| {
            let path = ir.path.to_string_lossy().into_owned();
            let (w, h, rgb) = decode_image_rgb(&path)?;
            MtmdBitmap::from_image_data(w, h, &rgb).map_err(|e| format!("bitmap {path:?}: {e}"))
        })
        .collect();
    let bitmaps = bitmaps.map_err(Error::Model)?;
    let refs: Vec<&MtmdBitmap> = bitmaps.iter().collect();
    let chunks = mtmd
        .tokenize(
            MtmdInputText {
                text: prompt.to_string(),
                add_special: true,
                parse_special: true,
            },
            &refs,
        )
        .map_err(|e| Error::Model(format!("mtmd tokenize: {e}")))?;
    let n_batch = ctx.n_batch() as i32;
    let new_n_past = chunks
        .eval_chunks(mtmd, ctx, 0, 0, n_batch, true)
        .map_err(|e| Error::Model(format!("mtmd eval chunks: {e}")))?;
    Ok((-1, new_n_past as i32))
}

/// Images of the kept turns, in prompt order (the media markers must match
/// the bitmap count — see [`LlamaBackend::fit_prompt_images`]).
fn kept_images(msgs: &[crate::Message]) -> Vec<ImageRef> {
    msgs.iter()
        .flat_map(|m| m.images.iter().cloned())
        .collect()
}

/// Decode an image file to RGB888 (pure-Rust `image` crate). The C wuffs
/// decoder inside mtmd is stubbed out in the vendored sys crate (its symbols
/// clash with skia's prebuilt wuffs), so decoding happens here and the RGB
/// buffer goes straight into [`MtmdBitmap::from_image_data`].
fn decode_image_rgb(path: &str) -> std::result::Result<(u32, u32, Vec<u8>), String> {
    let img = image::open(path).map_err(|e| format!("cannot open image {path:?}: {e}"))?;
    let rgb = img.to_rgb8();
    let (w, h) = (rgb.width(), rgb.height());
    Ok((w, h, rgb.into_raw()))
}

/// Image dimensions without decoding the pixels (header parse only).
fn image_dimensions(path: &str) -> std::result::Result<(u32, u32), String> {
    image::image_dimensions(path).map_err(|e| format!("cannot read image {path:?}: {e}"))
}

impl Llm for LlamaBackend {
    fn generate(
        &mut self,
        conversation: &Conversation,
        on_token: &mut dyn FnMut(String),
    ) -> Result<String> {
        self.complete(conversation, on_token)
    }

    fn context_window(&self) -> Option<usize> {
        Some(self.n_ctx as usize)
    }
}

// ── [gpu] config: device selection ───────────────────────────────────────────

/// Build the model params from the `[gpu]` config section: device selection
/// (`device`) + multi-device split mode (`split_mode`). Falls back to
/// llama.cpp's own default selection (main_gpu=0) whenever resolution yields
/// nothing — the app must never fail to start over a GPU choice.
fn model_params_from_config() -> LlamaModelParams {
    let split = gpu_split_mode();
    let make_params = || {
        LlamaModelParams::default().with_split_mode(match split {
            GpuSplitMode::None => LlamaSplitMode::None,
            GpuSplitMode::Layer => LlamaSplitMode::Layer,
            GpuSplitMode::Row => LlamaSplitMode::Row,
            GpuSplitMode::Tensor => LlamaSplitMode::Tensor,
        })
    };
    let mut params = make_params();
    let idxs = match gpu_device() {
        GpuDeviceSpec::Auto => best_gpu_index().map(|i| vec![i]).unwrap_or_default(),
        GpuDeviceSpec::Refs(refs) => resolve_gpu_refs(&refs),
    };
    if idxs.len() > 1 && split == GpuSplitMode::None {
        tracing::warn!(
            "[gpu] {} devices selected but split_mode = \"none\" — llama.cpp keeps \
             only the first; set [gpu] split_mode = \"layer\"/\"row\"/\"tensor\" to \
             spread the model across all of them",
            idxs.len()
        );
    }
    if !idxs.is_empty() {
        // `with_devices` consumes `params`; on error rebuild the base params.
        params = match params.with_devices(&idxs) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    "[gpu] device selection failed ({e}) — using llama.cpp's default selection"
                );
                make_params()
            }
        };
    }
    params
}

/// One ggml backend device as seen by the enumeration.
struct GgmlDevice {
    index: usize,
    name: String,
    /// Typed via the sys bindings' own alias (`c_enum` under the hood): the
    /// underlying width of a C enum is platform-dependent (MSVC: `int`,
    /// clang targets: often `unsigned`), so never hard-code `i32`/`u32` here.
    dev_type: llama_cpp_sys_2::ggml_backend_dev_type,
    free: u64,
    total: u64,
}

/// Enumerate the registered ggml backend devices. Empty when nothing is
/// registered (callers then fall back to llama.cpp's default selection).
fn ggml_devices() -> Vec<GgmlDevice> {
    let n = unsafe { llama_cpp_sys_2::ggml_backend_dev_count() };
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let dev = unsafe { llama_cpp_sys_2::ggml_backend_dev_get(i) };
        if dev.is_null() {
            continue;
        }
        let dev_type = unsafe { llama_cpp_sys_2::ggml_backend_dev_type(dev) };
        let mut props: llama_cpp_sys_2::ggml_backend_dev_props = unsafe { std::mem::zeroed() };
        unsafe { llama_cpp_sys_2::ggml_backend_dev_get_props(dev, &mut props) };
        let name =
            unsafe { std::ffi::CStr::from_ptr(llama_cpp_sys_2::ggml_backend_dev_name(dev)) }
                .to_string_lossy()
                .into_owned();
        out.push(GgmlDevice {
            index: i,
            name,
            dev_type,
            free: props.memory_free as u64,
            total: props.memory_total as u64,
        });
    }
    out
}

/// The GPU-type device with the most free memory (tie-break: most total).
/// This is what makes `device = "auto"` pick the Tesla V100s over a small
/// display GPU that happens to enumerate first.
fn best_gpu_index() -> Option<usize> {
    ggml_devices()
        .into_iter()
        .filter(|d| d.dev_type == llama_cpp_sys_2::GGML_BACKEND_DEVICE_TYPE_GPU)
        .max_by_key(|d| (d.free, d.total))
        .map(|d| d.index)
}

/// Resolve `[gpu] device` references to ggml backend device indices:
/// an index is used as-is (when in range); a name substring selects EVERY
/// device whose name contains it (case-insensitive). Unresolvable entries
/// are warned about and skipped.
fn resolve_gpu_refs(refs: &[GpuDeviceRef]) -> Vec<usize> {
    let devs = ggml_devices();
    let mut idxs: Vec<usize> = Vec::new();
    for r in refs {
        match r {
            GpuDeviceRef::Index(n) => {
                if *n < devs.len() {
                    idxs.push(*n);
                } else {
                    tracing::warn!(
                        "[gpu] device index {n} out of range ({} registered) — ignored",
                        devs.len()
                    );
                }
            }
            GpuDeviceRef::Name(s) => {
                let needle = s.to_lowercase();
                let mut hits = 0;
                for d in &devs {
                    if d.name.to_lowercase().contains(&needle) {
                        idxs.push(d.index);
                        hits += 1;
                    }
                }
                if hits == 0 {
                    tracing::warn!("[gpu] no registered device name contains \"{s}\" — ignored");
                }
            }
        }
    }
    let mut seen = std::collections::HashSet::new();
    idxs.retain(|i| seen.insert(*i));
    idxs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{parse_tool_calls, Danger, Tool, ToolRegistry};
    use serde_json::{json, Value};
    use std::sync::Arc;

    #[test]
    fn grammar_stays_in_sync_with_the_fence_trigger() {
        // The lazy sampler triggers on TOOL_CALL_FENCE and its first
        // production must accept exactly that text — if the two ever drift,
        // every triggered call is forced into a grammar dead end.
        assert!(TOOL_CALL_GRAMMAR.contains(crate::tools::TOOL_CALL_FENCE));
    }

    #[test]
    fn schema_grammar_constrains_registered_names() {
        // Populate the process-global name list through a real registry, then
        // check the built grammar constrains "name" to it (Track A: a
        // malformed name is impossible at decode time).
        struct Named(&'static str);
        impl Tool for Named {
            fn name(&self) -> &'static str {
                self.0
            }
            fn description(&self) -> &'static str {
                "stub"
            }
            fn parameters(&self) -> Value {
                json!({"type": "object"})
            }
            fn danger(&self) -> Danger {
                Danger::ReadOnly
            }
            fn execute(&self, _args: Value) -> std::result::Result<Value, String> {
                Ok(Value::Null)
            }
        }
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(Named("schema_probe_tool")));
        let g = tool_call_grammar();
        assert!(g.contains(crate::tools::TOOL_CALL_FENCE), "fence trigger");
        assert!(g.contains("\"schema_probe_tool\""), "name alternation");
        assert!(g.contains("nameMember"), "name production");
    }

    /// A mock of the assistant's network tool — the call target for the
    /// real-model test below.
    struct HttpTool;
    impl Tool for HttpTool {
        fn name(&self) -> &'static str {
            "http_request"
        }
        fn description(&self) -> &'static str {
            "Fetch an http(s) URL and return the body"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]})
        }
        fn danger(&self) -> Danger {
            Danger::Network
        }
        fn execute(&self, _args: Value) -> std::result::Result<Value, String> {
            Ok(json!({"ok": true}))
        }
    }

    /// Resolve a GGUF for the test: `CHATX_MODEL`, else the app's default
    /// selected model (`~/.chatx/default/models/selected-model`). `None` →
    /// the test skips itself.
    fn test_model_path() -> Option<std::path::PathBuf> {
        if let Some(p) = std::env::var_os("CHATX_MODEL") {
            let p = std::path::PathBuf::from(p);
            if p.is_file() {
                return Some(p);
            }
        }
        let home = std::env::var("HOME").ok()?;
        let models = std::path::Path::new(&home).join(".chatx/default/models");
        let name = std::fs::read_to_string(models.join("selected-model")).ok()?;
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let p = models.join(format!("{name}.gguf"));
        p.is_file().then_some(p)
    }

    /// End-to-end proof of Track A: with a real model and the tool manifest
    /// in the system prompt, every emitted tool call is well-formed — the
    /// lazy grammar guarantees the JSON shape at decode time, so Track B's
    /// "malformed tool-call JSON" feedback loops cannot occur inside a
    /// triggered block. Skipped when no GGUF is available.
    #[test]
    fn real_model_tool_calls_are_well_formed() {
        let Some(path) = test_model_path() else {
            eprintln!("skip: no GGUF model (set CHATX_MODEL or select one in the app)");
            return;
        };
        let mut backend = LlamaBackend::load_default(path).expect("load GGUF");
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(HttpTool));
        let mut conv = Conversation::new(format!(
            "You are ChatX's built-in assistant. Be concise.{}",
            reg.manifest()
        ));
        conv.user(
            "Fetch https://example.com right now: call the http_request tool \
             with its url argument. Emit the tool block immediately.",
        );
        let out = backend.generate(&conv, &mut |_| {}).expect("generate");
        tracing::info!("[test] model output:\n{out}");
        let parse = parse_tool_calls(&out);
        assert!(
            parse.malformed.is_empty(),
            "grammar must prevent malformed blocks: {:?}",
            parse.malformed
        );
        assert!(
            !parse.calls.is_empty(),
            "the model should have called the tool; output:\n{out}"
        );
        for call in &parse.calls {
            assert_eq!(call.name, "http_request");
            assert!(
                call.args.get("url").and_then(|v| v.as_str()).is_some(),
                "args: {}",
                call.args
            );
        }
    }
}
