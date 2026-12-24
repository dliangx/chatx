//! Formula rendering for the AI assistant: LaTeX math → Typst → PNG pixels.
//!
//! The assistant UI is plain-text Slint bubbles, so `$...$` / `$$...$$`
//! sources would show as raw LaTeX. A reply's math segments are typeset
//! through Typst (pure Rust, no browser, no network) and embedded as image
//! rows between the plain-text rows — only the math becomes pixels, the
//! surrounding text stays selectable text:
//!
//!   message text ──split_message──▶ Text / Math segments
//!   math segments ──latex_to_typst_math──▶ typst math source
//!   text segments  ──escape + hard breaks──▶ typst markup
//!   typst ──▶ SVG (glyphs outlined) ──resvg──▶ RGBA ──▶ slint::Image
//!
//! Rendering runs on a background thread (the Typst compile is CPU-heavy and
//! must not stall the UI); only the final `slint::Image` is built on the UI
//! thread. Anything that fails to convert/compile falls back to the raw source
//! text (graceful degradation — the message is never lost).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use typst::foundations::{Dict, IntoValue};
use typst::layout::Abs;
use typst_as_lib::TypstEngine;
use typst_as_lib::typst_kit_options::TypstKitFontOptions;
use typst_layout::PagedDocument;

/// The math font (New Computer Modern Math — Greek, math italics, operators).
/// CJK text uses the system fonts discovered via `typst-kit-fonts`.
static NCM_MATH: &[u8] = include_bytes!("../fonts/NewCMMath-Regular.otf");

static TEMPLATE: &str = r#"
#import sys: inputs
#set page(width: 520pt, height: auto, margin: 4pt, fill: none)
#set text(font: ("PingFang SC", "Hiragino Sans GB", "Heiti SC", "Songti SC", "Microsoft YaHei", "SimSun", "Noto Sans CJK SC", "WenQuanYi Zen Hei"), size: 13pt, fill: rgb(inputs.color))
#eval(inputs.body, mode: "markup")
"#;

/// Effective dark-mode flag, mirrored from the theme (lib.rs apply_theme_mode)
/// so formula ink matches the bubble text color.
static DARK: AtomicBool = AtomicBool::new(false);

pub fn set_dark(dark: bool) {
    DARK.store(dark, Ordering::Relaxed);
}

/// Formula/text ink color for the current theme (mirrors theme.slint fg).
fn fg_color() -> (u8, u8, u8) {
    if DARK.load(Ordering::Relaxed) {
        (0xE8, 0xEA, 0xED) // #e8eaed
    } else {
        (0x33, 0x33, 0x33) // #333333
    }
}

// ── engine ──────────────────────────────────────────────────────────────────

/// The shared Typst engine, built once on first use. Math rendering runs on
/// several background threads (one per formula line — see `render_last_math_row`
/// in ai.rs); `TypstEngine::compile_with_input` takes `&self` and every
/// compile builds its own `TypstWorld` from the engine's immutable state
/// (the injected library is cloned per call), so a single engine is shared
/// safely across threads — `OnceLock` guarantees it is `Send + Sync` by
/// construction (the static would not compile otherwise).
static ENGINE: OnceLock<TypstEngine<typst_as_lib::TypstTemplateMainFile>> = OnceLock::new();

/// The shared engine, initialised on first use.
fn engine() -> &'static TypstEngine<typst_as_lib::TypstTemplateMainFile> {
    ENGINE.get_or_init(|| {
        TypstEngine::builder()
            .main_file(TEMPLATE)
            .fonts([NCM_MATH])
            .search_fonts_with(TypstKitFontOptions::default())
            .build()
    })
}

// ── public entry points ─────────────────────────────────────────────────────

/// Does this assistant reply contain math worth typesetting?
pub fn has_math(text: &str) -> bool {
    text.contains('$')
}

/// One display line of a message, at **line granularity**: a line that
/// contains math becomes a single unit (text + formula rendered together as
/// one image — never split apart), while pure-text lines stay text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineUnit {
    /// Pure text (possibly several consecutive lines joined with `\n`).
    Text(String),
    /// Math-bearing line(s): the raw source including `$` delimiters,
    /// rendered whole as one image.
    Math(String),
}

/// Split a message into line units. A line "has math" when it contains a
/// complete `$...$` / `$$...$$` pair, or opens a multi-line `$$` block
/// (block lines are accumulated until closed). Consecutive pure-text lines
/// are joined into one [`LineUnit::Text`].
pub fn split_lines(text: &str) -> Vec<LineUnit> {
    let mut units: Vec<LineUnit> = Vec::new();
    let mut text_buf: Vec<String> = Vec::new();
    let mut block: Option<String> = None;

    for line in text.split('\n') {
        // Inside a multi-line $$ block: accumulate until a line closes it.
        if let Some(mut acc) = block.take() {
            acc.push(' ');
            acc.push_str(line.trim());
            if line.contains("$$") {
                flush_text(&mut text_buf, &mut units);
                // Normalize: join the block's lines into ONE line so a
                // multi-line `$$ ... $$` renders identically to a single-line
                // one (newlines inside the math changed Typst's layout).
                units.push(LineUnit::Math(normalize_block(&acc)));
            } else {
                block = Some(acc);
            }
            continue;
        }

        match classify_line(line) {
            Class::Plain => text_buf.push(line.to_string()),
            Class::Math => {
                flush_text(&mut text_buf, &mut units);
                units.push(LineUnit::Math(line.to_string()));
            }
            Class::BlockOpen => {
                flush_text(&mut text_buf, &mut units);
                block = Some(line.to_string());
            }
        }
    }
    // Unterminated block at EOF / trailing text.
    if let Some(acc) = block {
        flush_text(&mut text_buf, &mut units);
        units.push(LineUnit::Math(acc));
    }
    flush_text(&mut text_buf, &mut units);
    units
}

/// Collapse a multi-line `$$ ... $$` block's source into ONE line: every
/// whitespace run becomes a single space. Multi-line blocks must render
/// identically to single-line ones — the raw newlines changed Typst's
/// layout (taller image), which is exactly the "some $$ blocks don't
/// render" pattern users reported.
fn normalize_block(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_ws = false;
    for c in s.chars() {
        if c.is_whitespace() {
            in_ws = true;
        } else {
            if in_ws && !out.is_empty() {
                out.push(' ');
            }
            in_ws = false;
            out.push(c);
        }
    }
    out
}

/// Join the pending pure-text lines into one unit. Blank-only buffers are
/// dropped (the row gap separates rows anyway); edge newlines are trimmed so
/// a text unit next to a formula line doesn't open with a blank line.
fn flush_text(buf: &mut Vec<String>, units: &mut Vec<LineUnit>) {
    if buf.is_empty() {
        return;
    }
    let joined = buf.join("\n");
    buf.clear();
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        return;
    }
    units.push(LineUnit::Text(trimmed.to_string()));
}

/// Per-line math classification for [`split_lines`].
enum Class {
    /// No math: pure text.
    Plain,
    /// Contains a complete math span (closed within the line).
    Math,
    /// Opens a multi-line `$$` block (unclosed on this line).
    BlockOpen,
}

/// Classify one line: does it carry math (a complete `$...$` / `$$...$$`
/// span), open a multi-line block, or is it plain text?
fn classify_line(line: &str) -> Class {
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0usize;
    let mut has_math = false;
    while i < chars.len() {
        if chars[i] != '$' {
            i += 1;
            continue;
        }
        let block = i + 1 < chars.len() && chars[i + 1] == '$';
        let delim = if block { 2 } else { 1 };
        // find the closing delimiter on this line
        let mut j = i + delim;
        let mut close: Option<usize> = None;
        while j < chars.len() {
            if chars[j] == '$' {
                close = Some(j);
                break;
            }
            j += 1;
        }
        match close {
            Some(end) => {
                has_math = true;
                i = end + 1;
                // skip a closing $$ pair's second $
                if block && i < chars.len() && chars[i] == '$' {
                    i += 1;
                }
            }
            None => {
                if block {
                    // `$$` opener with no closer on this line → block mode
                    return Class::BlockOpen;
                }
                // stray/unpaired `$`: literal text
                i += 1;
            }
        }
    }
    if has_math { Class::Math } else { Class::Plain }
}

/// One piece of a message split at math boundaries.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    /// Plain text (no math delimiters).
    Text(String),
    /// Math source between `$` delimiters (delimiters not included).
    /// `block` = `$$...$$` (display) vs `$...$` (inline).
    Math { src: String, block: bool },
}

/// Split a message into text / math segments at `$...$` / `$$...$$`
/// boundaries. Inline math cannot span a newline; a stray/unpaired `$`
/// stays literal text. Adjacent text pieces are merged.
fn split_message(text: &str) -> Vec<Segment> {
    let chars: Vec<char> = text.chars().collect();
    let mut segs: Vec<Segment> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '$' {
            // block $$...$$ (may span lines) or inline $...$
            let block = i + 1 < chars.len() && chars[i + 1] == '$';
            let delim = if block { 2 } else { 1 };
            // find the closing delimiter
            let mut j = i + delim;
            let mut close: Option<usize> = None;
            while j < chars.len() {
                if chars[j] == '$' {
                    close = Some(j);
                    break;
                }
                if !block && chars[j] == '\n' {
                    break; // inline $...$ cannot contain a newline
                }
                j += 1;
            }
            if let Some(end) = close {
                let src: String = chars[i + delim..end].iter().collect();
                segs.push(Segment::Math { src, block });
                i = end + 1;
                // skip a closing $$ pair's second $
                if block && i < chars.len() && chars[i] == '$' {
                    i += 1;
                }
                continue;
            }
            // stray/unpaired `$`: literal text
            push_text(&mut segs, "$");
            i += 1;
            continue;
        }
        // plain text run until the next $ or end
        let start = i;
        while i < chars.len() && chars[i] != '$' {
            i += 1;
        }
        let run: String = chars[start..i].iter().collect();
        push_text(&mut segs, &run);
    }
    segs
}

/// Append a plain-text piece, merging it into the previous text segment.
fn push_text(segs: &mut Vec<Segment>, s: &str) {
    if s.is_empty() {
        return;
    }
    match segs.last_mut() {
        Some(Segment::Text(t)) => t.push_str(s),
        _ => segs.push(Segment::Text(s.to_string())),
    }
}

/// Rendered math image: straight-alpha RGBA pixels plus the buffer and
/// logical display dimensions.
#[derive(Debug, Clone)]
pub struct RenderedMath {
    /// Straight-alpha RGBA pixels, `buf_w × buf_h × 4` bytes.
    pub rgba: Vec<u8>,
    /// Pixel-buffer dimensions (device px — what `rgba` holds).
    pub buf_w: u32,
    pub buf_h: u32,
    /// Logical display dimensions (px) — what the UI lays out at. The
    /// buffer is `scale`× larger, so a scale×-sharp display shows it 1:1.
    pub logical_w: u32,
    pub logical_h: u32,
}

/// Render one whole line (text + math mixed, raw `$`-delimited source) to
/// tight-cropped, straight-alpha RGBA pixels. The line goes through
/// [`message_to_typst`] (text escaped, math converted), so text and formula
/// on the same line render together as ONE image — never split apart.
///
/// Runs anywhere (it only touches the mutex-guarded engine + pure-Rust
/// typst/resvg); the caller wraps the bytes into a `slint::Image` on the UI
/// thread. `None` on any failure — the caller falls back to the raw source.
pub fn render_line_pixels(line: &str, scale: f32) -> Option<RenderedMath> {
    render_line_pixels_with_color(line, scale, None)
}

/// Like [`render_line_pixels`], but renders the formula ink in an explicit
/// RGB color instead of the theme foreground — used for the user's own
/// bubbles (brand-purple background → white ink, matching the bubble text).
/// `None` = theme fg color.
pub fn render_line_pixels_with_color(
    line: &str,
    scale: f32,
    color: Option<(u8, u8, u8)>,
) -> Option<RenderedMath> {
    compile_to_pixels(&message_to_typst(line), scale, color)
}

/// Compile typst markup source → tight-cropped, straight-alpha RGBA pixels
/// (see [`RenderedMath`]). `None` when the source fails to compile or has
/// no ink.
fn compile_to_pixels(
    source: &str,
    scale: f32,
    color: Option<(u8, u8, u8)>,
) -> Option<RenderedMath> {
    let (r, g, b) = color.unwrap_or_else(fg_color);
    let mut inputs = Dict::new();
    inputs.insert("body".into(), source.into_value());
    inputs.insert(
        "color".into(),
        format!("#{:02x}{:02x}{:02x}", r, g, b).into_value(),
    );
    let doc: PagedDocument = engine().compile_with_input(inputs).output.ok()?;
    let svg = typst_svg::svg_merged(
        &doc,
        &typst_svg::SvgOptions {
            render_bleed: false,
            pretty: false,
        },
        Abs::zero(),
    );
    let tree = resvg::usvg::Tree::from_str(
        &svg,
        &resvg::usvg::Options::default(),
        &resvg::usvg::Resolvers::default(),
    )
    .ok()?;
    let sz = tree.size();
    let scale = scale.max(1.0);
    let bw = ((sz.width() * scale).ceil() as u32).max(1);
    let bh = ((sz.height() * scale).ceil() as u32).max(1);
    let mut pixmap = resvg::tiny_skia::Pixmap::new(bw, bh)?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    // Crop to the ink bounding box (the page template is a fixed 520pt-wide
    // canvas; the image must not carry its whitespace) and convert
    // premultiplied → straight alpha in the same pass.
    let data = pixmap.data();
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (bw, bh, 0u32, 0u32);
    for y in 0..bh {
        for x in 0..bw {
            if data[((y * bw + x) as usize) * 4 + 3] > 0 {
                if x < min_x {
                    min_x = x;
                }
                if x > max_x {
                    max_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }
    if max_x < min_x {
        return None; // no ink at all — treat as a failure
    }
    let cw = max_x - min_x + 1;
    let ch = max_y - min_y + 1;
    let mut rgba = vec![0u8; (cw * ch * 4) as usize];
    for y in 0..ch {
        for x in 0..cw {
            let s = ((min_y + y) * bw + (min_x + x)) as usize * 4;
            let d = (y * cw + x) as usize * 4;
            let a = data[s + 3];
            if a == 0 {
                // transparent: leave zeroed
            } else if a == 255 {
                rgba[d..d + 4].copy_from_slice(&data[s..s + 4]);
            } else {
                let a32 = a as u32;
                rgba[d] = ((data[s] as u32 * 255 / a32).min(255)) as u8;
                rgba[d + 1] = ((data[s + 1] as u32 * 255 / a32).min(255)) as u8;
                rgba[d + 2] = ((data[s + 2] as u32 * 255 / a32).min(255)) as u8;
                rgba[d + 3] = a;
            }
        }
    }
    let lw = ((cw as f32) / scale).ceil().max(1.0) as u32;
    let lh = ((ch as f32) / scale).ceil().max(1.0) as u32;
    Some(RenderedMath {
        rgba,
        buf_w: cw,
        buf_h: ch,
        logical_w: lw,
        logical_h: lh,
    })
}

/// Typeset a whole assistant message into one image.
///
/// `scale` multiplies the rasterized bitmap (2 = retina-sharp). Returns
/// `(image, logical_w, logical_h)` or `None` when anything fails — the
/// caller keeps the plain text row in that case.
pub fn render_message(text: &str, scale: f32) -> Option<(slint::Image, u32, u32)> {
    let m = compile_to_pixels(&message_to_typst(text), scale, None)?;
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(m.buf_w, m.buf_h);
    buf.make_mut_bytes().copy_from_slice(&m.rgba);
    Some((slint::Image::from_rgba8(buf), m.logical_w, m.logical_h))
}

// ── message → typst source ──────────────────────────────────────────────────

/// Convert a whole assistant message (markdown-ish text + `$math$` /
/// `$$math$$`) into one Typst markup source string.
fn message_to_typst(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 64);
    for seg in split_message(text) {
        match seg {
            Segment::Text(run) => out.push_str(&escape_markup(&run)),
            Segment::Math { src, block } => {
                let converted = latex_to_typst_math(&src).unwrap_or_else(|| src.clone());
                if block {
                    out.push_str("\n\n$");
                    out.push_str(&converted);
                    out.push_str("$\n\n");
                } else {
                    out.push('$');
                    out.push_str(&converted);
                    out.push('$');
                }
            }
        }
    }
    out
}

/// Escape typst markup specials in a plain-text run, preserving line
/// structure: single newlines become hard breaks (`\` + newline), blank
/// lines stay paragraph separators.
fn escape_markup(run: &str) -> String {
    let mut out = String::with_capacity(run.len() + 16);
    for line in run.split('\n') {
        if !out.is_empty() {
            out.push('\\'); // hard break before the next line
            out.push('\n');
        }
        for c in line.chars() {
            match c {
                '\\' | '*' | '_' | '#' | '@' | '$' | '<' | '>' | '~' | '`' | '[' | ']' => {
                    out.push('\\');
                    out.push(c);
                }
                _ => out.push(c),
            }
        }
    }
    out
}

// ── LaTeX math → Typst math (token scanner) ────────────────────────────────

/// Macros that take an argument and MUST be emitted as `name(arg)` —
/// typst renders `name{arg}` as the literal function name followed by the
/// group (verified: sqrt{2} draws the word "sqrt", sqrt(2) draws √2).
fn is_arg_macro(name: &str) -> bool {
    matches!(
        name,
        "hat"
            | "bar"
            | "vec"
            | "tilde"
            | "overline"
            | "underline"
            | "dot"
            | "ddot"
            | "widehat"
            | "widetilde"
            | "overrightarrow"
            | "mathbf"
            | "boldsymbol"
            | "boldmath"
            | "mathbb"
            | "mathcal"
            | "mathfrak"
            | "sqrt"
            | "ln"
            | "log"
            | "sin"
            | "cos"
            | "tan"
            | "cot"
            | "sec"
            | "csc"
            | "exp"
            | "max"
            | "min"
            | "det"
            | "gcd"
    )
}

/// Known LaTeX macro (name without backslash) -> Typst math source fragment.
fn macro_map(name: &str) -> Option<&'static str> {
    Some(match name {
        // Greek lowercase
        "alpha" => "alpha",
        "beta" => "beta",
        "gamma" => "gamma",
        "delta" => "delta",
        "epsilon" => "epsilon",
        "varepsilon" => "epsilon",
        "zeta" => "zeta",
        "eta" => "eta",
        "theta" => "theta",
        "vartheta" => "theta",
        "iota" => "iota",
        "kappa" => "kappa",
        "lambda" => "lambda",
        "mu" => "mu",
        "nu" => "nu",
        "xi" => "xi",
        "pi" => "pi",
        "varpi" => "pi",
        "rho" => "rho",
        "varrho" => "rho",
        "sigma" => "sigma",
        "varsigma" => "sigma",
        "tau" => "tau",
        "upsilon" => "upsilon",
        "phi" => "phi",
        "varphi" => "phi",
        "chi" => "chi",
        "psi" => "psi",
        "omega" => "omega",
        // Greek uppercase
        "Gamma" => "Gamma",
        "Delta" => "Delta",
        "Theta" => "Theta",
        "Lambda" => "Lambda",
        "Xi" => "Xi",
        "Pi" => "Pi",
        "Sigma" => "Sigma",
        "Phi" => "Phi",
        "Psi" => "Psi",
        "Omega" => "Omega",
        // Relations & binaries
        "cdot" => "dot",
        "times" => "times",
        "div" => "divide",
        "geq" => ">=",
        "ge" => ">=",
        "leq" => "<=",
        "le" => "<=",
        "neq" => "!=",
        "ne" => "!=",
        "approx" => "approx",
        "equiv" => "equiv",
        "propto" => "prop",
        "ll" => "ll",
        "gg" => "gg",
        // Sets & logic
        "in" => "in",
        "subset" => "subset",
        "supset" => "supset",
        "subseteq" => "subset",
        "supseteq" => "supset",
        "cup" => "cup",
        "cap" => "cap",
        "emptyset" => "emptyset",
        "varnothing" => "emptyset",
        "forall" => "forall",
        "exists" => "exists",
        // Analysis
        "partial" => "partial",
        "nabla" => "nabla",
        "infty" => "infinity",
        "int" => "integral",
        "sum" => "sum",
        "prod" => "prod",
        "lim" => "lim",
        "log" => "log",
        "ln" => "ln",
        "exp" => "exp",
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "cot" => "cot",
        "sec" => "sec",
        "csc" => "csc",
        "max" => "max",
        "min" => "min",
        "det" => "det",
        "gcd" => "gcd",
        // Accents & decorations
        "hat" => "hat",
        "bar" => "bar",
        "vec" => "vec",
        "tilde" => "tilde",
        "overline" => "overline",
        "underline" => "underline",
        "widehat" => "hat",
        "widetilde" => "tilde",
        "overrightarrow" => "vec",
        "mathbf" => "bold",
        "boldsymbol" => "bold",
        "boldmath" => "bold",
        "mathbb" => "bb",
        "mathcal" => "cal",
        "mathfrak" => "frak",
        // Misc symbols
        "hbar" => "ℏ",
        "ell" => "ell",
        "Re" => "Re",
        "Im" => "Im",
        "aleph" => "aleph",
        "angle" => "angle",
        "triangle" => "triangle",
        "bullet" => "bullet",
        "circ" => "circ",
        "prime" => "'",
        // Bra-ket / arrows / relations without a typst name -> unicode
        "langle" => "⟨",
        "rangle" => "⟩",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "rightarrow" => "→",
        "leftarrow" => "←",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        _ => return None,
    })
}

/// Convert a LaTeX math source string into Typst math source.
///
/// Returns `None` when the source uses constructs this converter refuses
/// (environments like `\begin{matrix}`) so the caller can fall back to
/// displaying the raw text.
pub fn latex_to_typst_math(src: &str) -> Option<String> {
    let chars: Vec<char> = src.chars().collect();
    convert_seq(&chars)
}

/// Convert a sequence of latex chars to typst math source.
fn convert_seq(chars: &[char]) -> Option<String> {
    let mut out = String::with_capacity(chars.len() + 16);
    let mut i = 0usize;
    // Push an identifier fragment, inserting a separating space when it would
    // otherwise fuse with a preceding identifier char (typst fuses adjacent
    // letters into ONE variable name: `i` + `ℏ` must not become `iℏ`).
    macro_rules! push_ident {
        ($s:expr) => {{
            let s: &str = $s;
            if s.starts_with(|c: char| c.is_alphabetic())
                && out.chars().last().is_some_and(|c| c.is_alphabetic())
            {
                out.push(' ');
            }
            out.push_str(s);
        }};
    }
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            let mut j = i + 1;
            if j >= chars.len() {
                return None;
            }
            if !chars[j].is_ascii_alphabetic() {
                // symbol command: \, \; \! (spacing, drop), \% \$ \& (escape)
                let sym = chars[j];
                match sym {
                    ',' | ';' | ':' | '!' => {
                        i = j + 1;
                        continue;
                    }
                    ' ' => {
                        out.push(' ');
                        i = j + 1;
                        continue;
                    }
                    '%' | '$' | '&' => {
                        out.push('\\');
                        out.push(sym);
                        i = j + 1;
                        continue;
                    }
                    '#' | '_' => {
                        out.push(sym);
                        i = j + 1;
                        continue;
                    }
                    '{' | '}' => {
                        out.push('\\');
                        out.push(sym);
                        i = j + 1;
                        continue;
                    }
                    _ => {
                        i = j;
                        continue;
                    }
                }
            }
            let start = j;
            while j < chars.len() && chars[j].is_ascii_alphabetic() {
                j += 1;
            }
            let name: String = chars[start..j].iter().collect();
            match name.as_str() {
                "frac" | "dfrac" | "tfrac" | "cfrac" => {
                    let mut args: Vec<String> = Vec::new();
                    let mut k = j;
                    for _ in 0..2 {
                        while k < chars.len() && chars[k] == ' ' {
                            k += 1;
                        }
                        if k < chars.len() && chars[k] == '{' {
                            let (frag, next) = parse_group(chars, k)?;
                            args.push(frag);
                            k = next;
                        } else if k < chars.len() && chars[k].is_ascii_alphabetic() {
                            let s = k;
                            while k < chars.len() && chars[k].is_ascii_alphabetic() {
                                k += 1;
                            }
                            args.push(chars[s..k].iter().collect());
                        } else {
                            return None;
                        }
                    }
                    out.push('(');
                    out.push_str(&args[0]);
                    out.push_str(")/(");
                    out.push_str(&args[1]);
                    out.push(')');
                    i = k;
                    continue;
                }
                "text" | "textrm" | "mathrm" | "mbox" | "operatorname" | "textbf" | "textit"
                | "textstyle" => {
                    let mut k = j;
                    while k < chars.len() && chars[k] == ' ' {
                        k += 1;
                    }
                    if k < chars.len() && chars[k] == '{' {
                        let (raw, next) = parse_group_raw(chars, k);
                        out.push('"');
                        out.push_str(&raw.replace('"', "\\\""));
                        out.push('"');
                        i = next;
                        continue;
                    } else {
                        return None;
                    }
                }
                "left" | "right" => {
                    i = j;
                    continue;
                }
                "begin" | "end" => return None, // environments: refuse
                _ => {
                    if let Some(t) = macro_map(&name) {
                        if is_arg_macro(&name) {
                            // function-like macro: emit `name(arg)` — the
                            // `{arg}` form renders as literal text in typst
                            let mut k = j;
                            while k < chars.len() && chars[k] == ' ' {
                                k += 1;
                            }
                            if k < chars.len() && chars[k] == '{' {
                                let (arg, next) = parse_group(chars, k)?;
                                push_ident!(t);
                                out.push('(');
                                out.push_str(&arg);
                                out.push(')');
                                i = next;
                                continue;
                            }
                        }
                        push_ident!(t);
                    } else {
                        // unknown macro: strip the backslash; space out a
                        // multi-char latin run (LaTeX product semantics)
                        let run: Vec<char> = name.chars().collect();
                        if run.len() > 1 && run.iter().all(|c| c.is_ascii_alphabetic()) {
                            let spaced: String = run
                                .iter()
                                .enumerate()
                                .map(|(k, c)| {
                                    if k > 0 {
                                        format!(" {c}")
                                    } else {
                                        format!("{c}")
                                    }
                                })
                                .collect();
                            push_ident!(&spaced);
                        } else {
                            push_ident!(&name);
                        }
                    }
                    i = j;
                    continue;
                }
            }
        } else if c == '{' || c == '}' {
            out.push(c);
            i += 1;
        } else if c.is_ascii_alphabetic() {
            // bare latin run: space out multi-char runs (LaTeX semantics:
            // product of the single-letter variables)
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            let run: Vec<char> = chars[start..i].iter().copied().collect();
            if run.len() > 1 {
                let spaced: String = run
                    .iter()
                    .enumerate()
                    .map(|(k, c)| {
                        if k > 0 {
                            format!(" {c}")
                        } else {
                            format!("{c}")
                        }
                    })
                    .collect();
                push_ident!(&spaced);
            } else {
                let single: String = run.iter().collect();
                push_ident!(&single);
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    Some(out)
}

/// Parse a `{...}` group starting at `chars[start] == '{'`, converting the
/// inner content recursively. Returns (converted inner, index after '}').
fn parse_group(chars: &[char], start: usize) -> Option<(String, usize)> {
    let (raw, next) = parse_group_raw(chars, start);
    let converted = convert_seq(&raw.chars().collect::<Vec<_>>())?;
    Some((converted, next))
}

/// Parse a `{...}` group, returning the RAW inner content (for \text{}).
fn parse_group_raw(chars: &[char], start: usize) -> (String, usize) {
    let mut i = start + 1;
    let mut depth = 1usize;
    let mut buf = String::new();
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' {
            buf.push('\\');
            i += 1;
            if i < chars.len() {
                buf.push(chars[i]);
                i += 1;
            }
            continue;
        }
        if c == '{' {
            depth += 1;
        }
        if c == '}' {
            depth -= 1;
            if depth == 0 {
                i += 1;
                break;
            }
        }
        buf.push(c);
        i += 1;
    }
    (buf, i)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnose_user_schrodinger_formula() {
        // The exact formula the user reported as "not rendered" — a
        // multi-line $$ block. Find out WHICH stage fails.
        let src = "i\\hbar \\frac{\\partial \\psi(\\mathbf{r}, t)}{\\partial t} = \\left( -\\frac{\\hbar^2}{2m} \\nabla^2 + V(\\mathbf{r}) \\right) \\psi(\\mathbf{r}, t)";
        // Stage 1: LaTeX -> Typst conversion
        let converted = latex_to_typst_math(src);
        eprintln!(
            "stage1 convert: {:?}",
            converted.as_deref().unwrap_or("<None>")
        );
        // Stage 2: the full multi-line block line
        let line = format!("$$\n{}\n$$", src);
        let units = split_lines(&line);
        eprintln!("stage2 split_lines: {} units", units.len());
        for u in &units {
            eprintln!("  unit: {:?}", u);
        }
        // Stage 3: render
        let m = render_line_pixels(&line, 2.0);
        match &m {
            Some(m) => eprintln!("stage3 render: {}x{} logical", m.logical_w, m.logical_h),
            None => eprintln!("stage3 render: FAILED"),
        }
        assert!(m.is_some(), "user's Schrödinger formula failed to render");
    }

    #[test]
    fn diagnose_hat_formula() {
        // The formula the user reported as "not rendered" (2026-12-24):
        // a multi-line $$ block containing \hat{H}.
        let src = "i\\hbar \\frac{\\partial \\psi(x,t)}{\\partial t} = \\hat{H} \\psi(x,t)";
        let converted = latex_to_typst_math(src);
        eprintln!(
            "stage1 convert: {:?}",
            converted.as_deref().unwrap_or("<None>")
        );
        let line = format!("$$\n{}\n$$", src);
        let units = split_lines(&line);
        eprintln!("stage2 split_lines: {} units", units.len());
        for u in &units {
            eprintln!("  unit: {:?}", u);
        }
        let m = render_line_pixels(&line, 2.0);
        match &m {
            Some(m) => eprintln!("stage3 render: {}x{} logical", m.logical_w, m.logical_h),
            None => eprintln!("stage3 render: FAILED"),
        }
        assert!(m.is_some(), "user's hat formula failed to render");
    }

    #[test]
    fn diagnose_ascii_render() {
        // Compare: the same formula as a 3-line $$ block vs single-line.
        let formulas = [
            "i\\hbar \\frac{\\partial \\psi}{\\partial t} = \\hat{H} \\psi",
            "\\psi(\\mathbf{r}) = \\phi(\\mathbf{r}) e^{-iEt/\\hbar}",
            "\\hat{H} \\psi(x) = E \\psi(x)",
        ];
        for (i, f) in formulas.iter().enumerate() {
            let converted = latex_to_typst_math(f);
            eprintln!(
                "--- formula {i} converted: {:?}",
                converted.as_deref().unwrap_or("<None>")
            );
            // (a) single-line inline form — RAW latex through the full
            // pipeline (same single conversion as the block path)
            let single = format!("${}$", f);
            eprintln!("    single body: {:?}", message_to_typst(&single));
            match render_line_pixels(&single, 1.0) {
                Some(m) => eprintln!("    single-line: {}x{}", m.logical_w, m.logical_h),
                None => eprintln!("    single-line: FAILED"),
            }
            // (b) 3-line $$ block form (what split_lines produces)
            let block = format!("$$\n{}\n$$", f);
            eprintln!("    block body:   {:?}", message_to_typst(&block));
            match render_line_pixels(&block, 1.0) {
                Some(m) => eprintln!("    3-line block: {}x{}", m.logical_w, m.logical_h),
                None => eprintln!("    3-line block: FAILED"),
            }
            // (c) the block form with newlines normalized to spaces
            let flat = format!("$$ {} $$", f);
            match render_line_pixels(&flat, 1.0) {
                Some(m) => eprintln!("    flat block:   {}x{}", m.logical_w, m.logical_h),
                None => eprintln!("    flat block:   FAILED"),
            }
            if i == 0 {
                // ASCII-art the single-line and block forms of formula 0.
                for (label, src) in [
                    ("single", format!("${}$", f)),
                    ("block", format!("$$\n{}\n$$", f)),
                ] {
                    if let Some(m) = render_line_pixels(&src, 1.0) {
                        let (bw, bh) = (m.buf_w as usize, m.buf_h as usize);
                        eprintln!("    --- {} ({}x{}) ---", label, bw, bh);
                        for by in (0..bh).step_by(3) {
                            let mut row = String::new();
                            for bx in (0..bw).step_by(3) {
                                let mut ink = false;
                                for y in by..(by + 3).min(bh) {
                                    for x in bx..(bx + 3).min(bw) {
                                        if m.rgba[(y * bw + x) * 4 + 3] > 0 {
                                            ink = true;
                                        }
                                    }
                                }
                                row.push(if ink { '#' } else { '.' });
                            }
                            eprintln!("    {}", row);
                        }
                    }
                }
            }
            let line = format!("$$\n{f}\n$$");
            if let Some(m) = render_line_pixels(&line, 1.0) {
                let total_ink = m.rgba.chunks(4).filter(|px| px[3] > 0).count();
                eprintln!(
                    "    pixels: {}x{} rgba_len={} (expect {}) total_ink={}",
                    m.logical_w,
                    m.logical_h,
                    m.rgba.len(),
                    m.buf_w as usize * m.buf_h as usize * 4,
                    total_ink
                );
                // ASCII art: sample blocks -> any ink shows
                let (bw, bh) = (m.buf_w as usize, m.buf_h as usize);
                for by in (0..bh).step_by(4) {
                    let mut row = String::new();
                    for bx in (0..bw).step_by(3) {
                        let mut ink = 0u32;
                        for y in by..(by + 4).min(bh) {
                            for x in bx..(bx + 3).min(bw) {
                                let idx = (y * bw + x) * 4;
                                if idx + 3 < m.rgba.len() && m.rgba[idx + 3] > 0 {
                                    ink += 1;
                                }
                            }
                        }
                        row.push(if ink > 0 { '#' } else { '.' });
                    }
                    eprintln!("    |{}|", row);
                }
            } else {
                eprintln!("    RENDER FAILED");
            }
        }
    }

    #[test]
    fn diagnose_block_formula_dimensions() {
        // The four $$ blocks from the user's response — render each and print
        // dimensions, to compare against the app's apply-log dimensions.
        let blocks = [
            "i\\hbar \\frac{\\partial \\psi}{\\partial t} = \\hat{H} \\psi",
            "-\\frac{\\hbar^2}{2m} \\nabla^2 \\psi(\\mathbf{r}, t) + V(\\mathbf{r}) \\psi(\\mathbf{r}, t) = i\\hbar \\frac{\\partial \\psi}{\\partial t}",
            "\\psi(\\mathbf{r}) = \\phi(\\mathbf{r}) e^{-iEt/\\hbar}",
            "\\left( -\\frac{\\hbar^2}{2m} \\nabla^2 + V(\\mathbf{r}) \\right) \\phi(\\mathbf{r}) = E \\phi(\\mathbf{r})",
        ];
        for (i, b) in blocks.iter().enumerate() {
            // As a bare line (inline-style): what message_to_typst sees for an
            // inline $...$ line vs a $$ block unit differ in delimiters only.
            let line = format!("$$\n{b}\n$$");
            match render_line_pixels(&line, 2.0) {
                Some(m) => eprintln!("block {i}: {}x{} logical", m.logical_w, m.logical_h),
                None => eprintln!("block {i}: FAILED"),
            }
        }
    }

    #[test]
    fn diagnose_user_listed_formulas() {
        // The exact formulas the user listed as "not rendered".
        let list = [
            "\\hat{H}",
            "\\hat{H} = -\\frac{\\hbar^2}{2m} \\nabla^2 + V(x)",
            "-\\frac{\\hbar^2}{2m} \\nabla^2 \\psi(x) + V(x) \\psi(x) = E \\psi(x)",
            "\\psi(x,t)",
            "i\\hbar \\frac{\\partial \\psi(x,t)}{\\partial t} = \\hat{H} \\psi(x,t)",
        ];
        for (i, f) in list.iter().enumerate() {
            let conv = latex_to_typst_math(f);
            eprintln!(
                "user formula {i}: converted={:?}",
                conv.as_deref().unwrap_or("<None>")
            );
            // Render both as inline $..$ and as a $$ block.
            for (label, line) in [
                ("inline", format!("${f}$")),
                ("block", format!("$$\n{f}\n$$")),
            ] {
                match render_line_pixels(&line, 2.0) {
                    Some(m) => eprintln!("    {label}: {}x{}", m.logical_w, m.logical_h),
                    None => eprintln!("    {label}: RENDER FAILED"),
                }
            }
        }
    }

    #[test]
    fn diagnose_real_response_units() {
        // The exact assistant response from the user's test (dumped from the
        // DB). Check how split_lines classifies every line — especially the
        // two $$ blocks the user reports as unrendered.
        let Ok(text) = std::fs::read_to_string("/tmp/resp.txt") else {
            eprintln!("resp.txt missing — skip");
            return;
        };
        let units = split_lines(&text);
        eprintln!("total units: {}", units.len());
        for (i, u) in units.iter().enumerate() {
            match u {
                LineUnit::Math(m) => {
                    let first = m.lines().next().unwrap_or("");
                    eprintln!(
                        "unit {i}: MATH len={} first_line={:?}",
                        m.len(),
                        &first.chars().take(50).collect::<String>()
                    );
                }
                LineUnit::Text(t) => {
                    eprintln!(
                        "unit {i}: TEXT len={} first={:?}",
                        t.len(),
                        &t.chars().take(40).collect::<String>()
                    );
                }
            }
        }
        // Render every math unit and report failures.
        let mut fails = 0;
        for (i, u) in units.iter().enumerate() {
            if let LineUnit::Math(m) = u {
                if render_line_pixels(m, 2.0).is_none() {
                    eprintln!(
                        "unit {i}: RENDER FAILED: {:?}",
                        &m.chars().take(80).collect::<String>()
                    );
                    fails += 1;
                }
            }
        }
        eprintln!("render fails: {fails}");
    }

    #[test]
    fn user_bubble_formula_renders_white_ink() {
        // Formulas on the user's brand-purple bubble are rendered in white
        // (the theme's fg-on-accent) — verify the explicit-color path puts
        // white ink in the pixels.
        let m = render_line_pixels_with_color("$x^2 + \\hat{H}$", 2.0, Some((0xFF, 0xFF, 0xFF)))
            .expect("white-ink render failed");
        let mut white = 0usize;
        for px in m.rgba.chunks(4) {
            if px[3] > 0 && px[0] == 0xFF && px[1] == 0xFF && px[2] == 0xFF {
                white += 1;
            }
        }
        assert!(white > 0, "no white ink pixels found");
    }

    #[test]
    fn parallel_compiles_are_stable() {
        // Hammer the shared engine from many threads at once: concurrent
        // compile_with_input calls must not crash or corrupt output. The
        // engine is Send+Sync (the static proves it); this verifies the
        // compile path in practice.
        let sources = [
            "$E = h\\nu$",
            "$$\\frac{1}{2}$$",
            "$\\hat{p} = -i\\hbar \\frac{d}{dx}$",
            "根据 $E=mc^2$ 可知",
        ];
        std::thread::scope(|s| {
            for t in 0..8usize {
                s.spawn(move || {
                    for i in 0..10 {
                        let src = sources[(t + i) % sources.len()];
                        let m = render_line_pixels(src, 2.0).expect("parallel compile failed");
                        assert_eq!(m.rgba.len(), (m.buf_w * m.buf_h * 4) as usize);
                        assert!(m.logical_w > 0 && m.logical_h > 0);
                    }
                });
            }
        });
    }

    #[test]
    fn splits_lines_at_math_boundaries() {
        // a math-bearing line stays ONE unit (text + formula rendered
        // together as one image); pure-text lines join per contiguous block
        let units = split_lines("前文 $a+b$ 中间\n\n$$\\frac{1}{2}$$\n\n后文");
        assert_eq!(units.len(), 3);
        assert_eq!(units[0], LineUnit::Math("前文 $a+b$ 中间".into()));
        assert_eq!(units[1], LineUnit::Math("$$\\frac{1}{2}$$".into()));
        assert_eq!(units[2], LineUnit::Text("后文".into()));
    }

    #[test]
    fn multiline_block_formula_is_one_unit() {
        // A multi-line $$ block is joined into ONE normalized line (no raw
        // newlines) so it renders identically to a single-line block.
        let units = split_lines("前\n$$\na+b\n$$\n后");
        assert_eq!(units.len(), 3);
        assert_eq!(units[0], LineUnit::Text("前".into()));
        assert_eq!(units[1], LineUnit::Math("$$ a+b $$".into()));
        assert_eq!(units[2], LineUnit::Text("后".into()));
    }

    #[test]
    fn unpaired_dollar_stays_text() {
        // a single `$` has no closing partner → literal text, not math
        let units = split_lines("cost: 5$");
        assert_eq!(units, vec![LineUnit::Text("cost: 5$".into())]);
    }

    #[test]
    fn inline_math_cannot_span_newlines() {
        // an unclosed inline $ must not swallow the following lines
        let units = split_lines("$unclosed\nmore text");
        assert_eq!(units, vec![LineUnit::Text("$unclosed\nmore text".into())]);
    }

    #[test]
    fn render_line_pixels_produces_ink() {
        let m = render_line_pixels(r"$E = h\nu$", 2.0).expect("render failed");
        assert!(m.logical_w > 0 && m.logical_h > 0);
        assert_eq!(m.rgba.len(), (m.buf_w * m.buf_h * 4) as usize);
        assert!(m.rgba.iter().any(|&b| b > 0));
        // tight crop: the ink bounding box is the whole image, so the first
        // and last rows each contain at least one opaque pixel
        let row_has_ink =
            |y: u32| (0..m.buf_w).any(|x| m.rgba[((y * m.buf_w + x) as usize) * 4 + 3] > 0);
        assert!(row_has_ink(0));
        assert!(row_has_ink(m.buf_h - 1));
    }

    #[test]
    fn render_line_pixels_mixes_text_and_math() {
        // text + inline formula on one line → one image with both
        let m = render_line_pixels("根据 $E=mc^2$ 可知", 2.0).expect("render failed");
        assert!(m.logical_w > 0 && m.logical_h > 0);
        assert!(m.rgba.iter().any(|&b| b > 0));
    }

    #[test]
    fn renders_formula_message_end_to_end() {
        let text = "海森堡不确定性原理：$\\Delta x \\cdot \\Delta p \\geq \\hbar/2$\n\n$$\\text{LST} = \\frac{C_2}{\\lambda} \\cdot \\ln(x)$$\n\n普通文字 **not bold** 结束";
        let (img, w, h) = render_message(text, 2.0).expect("render_message failed");
        assert!(w > 0 && h > 0);
        let _ = img;
    }

    #[test]
    fn converter_covers_db_formulas() {
        // a few representative forms from real assistant output
        for src in [
            r"\text{LST} = \frac{C_2}{\lambda} \cdot \left( \ln\left( \frac{C_1}{\lambda^5} \right) \right)",
            r"(\Delta x)(\Delta p) \geq \frac{1}{2} |\langle [\hat{x}, \hat{p}] \rangle| = \frac{\hbar}{2}",
            r"\hat{p} = -i\hbar \frac{d}{dx}",
            r"E = h\nu",
        ] {
            assert!(latex_to_typst_math(src).is_some(), "convert failed: {src}");
        }
    }
}
