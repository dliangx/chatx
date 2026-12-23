fn main() {
    let home = std::env::var("HOME").unwrap_or_default();
    let model = std::env::args().nth(1).unwrap_or_else(|| format!("{home}/.chatx/default/models/Qwen3-4B.gguf"));
    let backend = llama_cpp_2::llama_backend::LlamaBackend::init().unwrap();
    let m = llama_cpp_2::model::LlamaModel::load_from_file(
        &backend, std::path::Path::new(&model), &Default::default()).unwrap();
    for text in ["或电阻率，电磁波", "电阻率", "电导率或电阻率"] {
        let toks = m.vocab().tokenize(text.as_bytes(), false, false);
        let pieces: Vec<String> = toks.iter().map(|t| {
            let b = m.vocab().token_to_piece(*t, true, None);
            String::from_utf8_lossy(&b).to_string()
        }).collect();
        println!("{text:?} -> {} tokens: {:?}", toks.len(), pieces);
    }
}
