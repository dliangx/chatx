//! LLM generation-speed benchmark — mimics the chat app's usage pattern:
//! consecutive turns on one conversation (incremental KV path), with
//! optional idle sleeps between rounds to expose DVFS / memory-eviction
//! effects ("slow after a long idle period").
//!
//! usage: cargo run --release -p chatx-agent --features llama --example bench -- \
//!     [model.gguf] [rounds] [idle_seconds]

use chatx_agent::llama::LlamaBackend;
use chatx_agent::{Conversation, Llm};
use std::path::Path;
use std::time::{Duration, Instant};

fn main() {
    tracing_subscriber::fmt().with_max_level(tracing::Level::WARN).init();
    let home = std::env::var("HOME").unwrap_or_default();
    let model = std::env::args()
        .nth(1)
        .unwrap_or_else(|| format!("{home}/.chatx/default/models/Qwen3-4B.gguf"));
    let rounds: u32 = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let idle_s: u64 = std::env::args()
        .nth(3)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let t0 = Instant::now();
    let mut be = LlamaBackend::load_default(Path::new(&model)).expect("model load failed");
    println!("model load: {:.2}s", t0.elapsed().as_secs_f64());

    let prompt = "请尽可能详细地 introductory 地球物理学的所有主要分支,每个分支给出原理、方法和应用";
    let mut conv = Conversation::new("You are ChatX's built-in assistant. Be concise and helpful.");

    for i in 0..rounds {
        if idle_s > 0 && i > 0 {
            println!("--- idle {idle_s}s ---");
            std::thread::sleep(Duration::from_secs(idle_s));
        }
        conv.user(prompt);
        let t0 = Instant::now();
        let mut first_piece: Option<f64> = None;
        let mut pieces = 0u32;
        // dump divergence info via the backend's own logging — instead, we
        // snapshot consumed before generate by wrapping... simplest: rely on the
        // rebuild warning + add a token-dump example below.
        let out = be
            .generate(&conv, &mut |_p| {
                pieces += 1;
                if first_piece.is_none() {
                    first_piece = Some(t0.elapsed().as_secs_f64());
                }
            })
            .expect("generate failed");
        let dt = t0.elapsed().as_secs_f64();
        conv.assistant(&out);
        let chars = out.chars().count();
        // rough token estimate for mixed CJK/latin (~1.6 chars/token)
        let est_toks = chars as f64 / 1.6;
        println!(
            "round {i}: total {dt:.1}s | first-piece {:.1}s | {chars} chars ~{est_toks:.0} tok | ~{:.1} tok/s(est) | {pieces} pieces",
            first_piece.unwrap_or(0.0),
            est_toks / dt.max(1e-9),
        );
    }
}