//! Count the tokens a GGUF's tokenizer assigns to a text file (diagnostic).
//! usage: cargo run -p chatx-agent --features llama --example tokcount -- <model.gguf> <text-file>
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: tokcount <model.gguf> <text-file>");
        std::process::exit(2);
    }
    let backend = llama_cpp_2::llama_backend::LlamaBackend::init().unwrap();
    let model = llama_cpp_2::model::LlamaModel::load_from_file(
        &backend,
        std::path::Path::new(&args[1]),
        &Default::default(),
    )
    .unwrap();
    let text = std::fs::read_to_string(&args[2]).unwrap();
    // Same call the backend uses for prompt budgeting (llama.rs render_messages).
    let tokens = model.vocab().tokenize(text.as_bytes(), true, true);
    println!("{} tokens ({} chars)", tokens.len(), text.chars().count());
}