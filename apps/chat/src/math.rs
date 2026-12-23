//! Formula rendering for the AI assistant: LaTeX math → Typst → PNG pixels.
//!
//! The assistant UI is plain-text Slint bubbles, so `$...$` / `$$...$$`
//! sources would show as raw LaTeX. When a reply contains math, the whole
//! message is typeset through Typst (pure Rust, no browser, no network) and
//! shown as one image row:
//!
//!   message text ──split──▶ text / $math$ segments
//!   math segments ──latex_to_typst_math──▶ typst math source
//!   text segments  ──escape + hard breaks──▶ typst markup
//!   whole source ──typst──▶ SVG (glyphs outlined) ──resvg──▶ RGBA ──▶ slint::Image
//!
//! Anything that fails to convert/compile falls back to the plain text row
//! (graceful degradation — the message is never lost).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use typst_as_lib::TypstEngine;
use typst_as_lib::typst_kit_options::TypstKitFontOptions;
use typst::foundations::{Dict, IntoValue};
use typst::layout::Abs;
use typst_layout::PagedDocument;

/// The math font (New Computer Modern Math — Greek, math italics, operators).
/// CJK text uses the system fonts discovered via `typst-kit-fonts`.
static NCM_MATH: &[u8] = include_bytes!("../fonts/NewCMMath-Regular.otf");

static TEMPLATE: &str = r#"
#import sys: inputs
#set page(width: 520pt, height: auto, margin: 4pt, fill: none)
#set text(size: 15pt, fill: rgb(inputs.color))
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

fn engine() -> Option<&'static TypstEngine<typst_as_lib::TypstTemplateMainFile>> {
    static ENGINE: OnceLock<TypstEngine<typst_as_lib::TypstTemplateMainFile>> = OnceLock::new();
    Some(ENGINE.get_or_init(|| {
        TypstEngine::builder()
            .main_file(TEMPLATE)
            .fonts([NCM_MATH])
            .search_fonts_with(TypstKitFontOptions::default())
            .build()
    }))
}

// ── public entry point ──────────────────────────────────────────────────────

/// Does this assistant reply contain math worth typesetting?
pub fn has_math(text: &str) -> bool {
    text.contains('$')
}

/// Typeset a whole assistant message into one image.
///
/// `width` is the logical width in px (the template lays out at 520pt);
/// `scale` multiplies the rasterized bitmap (2 = retina-sharp). Returns
/// `(image, logical_w, logical_h)` or `None` when anything fails — the
/// caller keeps the plain text row in that case.
pub fn render_message(text: &str, width: u32, scale: f32) -> Option<(slint::Image, u32, u32)> {
    let engine = engine()?;
    let src = message_to_typst(text);
    let (r, g, b) = fg_color();
    let mut inputs = Dict::new();
    inputs.insert("body".into(), src.into_value());
    inputs.insert(
        "color".into(),
        format!("#{:02x}{:02x}{:02x}", r, g, b).into_value(),
    );
    let doc: PagedDocument = engine.compile_with_input(inputs).output.ok()?;
    let svg = typst_svg::svg_merged(
        &doc,
        &typst_svg::SvgOptions { render_bleed: false, pretty: false },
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
        resvg::tiny_skia::Transform::from_scale(scale as f32, scale as f32),
        &mut pixmap.as_mut(),
    );
    let premul = pixmap.take();
    // tiny-skia pixmaps are premultiplied; slint expects straight alpha.
    let mut rgba = Vec::with_capacity(premul.len());
    for p in premul.chunks(4) {
        let a = p[3];
        if a == 0 {
            rgba.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            rgba.extend_from_slice(&p[..4]);
        } else {
            let a32 = a as u32;
            rgba.push(((p[0] as u32 * 255 / a32).min(255)) as u8);
            rgba.push(((p[1] as u32 * 255 / a32).min(255)) as u8);
            rgba.push(((p[2] as u32 * 255 / a32).min(255)) as u8);
            rgba.push(a);
        }
    }
    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(bw, bh);
    buf.make_mut_bytes().copy_from_slice(&rgba);
    // logical size: the SVG user units map 1:1 to logical px here.
    let lh = (sz.height().ceil() as u32).max(1);
    Some((slint::Image::from_rgba8(buf), width, lh))
}

// ── message → typst source ──────────────────────────────────────────────────

/// Convert a whole assistant message (markdown-ish text + `$math$` /
/// `$$math$$`) into one Typst markup source string.
fn message_to_typst(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 64);
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '$' {
            // block $$...$$ (may span lines) or inline $...$
            let block = i + 1 < chars.len() && chars[i + 1] == '$';
            let delim = if block { 2 } else { 1 };
            // find the closing delimiter
            let mut j = i + delim;
            let mut close = None;
            while j < chars.len() {
                if chars[j] == '$' {
                    let n = if block && j + 1 < chars.len() && chars[j + 1] == '$' { 2 } else { 1 };
                    // inline math must not span lines; block may
                    if !block {
                        // single $ closing: ok
                    }
                    close = Some((j, n));
                    break;
                }
                if !block && chars[j] == '\n' {
                    break; // inline $...$ cannot contain a newline
                }
                j += 1;
            }
            if let Some((end, _)) = close {
                let inner: String = chars[i + delim..end].iter().collect();
                let converted = latex_to_typst_math(&inner)
                    .unwrap_or_else(|| inner.clone()); // fallback: raw source
                if block {
                    out.push_str("\n\n$");
                    out.push_str(&converted);
                    out.push_str("$\n\n");
                } else {
                    out.push('$');
                    out.push_str(&converted);
                    out.push('$');
                }
                i = end + 1;
                // skip a closing $$ pair's second $
                if block && i < chars.len() && chars[i] == '$' {
                    i += 1;
                }
                continue;
            }
            // stray/unpaired `$`: literal text
            out.push_str("\\$");
            i += 1;
            continue;
        }
        // plain text run until the next $ or end
        let start = i;
        while i < chars.len() && chars[i] != '$' {
            i += 1;
        }
        let run: String = chars[start..i].iter().collect();
        out.push_str(&escape_markup(&run));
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
        "hat" | "bar" | "vec" | "tilde" | "overline" | "underline" | "dot"
        | "ddot" | "widehat" | "widetilde" | "overrightarrow" | "mathbf"
        | "boldsymbol" | "boldmath" | "mathbb" | "mathcal" | "mathfrak"
        | "sqrt" | "ln" | "log" | "sin" | "cos" | "tan" | "cot" | "sec"
        | "csc" | "exp" | "max" | "min" | "det" | "gcd"
    )
}

/// Known LaTeX macro (name without backslash) -> Typst math source fragment.
fn macro_map(name: &str) -> Option<&'static str> {
    Some(match name {
        // Greek lowercase
        "alpha" => "alpha", "beta" => "beta", "gamma" => "gamma", "delta" => "delta",
        "epsilon" => "epsilon", "varepsilon" => "epsilon", "zeta" => "zeta",
        "eta" => "eta", "theta" => "theta", "vartheta" => "theta",
        "iota" => "iota", "kappa" => "kappa", "lambda" => "lambda",
        "mu" => "mu", "nu" => "nu", "xi" => "xi",
        "pi" => "pi", "varpi" => "pi", "rho" => "rho", "varrho" => "rho",
        "sigma" => "sigma", "varsigma" => "sigma", "tau" => "tau",
        "upsilon" => "upsilon", "phi" => "phi", "varphi" => "phi",
        "chi" => "chi", "psi" => "psi", "omega" => "omega",
        // Greek uppercase
        "Gamma" => "Gamma", "Delta" => "Delta", "Theta" => "Theta",
        "Lambda" => "Lambda", "Xi" => "Xi", "Pi" => "Pi", "Sigma" => "Sigma",
        "Phi" => "Phi", "Psi" => "Psi", "Omega" => "Omega",
        // Relations & binaries
        "cdot" => "dot", "times" => "times", "div" => "divide",
        "geq" => ">=", "ge" => ">=", "leq" => "<=", "le" => "<=",
        "neq" => "!=", "ne" => "!=", "approx" => "approx", "equiv" => "equiv",
        "propto" => "prop", "ll" => "ll", "gg" => "gg",
        // Sets & logic
        "in" => "in", "subset" => "subset", "supset" => "supset",
        "subseteq" => "subset", "supseteq" => "supset",
        "cup" => "cup", "cap" => "cap", "emptyset" => "emptyset",
        "varnothing" => "emptyset", "forall" => "forall", "exists" => "exists",
        // Analysis
        "partial" => "partial", "nabla" => "nabla", "infty" => "infinity",
        "int" => "integral", "sum" => "sum", "prod" => "prod",
        "lim" => "lim", "log" => "log", "ln" => "ln", "exp" => "exp",
        "sin" => "sin", "cos" => "cos", "tan" => "tan", "cot" => "cot",
        "sec" => "sec", "csc" => "csc", "max" => "max", "min" => "min",
        "det" => "det", "gcd" => "gcd",
        // Accents & decorations
        "hat" => "hat", "bar" => "bar", "vec" => "vec", "tilde" => "tilde",
        "overline" => "overline", "underline" => "underline",
        "widehat" => "hat", "widetilde" => "tilde", "overrightarrow" => "vec",
        "mathbf" => "bold", "boldsymbol" => "bold", "boldmath" => "bold",
        "mathbb" => "bb", "mathcal" => "cal", "mathfrak" => "frak",
        // Misc symbols
        "hbar" => "ℏ", "ell" => "ell", "Re" => "Re", "Im" => "Im",
        "aleph" => "aleph", "angle" => "angle", "triangle" => "triangle",
        "bullet" => "bullet", "circ" => "circ", "prime" => "'",
        // Bra-ket / arrows / relations without a typst name -> unicode
        "langle" => "⟨", "rangle" => "⟩",
        "uparrow" => "↑", "downarrow" => "↓", "rightarrow" => "→", "leftarrow" => "←",
        "sim" => "∼", "simeq" => "≃", "cong" => "≅",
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
                    ',' | ';' | ':' | '!' => { i = j + 1; continue; }
                    ' ' => { out.push(' '); i = j + 1; continue; }
                    '%' | '$' | '&' => { out.push('\\'); out.push(sym); i = j + 1; continue; }
                    '#' | '_' => { out.push(sym); i = j + 1; continue; }
                    '{' | '}' => { out.push('\\'); out.push(sym); i = j + 1; continue; }
                    _ => { i = j; continue; }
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
                        while k < chars.len() && chars[k] == ' ' { k += 1; }
                        if k < chars.len() && chars[k] == '{' {
                            let (frag, next) = parse_group(chars, k)?;
                            args.push(frag);
                            k = next;
                        } else if k < chars.len() && chars[k].is_ascii_alphabetic() {
                            let s = k;
                            while k < chars.len() && chars[k].is_ascii_alphabetic() { k += 1; }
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
                "text" | "textrm" | "mathrm" | "mbox" | "operatorname"
                | "textbf" | "textit" | "textstyle" => {
                    let mut k = j;
                    while k < chars.len() && chars[k] == ' ' { k += 1; }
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
                "left" | "right" => { i = j; continue; }
                "begin" | "end" => return None, // environments: refuse
                _ => {
                    if let Some(t) = macro_map(&name) {
                        if is_arg_macro(&name) {
                            // function-like macro: emit `name(arg)` — the
                            // `{arg}` form renders as literal text in typst
                            let mut k = j;
                            while k < chars.len() && chars[k] == ' ' { k += 1; }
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
                            let spaced: String = run.iter().enumerate()
                                .map(|(k, c)| if k > 0 { format!(" {c}") } else { format!("{c}") })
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
                let spaced: String = run.iter().enumerate()
                    .map(|(k, c)| if k > 0 { format!(" {c}") } else { format!("{c}") })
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
        if c == '{' { depth += 1; }
        if c == '}' {
            depth -= 1;
            if depth == 0 { i += 1; break; }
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
    fn renders_formula_message_end_to_end() {
        let text = "海森堡不确定性原理：$\\Delta x \\cdot \\Delta p \\geq \\hbar/2$\n\n$$\\text{LST} = \\frac{C_2}{\\lambda} \\cdot \\ln(x)$$\n\n普通文字 **not bold** 结束";
        let (img, w, h) = render_message(text, 520, 2.0).expect("render_message failed");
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
