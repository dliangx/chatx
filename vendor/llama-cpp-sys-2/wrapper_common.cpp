// chatx: C bridge to llama.cpp's libcommon "tts" chat-template machinery.
//
// Compiled only when the sys crate's `common` feature is on (build.rs sets
// LLAMA_BUILD_COMMON=ON, which builds libcommon: chat.cpp + chat-tts-norm.cpp
// + the jinja engine). The Kokoro TTS model speaks PHONEMES: its GGUF embeds a
// "tts" chat template that turns English text into the model's phoneme
// notation via dictionaries stored in the GGUF (tokenizer.tts_dicts) plus an
// optional letter-to-sound callback. Rendering that template needs libcommon's
// C++ jinja engine + custom builtins (tts_dict/tts_norm_scan/...) — this file
// exposes just what the Rust TTS backend needs, as plain C.
//
// NOTE: the upstream wrapper_common.cpp (llama-cpp-rs) wrapped
// common_fit_params / common_speculative_* / json-schema-to-grammar for the
// `common` feature of the safe wrapper. chatx never enables that (its
// signatures drift with llama.cpp's volatile common API), so those wrappers are
// dropped here — only the TTS bridge remains.

#include "wrapper_common.h"

#include <cstdlib>
#include <cstring>
#include <string>

#include "llama.cpp/common/chat.h"           // common/chat.h — templates init/free + get_tts_prompt
#include "llama.cpp/common/chat-tts-norm.h" // common_tts_g2p
#include "llama.cpp/include/llama.h"

extern "C" {

void * llama_rs_tts_templates_init(const struct llama_model * model) {
    if (!model) {
        return nullptr;
    }
    try {
        // "" = use the model's own templates (default + named "tts").
        auto ptr = common_chat_templates_init(model, "");
        return ptr.release();
    } catch (...) {
        return nullptr;
    }
}

void llama_rs_tts_templates_free(void * tmpls) {
    if (!tmpls) {
        return;
    }
    try {
        common_chat_templates_free(static_cast<common_chat_templates *>(tmpls));
    } catch (...) {
    }
}

char * llama_rs_tts_get_prompt(
        void * tmpls,
        const char * text,
        const char * language,
        const char * voice,
        int (*g2p_cb)(const char * word, void * user_data, char * buf, int buf_size),
        void * user_data) {
    if (!tmpls || !text) {
        return nullptr;
    }

    common_tts_g2p g2p = nullptr;
    if (g2p_cb) {
        g2p = [g2p_cb, user_data](const std::string & word) -> std::string {
            // Buffer-filling contract: the callback fills `buf` and returns the
            // byte count written (0 = none, -1 = too small). No ownership
            // crosses the boundary.
            char buf[1024];
            int n = g2p_cb(word.c_str(), user_data, buf, (int) sizeof(buf));
            if (n > 0) {
                return std::string(buf, (size_t) n);
            }
            return std::string();
        };
    }

    try {
        std::string prompt = common_chat_get_tts_prompt(
                static_cast<common_chat_templates *>(tmpls),
                std::string(text),
                language ? std::string(language) : std::string(),
                voice ? std::string(voice) : std::string(),
                g2p);
        if (prompt.empty()) {
            return nullptr;
        }
        char * out = static_cast<char *>(malloc(prompt.size() + 1));
        if (!out) {
            return nullptr;
        }
        memcpy(out, prompt.data(), prompt.size() + 1);
        return out;
    } catch (...) {
        return nullptr;
    }
}

void llama_rs_tts_string_free(char * s) {
    free(s);
}

} // extern "C"
