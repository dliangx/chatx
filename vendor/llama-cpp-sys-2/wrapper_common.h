#pragma once

#include "llama.cpp/include/llama.h"

#include <stdbool.h>
#include <stddef.h>

// chatx: bridge to llama.cpp's libcommon "tts" chat-template machinery.
//
// The Kokoro TTS model speaks PHONEMES: its GGUF embeds a "tts" chat template
// (written at conversion time, when misaki/nltk were available) that turns
// English text into the model's phoneme notation, using dictionaries stored in
// the GGUF (tokenizer.tts_dicts) plus an optional letter-to-sound callback for
// out-of-vocabulary words. Rendering that template requires libcommon's jinja
// engine + custom builtins (tts_dict/tts_norm_scan/...), which are C++-only.
// These extern "C" wrappers expose just what the Rust TTS backend needs.

#ifdef __cplusplus
extern "C" {
#endif

/// Load the model's chat templates (default + named variants like "tts").
/// Returns an opaque handle, or NULL on failure / when the model has none.
/// Free with `llama_rs_tts_templates_free`.
void * llama_rs_tts_templates_init(const struct llama_model * model);

/// Free a handle from `llama_rs_tts_templates_init`.
void llama_rs_tts_templates_free(void * tmpls);

/// Render the model's "tts" chat template: `text` -> the prompt the TTS model
/// consumes (phonemes for Kokoro). Returns a malloc'd NUL-terminated string
/// (free with `llama_rs_tts_string_free`), or NULL when the model has no "tts"
/// template / rendering fails (the caller then falls back to raw text).
///
/// `language` / `voice` are optional (NULL = model default). `g2p_cb` is the
/// letter-to-sound callback for words missing from the template's dictionary
/// (the template's `tts_g2p()`): it receives a word and a buffer, fills the
/// buffer with the pronunciation (NUL-terminated) and returns the byte count
/// written (0 = none, -1 = buffer too small). Buffer-filling contract — no
/// ownership crosses the boundary.
char * llama_rs_tts_get_prompt(
        void * tmpls,
        const char * text,
        const char * language,
        const char * voice,
        int (*g2p_cb)(const char * word, void * user_data, char * buf, int buf_size),
        void * user_data);

/// Free a string returned by `llama_rs_tts_get_prompt`.
void llama_rs_tts_string_free(char * s);

#ifdef __cplusplus
}
#endif
