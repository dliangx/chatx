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

use std::path::Path;

use chatx_core::config::{gpu_device, gpu_split_mode, GpuDeviceRef, GpuDeviceSpec, GpuSplitMode};
use crate::conversation::Conversation;
use crate::{Error, Llm, Result};
use llama_cpp_2::context::params::LlamaContextParams;
// Aliased so our own public `LlamaBackend` struct doesn't shadow the
// runtime type it must hold (a same-named field would become self-referential).
use llama_cpp_2::llama_backend::LlamaBackend as LlamaRuntime;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::{LlamaModelParams, LlamaSplitMode};
use llama_cpp_2::model::{LlamaChatMessage, LlamaChatTemplate, LlamaModel};
use llama_cpp_2::sampling::LlamaSampler;

/// A local GGUF model loaded with `llama-cpp-2`.
pub struct LlamaBackend {
    _runtime: LlamaRuntime,
    model: LlamaModel,
    /// The model's chat template, fetched once at load.
    chat_template: LlamaChatTemplate,
    /// Context window (tokens) the model is asked to run with.
    n_ctx: u32,
    /// Hard cap on generated tokens per turn (guard against runaway output).
    max_tokens: u32,
}

impl LlamaBackend {
    /// Load a GGUF file. `n_ctx` is the context window (defaults to 4096);
    /// `max_tokens` caps the assistant's output length per turn (default 2048).
    pub fn load(
        path: impl AsRef<Path>,
        n_ctx: u32,
        max_tokens: u32,
    ) -> Result<Self> {
        let n_ctx = n_ctx.max(512);

        let backend = LlamaRuntime::init().map_err(|e| Error::Model(e.to_string()))?;
        // [gpu] config: device selection + split mode. Resolution needs the
        // ggml backend enumeration, which is available once the runtime is up.
        let params = model_params_from_config();
        let model = LlamaModel::load_from_file(&backend, path.as_ref(), &params)
            .map_err(|e| Error::Model(format!("load model: {e}")))?;

        // Fetch the model's own chat template once; the prompt for every
        // completion is rendered through it (see `complete`).
        let chat_template = model
            .chat_template(None)
            .map_err(|e| Error::Model(format!("no chat template: {e}")))?;

        Ok(Self {
            _runtime: backend,
            model,
            chat_template,
            n_ctx,
            max_tokens,
        })
    }

    /// Load with default context (4096) and output cap (2048).
    pub fn load_default(path: impl AsRef<Path>) -> Result<Self> {
        Self::load(path, 4096, 2048)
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
        let mut messages: Vec<LlamaChatMessage> = Vec::new();
        if !system.is_empty() {
            messages.push(LlamaChatMessage::new("system".into(), system.into())
                .map_err(|e| Error::Other(format!("system message: {e}")))?)
        }
        for m in history {
            let role = match m.role {
                crate::Role::System => "system",
                crate::Role::User => "user",
                crate::Role::Assistant => "assistant",
            };
            messages.push(LlamaChatMessage::new(role.into(), m.text.clone())
                .map_err(|e| Error::Other(format!("message: {e}")))?)
        }

        let prompt = self
            .model
            .apply_chat_template(&self.chat_template, &messages, true)
            .map_err(|e| Error::Model(format!("apply chat template: {e}")))?;
        let tokens = self.model.vocab().tokenize(prompt.as_bytes(), true, true).len();
        Ok((prompt, tokens))
    }

    /// Build the prompt for `conversation`, dropping the **oldest** history
    /// turns (never the system prompt or the most recent turns) until the
    /// real tokenized prompt fits within the model's context window with room
    /// left for the generated reply. Uses the model's own tokenizer + `n_ctx`,
    /// so this is exact rather than a character estimate.
    fn fit_prompt(
        &self,
        conversation: &Conversation,
        budget: i32,
    ) -> Result<String> {
        let system = conversation.system().to_string();
        let all = conversation.history().to_vec();

        // Reserve room for the reply so the full turn (prompt + output) fits.
        let max_prompt_tokens = budget - self.max_tokens.min(self.n_ctx as u32 / 4) as i32;

        let (prompt, tokens) = self.render_messages(&system, &all)?;
        if tokens as i32 <= max_prompt_tokens {
            return Ok(prompt);
        }

        // Drop oldest turns one at a time until it fits. Always keep the last
        // turn (the current user message) so the model has immediate context.
        let keep_min = all.len().min(1);
        let mut drop = 0usize;
        while drop < all.len().saturating_sub(keep_min) {
            let trimmed = &all[drop + 1..];
            if trimmed.is_empty() {
                break;
            }
            let (_p, t) = self.render_messages(&system, trimmed)?;
            if t as i32 <= max_prompt_tokens {
                return self.render_messages(&system, trimmed).map(|(p, _)| p);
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
    fn complete(
        &mut self,
        conversation: &Conversation,
        on_token: &mut dyn FnMut(String),
    ) -> Result<String> {
        use std::num::NonZeroU32;

        let backend = &self._runtime;
        let n_ctx = NonZeroU32::new(self.n_ctx).unwrap_or(NonZeroU32::new(4096).unwrap());

        let ctx = self
            .model
            .new_context(backend, LlamaContextParams::default().with_n_ctx(Some(n_ctx)))
            .map_err(|e| Error::Model(format!("new context: {e}")))?;

        // Trim the history (oldest first) to the context's REAL decode limit.
        // A prompt is submitted in one batch, so it must fit in `n_batch`
        // (which is <= `n_ctx`), leaving room for the generated reply. Budget
        // on the smaller of the two so the `n_tokens_all <= n_batch` assert in
        // `llama_decode` can never fire.
        let budget = ctx.n_batch().min(ctx.n_ctx()) as i32;
        let prompt = self.fit_prompt(conversation, budget)?;

        let mut ctx = ctx;
        let tokens_list = self.model.vocab().tokenize(prompt.as_bytes(), true, true);

        // The batch must hold the whole prompt at once; size it to the prompt
        // (not a fixed 512) so longer first messages don't hit InsufficientSpace.
        let mut batch = LlamaBatch::new(tokens_list.len().max(1), 1);
        let last_index: i32 = (tokens_list.len() - 1) as i32;
        for (i, token) in (0_i32..).zip(tokens_list) {
            let is_last = i == last_index;
            batch
                .add(token, i, &[0], is_last)
                .map_err(|e| Error::Model(format!("batch add: {e}")))?;
        }
        ctx.decode(&mut batch)
            .map_err(|e| Error::Model(format!("decode prompt: {e}")))?;

        let mut sampler = LlamaSampler::chain_simple([LlamaSampler::temp(0.8f32), LlamaSampler::dist(1234)]);
        let mut decoder = encoding_rs::UTF_8.new_decoder();
        let mut out = String::new();

        // Auto-clear the cancellation flag at the start of a new generation so
        // a stale cancel from a prior turn doesn't immediately abort this one.
        crate::begin_generation();

        let mut n_cur = batch.n_tokens();
        for _ in 0..self.max_tokens {
            // Check for a cancellation request (e.g. barge-in interrupt).
            if crate::is_cancelled() {
                break;
            }
            let token = sampler.sample(&ctx, batch.n_tokens() - 1);
            sampler.accept(token);
            if self.model.vocab().is_eog(token) {
                break;
            }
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

impl Llm for LlamaBackend {
    fn generate(
        &mut self,
        conversation: &Conversation,
        on_token: &mut dyn FnMut(String),
    ) -> Result<String> {
        self.complete(conversation, on_token)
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
