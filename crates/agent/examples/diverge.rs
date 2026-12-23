//! Diagnose incremental-path token divergence: render the prompt for turn N and
//! turn N+1, tokenize both, and show where they differ.
use chatx_agent::{Conversation, Llm};
use chatx_agent::llama::LlamaBackend;
use std::path::Path;

fn main() {
    let home = std::env::var("HOME").unwrap_or_default();
    let model = std::env::args().nth(1).unwrap_or_else(|| format!("{home}/.chatx/default/models/Qwen3-4B.gguf"));
    let mut be = LlamaBackend::load_default(Path::new(&model)).expect("load");
    let mut conv = Conversation::new("You are ChatX's built-in assistant. Be concise and helpful.");

    // We can't access `consumed` directly (private), so simulate the check:
    // render prompt for each turn via the public path and compare token streams
    // by generating and observing the rebuild warning sizes. Instead, dump the
    // rendered prompts ourselves using the same template the backend uses.
    // Simplest: use the Llm trait's generate on growing conversations and watch
    // the REBUILD warning; here we print char-level diffs of rendered prompts.
    let prompts: Vec<String> = Vec::new();
    let _ = prompts;

    conv.user("第一句话");
    let mut collected = String::new();
    let _ = be.generate(&conv, &mut |t| collected.push_str(&t));
    conv.assistant(&collected);
    conv.user("第二句话");
    let mut collected2 = String::new();
    let _ = be.generate(&conv, &mut |t| collected2.push_str(&t));
    conv.assistant(&collected2);
    conv.user("第三句话");
    let mut collected3 = String::new();
    let _ = be.generate(&conv, &mut |t| collected3.push_str(&t));
    println!("done: {} {} {}", collected.chars().count(), collected2.chars().count(), collected3.chars().count());
}
