fn main() {
    // `EmbedForSoftwareRenderer` pre-renders fonts (and images) to pixel data
    // at compile time. The software renderer inside the wasm sandbox has no
    // system font enumeration and no browser image decoding on wasip1, so the
    // pre-embedded glyphs are the only reliable text source there.
    let config = slint_build::CompilerConfiguration::new()
        .embed_resources(slint_build::EmbedResourcesKind::EmbedForSoftwareRenderer);
    slint_build::compile_with_config("ui.slint", config).expect("compile ui.slint");
}
