//! Pure-Rust, zero-new-dependency LaTeX math parser, Pango inline converter,
//! and HiDPI Cairo 2D box-layout renderer for Obsidian-style equations.

use std::f64::consts::PI;

use gtk4::{gdk, glib};

const MAX_PARSE_DEPTH: usize = 64;
const MAX_SURFACE_W: i32 = 1800;
const MAX_SURFACE_H: i32 = 1200;
const MIN_FONT_SIZE: f64 = 7.0;
const TEXT_FONT_FAMILY: &str = "DejaVu Serif";
const MATH_FONT_FAMILY: &str = "DejaVu Math TeX Gyre";
const PANGO_SUP_OPEN: &str = "<span size='x-small' rise='2800'>";
const PANGO_SUB_OPEN: &str = "<span size='x-small' rise='-1800'>";

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Converts inline LaTeX math into guaranteed-valid Pango markup using Unicode
/// symbols and `<i>`, `<b>`, `<span>` tags (using gentler `rise` values for
/// super/subscripts so GTK line boxes do not clip them).
///
/// Every literal character is escaped via [`glib::markup_escape_text`], and
/// every XML tag is opened and closed within the same AST frame, so even
/// malformed or half-streamed input (e.g. `x^{2` or `\frac{1}{`) always
/// produces valid Pango markup.
pub(crate) fn latex_inline_to_pango(tex: &str) -> String {
    let trimmed = tex.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lines = parse_latex_lines(trimmed);
    let mut out = String::with_capacity(trimmed.len().saturating_mul(2));
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push_str("  ");
        }
        render_atom_to_pango(line, &mut out);
    }
    out
}

/// Renders display-mode LaTeX into a HiDPI premultiplied Cairo surface and
/// wraps it as a [`gdk::MemoryTexture`], returning `(texture, logical_w, logical_h)`.
///
/// Returns `None` if `tex` is empty, if layout dimensions are degenerate, or if
/// Cairo surface creation fails. Callers should fall back to
/// [`latex_inline_to_pango`] when `None` is returned.
pub(crate) fn render_display_math_texture(
    tex: &str,
    fg: [f64; 4],
    font_size: f64,
    scale_factor: f64,
) -> Option<(gdk::MemoryTexture, i32, i32)> {
    let trimmed = tex.trim();
    if trimmed.is_empty() {
        return None;
    }

    let font_size = if font_size.is_finite() && font_size > 1.0 {
        font_size
    } else {
        16.0
    };
    let requested_scale = if scale_factor.is_finite() {
        scale_factor.clamp(1.0, 4.0)
    } else {
        2.0
    };

    let lines = parse_latex_lines(trimmed);
    if lines.is_empty() {
        return None;
    }

    // Measure on a tiny scratch surface so exact Cairo glyph metrics drive layout.
    let measure_surface = cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1).ok()?;
    let measure_cx = cairo::Context::new(&measure_surface).ok()?;

    let mut laid_out: Vec<LayoutBox> = Vec::with_capacity(lines.len());
    for line in &lines {
        let bx = layout_atom(&measure_cx, line, font_size, 0, true);
        laid_out.push(bx);
    }
    drop(measure_cx);
    drop(measure_surface);

    let pad_x = (font_size * 0.55).clamp(6.0, 14.0);
    let pad_y = (font_size * 0.42).clamp(5.0, 12.0);
    let line_gap = font_size * 0.45;

    let max_line_w = laid_out
        .iter()
        .map(|b| b.width)
        .fold(0.0_f64, f64::max);
    let total_lines_h: f64 = laid_out.iter().map(LayoutBox::height).sum::<f64>()
        + line_gap * (laid_out.len().saturating_sub(1) as f64);

    if max_line_w <= 0.0 || total_lines_h <= 0.0 {
        return None;
    }

    let logical_w_f = (max_line_w + pad_x * 2.0).max(1.0);
    let logical_h_f = (total_lines_h + pad_y * 2.0).max(1.0);

    // Clamp backing pixel dimensions while preserving aspect ratio.
    let raw_px_w = logical_w_f * requested_scale;
    let raw_px_h = logical_h_f * requested_scale;
    let fit = (MAX_SURFACE_W as f64 / raw_px_w)
        .min(MAX_SURFACE_H as f64 / raw_px_h)
        .min(1.0);
    let effective_scale = (requested_scale * fit).max(0.25);

    let px_w = (logical_w_f * effective_scale).ceil().clamp(1.0, MAX_SURFACE_W as f64) as i32;
    let px_h = (logical_h_f * effective_scale).ceil().clamp(1.0, MAX_SURFACE_H as f64) as i32;
    let logical_w = (px_w as f64 / requested_scale).round().max(1.0) as i32;
    let logical_h = (px_h as f64 / requested_scale).round().max(1.0) as i32;

    let mut surface = cairo::ImageSurface::create(cairo::Format::ARgb32, px_w, px_h).ok()?;
    {
        let cx = cairo::Context::new(&surface).ok()?;
        cx.set_antialias(cairo::Antialias::Best);
        cx.set_operator(cairo::Operator::Clear);
        let _ = cx.paint();
        cx.set_operator(cairo::Operator::Over);

        cx.scale(effective_scale, effective_scale);
        cx.set_source_rgba(fg[0], fg[1], fg[2], fg[3]);
        cx.set_line_cap(cairo::LineCap::Round);
        cx.set_line_join(cairo::LineJoin::Round);

        let mut cursor_y = pad_y;
        for bx in &laid_out {
            let x = pad_x + (max_line_w - bx.width) * 0.5;
            let baseline_y = cursor_y + bx.ascent;
            draw_box(&cx, bx, x, baseline_y, fg);
            cursor_y += bx.height() + line_gap;
        }
        surface.flush();
    }

    let stride = surface.stride() as usize;
    let raw = surface.data().ok()?.to_vec();

    #[cfg(target_endian = "little")]
    let (bytes, format) = (
        glib::Bytes::from_owned(raw),
        gdk::MemoryFormat::B8g8r8a8Premultiplied,
    );

    #[cfg(not(target_endian = "little"))]
    let (bytes, format) = {
        let mut rgba = Vec::with_capacity(raw.len());
        for row in 0..(px_h as usize) {
            let row_start = row * stride;
            let row_end = row_start + (px_w as usize) * 4;
            for chunk in raw[row_start..row_end].chunks_exact(4) {
                // Big-endian Cairo ARgb32 is [A, R, G, B] in memory.
                rgba.push(chunk[1]);
                rgba.push(chunk[2]);
                rgba.push(chunk[3]);
                rgba.push(chunk[0]);
            }
        }
        (
            glib::Bytes::from_owned(rgba),
            gdk::MemoryFormat::R8g8b8a8Premultiplied,
        )
    };

    #[cfg(target_endian = "little")]
    let tex_stride = stride;
    #[cfg(not(target_endian = "little"))]
    let tex_stride = (px_w as usize) * 4;

    let texture = gdk::MemoryTexture::new(px_w, px_h, format, &bytes, tex_stride);
    Some((texture, logical_w, logical_h))
}

// ---------------------------------------------------------------------------
// AST & symbol metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spacing {
    Ord,
    Op,
    Bin,
    Rel,
    Open,
    Close,
    Punct,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FontKind {
    Text,
    Math,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BigOpKind {
    Sum,
    Prod,
    CoProd,
    Int(u8),
    OInt,
    BigCup,
    BigCap,
    Other,
}

impl BigOpKind {
    fn limits_above_below(self) -> bool {
        !matches!(self, Self::Int(_) | Self::OInt)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelimKind {
    None,
    Paren,
    Bracket,
    Brace,
    Bar,
    DoubleBar,
    Angle,
    Floor,
    Ceil,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixKind {
    Plain,
    Paren,
    Bracket,
    Brace,
    Bar,
    DoubleBar,
    Cases,
    Aligned,
    Gather,
    Array,
}

impl MatrixKind {
    fn delims(self) -> (DelimKind, DelimKind) {
        match self {
            Self::Plain | Self::Aligned | Self::Gather | Self::Array => {
                (DelimKind::None, DelimKind::None)
            }
            Self::Paren => (DelimKind::Paren, DelimKind::Paren),
            Self::Bracket => (DelimKind::Bracket, DelimKind::Bracket),
            Self::Brace => (DelimKind::Brace, DelimKind::Brace),
            Self::Bar => (DelimKind::Bar, DelimKind::Bar),
            Self::DoubleBar => (DelimKind::DoubleBar, DelimKind::DoubleBar),
            Self::Cases => (DelimKind::Brace, DelimKind::None),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AccentKind {
    Hat,
    WideHat,
    Bar,
    Overline,
    Underline,
    Vec,
    Tilde,
    WideTilde,
    Dot,
    DDot,
    Overbrace,
    Underbrace,
}

#[derive(Debug, Clone, PartialEq)]
enum Atom {
    Symbol {
        text: String,
        italic: bool,
        bold: bool,
        spacing: Spacing,
        font: FontKind,
    },
    Number(String),
    Text {
        text: String,
        bold: bool,
        italic: bool,
        font: FontKind,
    },
    Op {
        text: String,
        limits: bool,
    },
    Row(Vec<Atom>),
    Frac {
        num: Box<Atom>,
        den: Box<Atom>,
        rule: bool,
    },
    Sqrt {
        index: Option<Box<Atom>>,
        body: Box<Atom>,
    },
    Scripts {
        base: Box<Atom>,
        sub: Option<Box<Atom>>,
        sup: Option<Box<Atom>>,
    },
    BigOp {
        kind: BigOpKind,
        sym: String,
        sub: Option<Box<Atom>>,
        sup: Option<Box<Atom>>,
    },
    Delim {
        left: DelimKind,
        right: DelimKind,
        body: Box<Atom>,
    },
    Matrix {
        rows: Vec<Vec<Atom>>,
        kind: MatrixKind,
    },
    Accent {
        kind: AccentKind,
        body: Box<Atom>,
    },
    Boxed(Box<Atom>),
    Space(f64),
}

impl Atom {
    fn is_empty_row(&self) -> bool {
        matches!(self, Self::Row(v) if v.is_empty())
    }

    fn is_simple_inline(&self) -> bool {
        match self {
            Self::Symbol { text, .. } => text.chars().count() == 1,
            Self::Number(s) => s.len() <= 2,
            Self::Text { text, .. } => text.chars().count() == 1,
            Self::Row(v) if v.len() == 1 => v[0].is_simple_inline(),
            _ => false,
        }
    }

    fn spacing(&self) -> Spacing {
        match self {
            Self::Symbol { spacing, .. } => *spacing,
            Self::Op { .. } | Self::BigOp { .. } => Spacing::Op,
            _ => Spacing::Ord,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SymbolSpec {
    text: &'static str,
    italic: bool,
    spacing: Spacing,
    font: FontKind,
}

fn lookup_symbol(cmd: &str) -> Option<SymbolSpec> {
    use FontKind::{Math, Text};
    use Spacing::{Bin, Close, Op, Open, Ord, Punct, Rel};

    let s = |text, italic, spacing, font| SymbolSpec {
        text,
        italic,
        spacing,
        font,
    };

    Some(match cmd {
        // Lowercase Greek (italic in math)
        "alpha" => s("α", true, Ord, Text),
        "beta" => s("β", true, Ord, Text),
        "gamma" => s("γ", true, Ord, Text),
        "delta" => s("δ", true, Ord, Text),
        "epsilon" => s("ϵ", true, Ord, Math),
        "varepsilon" => s("ε", true, Ord, Text),
        "zeta" => s("ζ", true, Ord, Text),
        "eta" => s("η", true, Ord, Text),
        "theta" => s("θ", true, Ord, Text),
        "vartheta" => s("ϑ", true, Ord, Math),
        "iota" => s("ι", true, Ord, Text),
        "kappa" => s("κ", true, Ord, Text),
        "lambda" => s("λ", true, Ord, Text),
        "mu" => s("μ", true, Ord, Text),
        "nu" => s("ν", true, Ord, Text),
        "xi" => s("ξ", true, Ord, Text),
        "omicron" => s("ο", true, Ord, Text),
        "pi" => s("π", true, Ord, Text),
        "varpi" => s("ϖ", true, Ord, Math),
        "rho" => s("ρ", true, Ord, Text),
        "varrho" => s("ϱ", true, Ord, Math),
        "sigma" => s("σ", true, Ord, Text),
        "varsigma" => s("ς", true, Ord, Text),
        "tau" => s("τ", true, Ord, Text),
        "upsilon" => s("υ", true, Ord, Text),
        "phi" => s("ϕ", true, Ord, Math),
        "varphi" => s("φ", true, Ord, Text),
        "chi" => s("χ", true, Ord, Text),
        "psi" => s("ψ", true, Ord, Text),
        "omega" => s("ω", true, Ord, Text),

        // Uppercase Greek (upright in math)
        "Gamma" => s("Γ", false, Ord, Text),
        "Delta" => s("Δ", false, Ord, Text),
        "Theta" => s("Θ", false, Ord, Text),
        "Lambda" => s("Λ", false, Ord, Text),
        "Xi" => s("Ξ", false, Ord, Text),
        "Pi" => s("Π", false, Ord, Text),
        "Sigma" => s("Σ", false, Ord, Text),
        "Upsilon" => s("Υ", false, Ord, Text),
        "Phi" => s("Φ", false, Ord, Text),
        "Psi" => s("Ψ", false, Ord, Text),
        "Omega" => s("Ω", false, Ord, Text),

        // Binary operators
        "pm" => s("±", false, Bin, Text),
        "mp" => s("∓", false, Bin, Math),
        "times" => s("×", false, Bin, Text),
        "div" => s("÷", false, Bin, Text),
        "cdot" => s("·", false, Bin, Text),
        "ast" => s("∗", false, Bin, Math),
        "star" => s("⋆", false, Bin, Math),
        "circ" => s("∘", false, Bin, Math),
        "bullet" => s("•", false, Bin, Text),
        "cup" => s("∪", false, Bin, Math),
        "cap" => s("∩", false, Bin, Math),
        "setminus" | "smallsetminus" => s("∖", false, Bin, Math),
        "oplus" => s("⊕", false, Bin, Math),
        "ominus" => s("⊖", false, Bin, Math),
        "otimes" => s("⊗", false, Bin, Math),
        "odot" => s("⊙", false, Bin, Math),
        "land" | "wedge" => s("∧", false, Bin, Math),
        "lor" | "vee" => s("∨", false, Bin, Math),
        "uplus" => s("⊎", false, Bin, Math),
        "sqcap" => s("⊓", false, Bin, Math),
        "sqcup" => s("⊔", false, Bin, Math),

        // Relations
        "le" | "leq" => s("≤", false, Rel, Text),
        "ge" | "geq" => s("≥", false, Rel, Text),
        "ne" | "neq" => s("≠", false, Rel, Text),
        "approx" => s("≈", false, Rel, Text),
        "equiv" => s("≡", false, Rel, Math),
        "cong" => s("≅", false, Rel, Math),
        "sim" => s("∼", false, Rel, Math),
        "simeq" => s("≃", false, Rel, Math),
        "propto" => s("∝", false, Rel, Math),
        "ll" => s("≪", false, Rel, Math),
        "gg" => s("≫", false, Rel, Math),
        "prec" => s("≺", false, Rel, Math),
        "succ" => s("≻", false, Rel, Math),
        "preceq" => s("⪯", false, Rel, Math),
        "succeq" => s("⪰", false, Rel, Math),
        "doteq" => s("≐", false, Rel, Math),
        "asymp" => s("≍", false, Rel, Math),
        "in" => s("∈", false, Rel, Math),
        "notin" => s("∉", false, Rel, Math),
        "ni" | "owns" => s("∋", false, Rel, Math),
        "subset" => s("⊂", false, Rel, Math),
        "subseteq" => s("⊆", false, Rel, Math),
        "supset" => s("⊃", false, Rel, Math),
        "supseteq" => s("⊇", false, Rel, Math),
        "subsetneq" => s("⊊", false, Rel, Math),
        "supsetneq" => s("⊋", false, Rel, Math),
        "perp" => s("⊥", false, Rel, Math),
        "parallel" => s("∥", false, Rel, Math),
        "mid" => s("∣", false, Rel, Math),
        "nmid" => s("∤", false, Rel, Math),
        "vdash" => s("⊢", false, Rel, Math),
        "dashv" => s("⊣", false, Rel, Math),
        "models" => s("⊨", false, Rel, Math),
        "colon" => s(":", false, Punct, Text),

        // Arrows
        "to" | "rightarrow" => s("→", false, Rel, Math),
        "leftarrow" | "gets" => s("←", false, Rel, Math),
        "leftrightarrow" => s("↔", false, Rel, Math),
        "Rightarrow" | "implies" => s("⇒", false, Rel, Math),
        "Leftarrow" => s("⇐", false, Rel, Math),
        "Leftrightarrow" | "iff" => s("⇔", false, Rel, Math),
        "mapsto" => s("↦", false, Rel, Math),
        "longmapsto" => s("⟼", false, Rel, Math),
        "longrightarrow" => s("⟶", false, Rel, Math),
        "longleftarrow" => s("⟵", false, Rel, Math),
        "longleftrightarrow" => s("⟷", false, Rel, Math),
        "Longrightarrow" => s("⟹", false, Rel, Math),
        "Longleftarrow" => s("⟸", false, Rel, Math),
        "Longleftrightarrow" => s("⟺", false, Rel, Math),
        "uparrow" => s("↑", false, Rel, Math),
        "downarrow" => s("↓", false, Rel, Math),
        "updownarrow" => s("↕", false, Rel, Math),
        "Uparrow" => s("⇑", false, Rel, Math),
        "Downarrow" => s("⇓", false, Rel, Math),
        "nearrow" => s("↗", false, Rel, Math),
        "searrow" => s("↘", false, Rel, Math),
        "swarrow" => s("↙", false, Rel, Math),
        "nwarrow" => s("↖", false, Rel, Math),
        "hookrightarrow" => s("↪", false, Rel, Math),
        "hookleftarrow" => s("↩", false, Rel, Math),
        "rightleftharpoons" => s("⇌", false, Rel, Math),

        // Quantifiers, logic, misc
        "infty" => s("∞", false, Ord, Text),
        "forall" => s("∀", false, Op, Math),
        "exists" => s("∃", false, Op, Math),
        "nexists" => s("∄", false, Op, Math),
        "neg" | "lnot" => s("¬", false, Ord, Text),
        "emptyset" | "varnothing" => s("∅", false, Ord, Math),
        "partial" => s("∂", true, Ord, Text),
        "nabla" => s("∇", false, Ord, Math),
        "dots" | "ldots" => s("…", false, Ord, Text),
        "cdots" => s("⋯", false, Ord, Math),
        "vdots" => s("⋮", false, Ord, Math),
        "ddots" => s("⋱", false, Ord, Math),
        "therefore" => s("∴", false, Rel, Math),
        "because" => s("∵", false, Rel, Math),
        "angle" => s("∠", false, Ord, Math),
        "measuredangle" => s("∡", false, Ord, Math),
        "triangle" => s("△", false, Ord, Math),
        "square" | "Box" => s("□", false, Ord, Math),
        "blacksquare" => s("■", false, Ord, Math),
        "diamond" => s("◇", false, Ord, Math),
        "degree" => s("°", false, Ord, Text),
        "prime" => s("′", false, Ord, Text),
        "hbar" => s("ℏ", false, Ord, Math),
        "ell" => s("ℓ", false, Ord, Math),
        "aleph" => s("ℵ", false, Ord, Math),
        "wp" => s("℘", false, Ord, Math),
        "imath" => s("ı", true, Ord, Text),
        "jmath" => s("ȷ", true, Ord, Text),
        "top" => s("⊤", false, Ord, Math),
        "bot" => s("⊥", false, Ord, Math),
        "dagger" => s("†", false, Ord, Text),
        "ddagger" => s("‡", false, Ord, Text),
        "flat" => s("♭", false, Ord, Math),
        "natural" => s("♮", false, Ord, Math),
        "sharp" => s("♯", false, Ord, Math),
        "surd" => s("√", false, Ord, Text),
        "checkmark" => s("✓", false, Ord, Math),
        "quad" => s("  ", false, Ord, Text),
        "qquad" => s("    ", false, Ord, Text),

        // Delimiters when used standalone (outside \left/\right)
        "langle" => s("⟨", false, Open, Math),
        "rangle" => s("⟩", false, Close, Math),
        "lfloor" => s("⌊", false, Open, Math),
        "rfloor" => s("⌋", false, Close, Math),
        "lceil" => s("⌈", false, Open, Math),
        "rceil" => s("⌉", false, Close, Math),
        "lbrace" => s("{", false, Open, Text),
        "rbrace" => s("}", false, Close, Text),
        "lbrack" => s("[", false, Open, Text),
        "rbrack" => s("]", false, Close, Text),
        "lvert" => s("|", false, Open, Text),
        "rvert" => s("|", false, Close, Text),
        "lVert" | "Vert" => s("‖", false, Ord, Math),
        "rVert" => s("‖", false, Close, Math),

        _ => return None,
    })
}

fn lookup_big_op(cmd: &str) -> Option<(BigOpKind, &'static str)> {
    Some(match cmd {
        "sum" => (BigOpKind::Sum, "∑"),
        "prod" => (BigOpKind::Prod, "∏"),
        "coprod" => (BigOpKind::CoProd, "∐"),
        "int" => (BigOpKind::Int(1), "∫"),
        "iint" => (BigOpKind::Int(2), "∬"),
        "iiint" => (BigOpKind::Int(3), "∭"),
        "oint" => (BigOpKind::OInt, "∮"),
        "bigcup" => (BigOpKind::BigCup, "⋃"),
        "bigcap" => (BigOpKind::BigCap, "⋂"),
        "bigoplus" => (BigOpKind::Other, "⨁"),
        "bigotimes" => (BigOpKind::Other, "⨂"),
        "bigsqcup" => (BigOpKind::Other, "⨆"),
        "bigvee" => (BigOpKind::Other, "⋁"),
        "bigwedge" => (BigOpKind::Other, "⋀"),
        _ => return None,
    })
}

fn lookup_named_op(cmd: &str) -> Option<(&'static str, bool)> {
    Some(match cmd {
        "sin" => ("sin", false),
        "cos" => ("cos", false),
        "tan" => ("tan", false),
        "cot" => ("cot", false),
        "sec" => ("sec", false),
        "csc" => ("csc", false),
        "arcsin" => ("arcsin", false),
        "arccos" => ("arccos", false),
        "arctan" => ("arctan", false),
        "sinh" => ("sinh", false),
        "cosh" => ("cosh", false),
        "tanh" => ("tanh", false),
        "coth" => ("coth", false),
        "ln" => ("ln", false),
        "log" => ("log", false),
        "lg" => ("lg", false),
        "exp" => ("exp", false),
        "lim" => ("lim", true),
        "limsup" => ("lim sup", true),
        "liminf" => ("lim inf", true),
        "max" => ("max", true),
        "min" => ("min", true),
        "sup" => ("sup", true),
        "inf" => ("inf", true),
        "det" => ("det", true),
        "gcd" => ("gcd", true),
        "lcm" => ("lcm", false),
        "mod" => ("mod", false),
        "bmod" => ("mod", false),
        "deg" => ("deg", false),
        "arg" => ("arg", false),
        "dim" => ("dim", false),
        "ker" => ("ker", false),
        "hom" => ("hom", false),
        "Pr" => ("Pr", true),
        "rank" => ("rank", false),
        "tr" => ("tr", false),
        "diag" => ("diag", false),
        "sgn" => ("sgn", false),
        "Re" => ("Re", false),
        "Im" => ("Im", false),
        _ => return None,
    })
}

fn lookup_accent(cmd: &str) -> Option<AccentKind> {
    Some(match cmd {
        "hat" => AccentKind::Hat,
        "widehat" => AccentKind::WideHat,
        "bar" => AccentKind::Bar,
        "overline" => AccentKind::Overline,
        "underline" => AccentKind::Underline,
        "vec" => AccentKind::Vec,
        "tilde" => AccentKind::Tilde,
        "widetilde" => AccentKind::WideTilde,
        "dot" => AccentKind::Dot,
        "ddot" => AccentKind::DDot,
        "overbrace" => AccentKind::Overbrace,
        "underbrace" => AccentKind::Underbrace,
        _ => return None,
    })
}

fn map_mathbb(ch: char) -> char {
    match ch {
        'R' => 'ℝ',
        'N' => 'ℕ',
        'Z' => 'ℤ',
        'Q' => 'ℚ',
        'C' => 'ℂ',
        'E' => '𝔼',
        'P' => 'ℙ',
        'H' => 'ℍ',
        'F' => '𝔽',
        'K' => '𝕂',
        'I' => '𝕀',
        'T' => '𝕋',
        'A' => '𝔸',
        'B' => '𝔹',
        'D' => '𝔻',
        'G' => '𝔾',
        'J' => '𝕁',
        'L' => '𝕃',
        'M' => '𝕄',
        'O' => '𝕆',
        'S' => '𝕊',
        'U' => '𝕌',
        'V' => '𝕍',
        'W' => '𝕎',
        'X' => '𝕏',
        'Y' => '𝕐',
        '1' => '𝟙',
        other => other,
    }
}

fn map_mathcal(ch: char) -> char {
    match ch {
        'A' => '𝒜',
        'B' => 'ℬ',
        'C' => '𝒞',
        'D' => '𝒟',
        'E' => 'ℰ',
        'F' => 'ℱ',
        'G' => '𝒢',
        'H' => 'ℋ',
        'I' => 'ℐ',
        'J' => '𝒥',
        'K' => '𝒦',
        'L' => 'ℒ',
        'M' => 'ℳ',
        'N' => '𝒩',
        'O' => '𝒪',
        'P' => '𝒫',
        'Q' => '𝒬',
        'R' => 'ℛ',
        'S' => '𝒮',
        'T' => '𝒯',
        'U' => '𝒰',
        'V' => '𝒱',
        'W' => '𝒲',
        'X' => '𝒳',
        'Y' => '𝒴',
        'Z' => '𝒵',
        other => other,
    }
}

fn negate_symbol(text: &str) -> Option<&'static str> {
    Some(match text {
        "=" => "≠",
        "≡" => "≢",
        "∈" => "∉",
        "⊂" => "⊄",
        "⊆" => "⊈",
        "⊃" => "⊅",
        "⊇" => "⊉",
        "<" => "≮",
        ">" => "≯",
        "≤" => "≰",
        "≥" => "≱",
        "≈" => "≉",
        "∼" => "≁",
        "≅" => "≇",
        "∃" => "∄",
        "∣" => "∤",
        "∥" => "∦",
        _ => return None,
    })
}

fn lookup_matrix_kind(env: &str) -> MatrixKind {
    match env {
        "pmatrix" => MatrixKind::Paren,
        "bmatrix" => MatrixKind::Bracket,
        "Bmatrix" => MatrixKind::Brace,
        "vmatrix" => MatrixKind::Bar,
        "Vmatrix" => MatrixKind::DoubleBar,
        "cases" | "dcases" | "rcases" => MatrixKind::Cases,
        "aligned" | "align" | "align*" | "split" | "flalign" | "flalign*" | "eqnarray"
        | "eqnarray*" => MatrixKind::Aligned,
        "gather" | "gather*" | "gathered" => MatrixKind::Gather,
        "array" => MatrixKind::Array,
        _ => MatrixKind::Plain,
    }
}

// ---------------------------------------------------------------------------
// Recursive-descent LaTeX parser
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Parser<'a> {
    input: &'a str,
    pos: usize,
}

fn parse_latex_lines(input: &str) -> Vec<Atom> {
    let mut parser = Parser { input, pos: 0 };
    let mut lines = Vec::new();
    loop {
        let row = parser.parse_sequence(0, StopAt::LineBreak);
        lines.push(row);
        if parser.peek_str("\\\\") {
            parser.pos += 2;
            parser.skip_optional_bracket_arg();
            continue;
        }
        break;
    }
    if lines.len() > 1 {
        while lines.last().is_some_and(Atom::is_empty_row) {
            lines.pop();
        }
    }
    lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopAt {
    Eof,
    Brace,
    Right,
    LineBreak,
    EnvCell,
}

impl<'a> Parser<'a> {
    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.input.len()
    }

    fn peek_char(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn peek_str(&self, s: &str) -> bool {
        self.rest().starts_with(s)
    }

    fn bump_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek_char() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else if ch == '%' {
                // Skip LaTeX comment to end of line.
                while let Some(c) = self.bump_char() {
                    if c == '\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn read_command_name(&mut self) -> &'a str {
        // Assumes the leading '\\' has already been consumed.
        let start = self.pos;
        let Some(first) = self.peek_char() else {
            return "";
        };
        if first.is_ascii_alphabetic() {
            while let Some(ch) = self.peek_char() {
                if ch.is_ascii_alphabetic() {
                    self.pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            // Optional trailing `*` on starred envs/commands like `\operatorname*`
            if self.peek_char() == Some('*') {
                self.pos += 1;
            }
        } else {
            self.pos += first.len_utf8();
        }
        &self.input[start..self.pos]
    }

    fn read_raw_brace_group(&mut self) -> String {
        self.skip_ws();
        if self.peek_char() != Some('{') {
            return self
                .bump_char()
                .map(|c| c.to_string())
                .unwrap_or_default();
        }
        self.pos += 1;
        let mut depth = 1usize;
        let mut out = String::new();
        while let Some(ch) = self.bump_char() {
            if ch == '\\' {
                if let Some(next) = self.bump_char() {
                    match next {
                        '{' | '}' | '%' | '$' | '_' | '#' | '&' => out.push(next),
                        '\\' => out.push(' '),
                        ' ' => out.push(' '),
                        _ => {
                            out.push('\\');
                            out.push(next);
                        }
                    }
                }
            } else if ch == '{' {
                depth += 1;
                out.push(ch);
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
                out.push(ch);
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn read_optional_bracket_raw(&mut self) -> Option<String> {
        self.skip_ws();
        if self.peek_char() != Some('[') {
            return None;
        }
        self.pos += 1;
        let start = self.pos;
        let mut depth = 1usize;
        while let Some(ch) = self.bump_char() {
            if ch == '[' {
                depth += 1;
            } else if ch == ']' {
                depth -= 1;
                if depth == 0 {
                    return Some(self.input[start..self.pos - 1].to_owned());
                }
            }
        }
        Some(self.input[start..self.pos].to_owned())
    }

    fn skip_optional_bracket_arg(&mut self) {
        let _ = self.read_optional_bracket_raw();
    }

    fn parse_delim(&mut self) -> DelimKind {
        self.skip_ws();
        match self.peek_char() {
            Some('(') => {
                self.pos += 1;
                DelimKind::Paren
            }
            Some(')') => {
                self.pos += 1;
                DelimKind::Paren
            }
            Some('[') | Some(']') => {
                self.pos += 1;
                DelimKind::Bracket
            }
            Some('{') | Some('}') => {
                self.pos += 1;
                DelimKind::Brace
            }
            Some('|') => {
                self.pos += 1;
                DelimKind::Bar
            }
            Some('.') => {
                self.pos += 1;
                DelimKind::None
            }
            Some('\\') => {
                let save = self.pos;
                self.pos += 1;
                let cmd = self.read_command_name();
                match cmd {
                    "{" | "}" | "lbrace" | "rbrace" => DelimKind::Brace,
                    "[" | "]" | "lbrack" | "rbrack" => DelimKind::Bracket,
                    "|" | "Vert" | "lVert" | "rVert" => DelimKind::DoubleBar,
                    "lvert" | "rvert" => DelimKind::Bar,
                    "langle" | "rangle" => DelimKind::Angle,
                    "lfloor" | "rfloor" => DelimKind::Floor,
                    "lceil" | "rceil" => DelimKind::Ceil,
                    _ => {
                        self.pos = save;
                        DelimKind::None
                    }
                }
            }
            _ => DelimKind::None,
        }
    }

    fn parse_sequence(&mut self, depth: usize, stop: StopAt) -> Atom {
        if depth > MAX_PARSE_DEPTH {
            return Atom::Row(Vec::new());
        }
        let mut items: Vec<Atom> = Vec::new();
        loop {
            self.skip_ws();
            if self.is_eof() {
                break;
            }
            match stop {
                StopAt::Brace if self.peek_char() == Some('}') => {
                    self.pos += 1;
                    break;
                }
                StopAt::LineBreak if self.peek_str("\\\\") => break,
                StopAt::EnvCell => {
                    if self.peek_char() == Some('&')
                        || self.peek_str("\\\\")
                        || self.peek_str("\\end")
                    {
                        break;
                    }
                }
                StopAt::Right if self.peek_str("\\right") => {
                    // Check word boundary so e.g. `\rightarrow` is not treated as `\right`.
                    let after = &self.rest()["\\right".len()..];
                    if !after.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                        break;
                    }
                }
                _ => {}
            }

            if self.peek_char() == Some('}') {
                // Stray closing brace outside a group: skip safely.
                self.pos += 1;
                continue;
            }

            let Some(atom) = self.parse_scripted_atom(depth, &items) else {
                // Safety: always advance if nothing matched to prevent infinite loops.
                if self.bump_char().is_none() {
                    break;
                }
                continue;
            };
            items.push(atom);
        }

        if items.len() == 1 {
            items.pop().unwrap()
        } else {
            Atom::Row(items)
        }
    }

    fn parse_scripted_atom(&mut self, depth: usize, prev_items: &[Atom]) -> Option<Atom> {
        let mut base = self.parse_primary(depth, prev_items)?;
        let mut sub: Option<Box<Atom>> = None;
        let mut sup: Option<Box<Atom>> = None;

        loop {
            self.skip_ws();
            if self.peek_str("\\limits")
                && !self.rest()["\\limits".len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
            {
                self.pos += "\\limits".len();
                continue;
            }
            if self.peek_str("\\nolimits")
                && !self.rest()["\\nolimits".len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
            {
                self.pos += "\\nolimits".len();
                continue;
            }
            match self.peek_char() {
                Some('_') => {
                    self.pos += 1;
                    let arg = self.parse_arg(depth + 1);
                    sub = Some(Box::new(arg));
                }
                Some('^') => {
                    self.pos += 1;
                    let arg = self.parse_arg(depth + 1);
                    sup = Some(Box::new(arg));
                }
                _ => break,
            }
        }

        if sub.is_some() || sup.is_some() {
            base = match base {
                Atom::BigOp {
                    kind,
                    sym,
                    sub: None,
                    sup: None,
                } => Atom::BigOp {
                    kind,
                    sym,
                    sub,
                    sup,
                },
                Atom::Op { text, limits: true } => Atom::BigOp {
                    kind: BigOpKind::Other,
                    sym: text,
                    sub,
                    sup,
                },
                other => Atom::Scripts {
                    base: Box::new(other),
                    sub,
                    sup,
                },
            };
        }

        Some(base)
    }

    fn parse_arg(&mut self, depth: usize) -> Atom {
        if depth > MAX_PARSE_DEPTH {
            return Atom::Row(Vec::new());
        }
        self.skip_ws();
        if self.peek_char() == Some('{') {
            self.pos += 1;
            return self.parse_sequence(depth, StopAt::Brace);
        }
        // Single-token TeX argument (e.g. `\frac12`, `x^2`, `\sqrt x`).
        if let Some(ch) = self.peek_char()
            && ch.is_ascii_digit()
        {
            self.pos += ch.len_utf8();
            return Atom::Number(ch.to_string());
        }
        self.parse_primary(depth, &[])
            .unwrap_or_else(|| Atom::Row(Vec::new()))
    }

    fn parse_primary(&mut self, depth: usize, prev_items: &[Atom]) -> Option<Atom> {
        if depth > MAX_PARSE_DEPTH {
            return None;
        }
        self.skip_ws();
        let ch = self.peek_char()?;

        match ch {
            '{' => {
                self.pos += 1;
                Some(self.parse_sequence(depth + 1, StopAt::Brace))
            }
            '\\' => self.parse_command(depth),
            '_' | '^' => {
                // Leading script without base (e.g. malformed `^2` or `{}_i`).
                Some(Atom::Row(Vec::new()))
            }
            '0'..='9' => {
                let start = self.pos;
                while let Some(c) = self.peek_char() {
                    if c.is_ascii_digit() {
                        self.pos += 1;
                    } else if c == '.'
                        && self.rest().as_bytes().get(1).is_some_and(u8::is_ascii_digit)
                    {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                Some(Atom::Number(self.input[start..self.pos].to_owned()))
            }
            'a'..='z' | 'A'..='Z' => {
                self.pos += 1;
                Some(Atom::Symbol {
                    text: ch.to_string(),
                    italic: true,
                    bold: false,
                    spacing: Spacing::Ord,
                    font: FontKind::Text,
                })
            }
            '-' => {
                self.pos += 1;
                let prev_spacing = prev_items.last().map(Atom::spacing);
                let is_unary = matches!(
                    prev_spacing,
                    None | Some(Spacing::Open | Spacing::Rel | Spacing::Bin | Spacing::Punct)
                );
                Some(Atom::Symbol {
                    text: "−".to_owned(),
                    italic: false,
                    bold: false,
                    spacing: if is_unary { Spacing::Ord } else { Spacing::Bin },
                    font: FontKind::Text,
                })
            }
            '+' => {
                self.pos += 1;
                let prev_spacing = prev_items.last().map(Atom::spacing);
                let is_unary = matches!(
                    prev_spacing,
                    None | Some(Spacing::Open | Spacing::Rel | Spacing::Bin | Spacing::Punct)
                );
                Some(Atom::Symbol {
                    text: "+".to_owned(),
                    italic: false,
                    bold: false,
                    spacing: if is_unary { Spacing::Ord } else { Spacing::Bin },
                    font: FontKind::Text,
                })
            }
            '=' | '<' | '>' => {
                self.pos += 1;
                Some(Atom::Symbol {
                    text: ch.to_string(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Rel,
                    font: FontKind::Text,
                })
            }
            '(' | '[' => {
                self.pos += 1;
                Some(Atom::Symbol {
                    text: ch.to_string(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Open,
                    font: FontKind::Text,
                })
            }
            ')' | ']' => {
                self.pos += 1;
                Some(Atom::Symbol {
                    text: ch.to_string(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Close,
                    font: FontKind::Text,
                })
            }
            ',' | ';' => {
                self.pos += 1;
                Some(Atom::Symbol {
                    text: ch.to_string(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Punct,
                    font: FontKind::Text,
                })
            }
            ':' => {
                self.pos += 1;
                Some(Atom::Symbol {
                    text: ":".to_owned(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Rel,
                    font: FontKind::Text,
                })
            }
            '|' => {
                self.pos += 1;
                Some(Atom::Symbol {
                    text: "|".to_owned(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Ord,
                    font: FontKind::Text,
                })
            }
            '~' => {
                self.pos += 1;
                Some(Atom::Space(0.3))
            }
            '\'' => {
                self.pos += 1;
                Some(Atom::Symbol {
                    text: "′".to_owned(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Ord,
                    font: FontKind::Text,
                })
            }
            other => {
                self.pos += other.len_utf8();
                Some(Atom::Symbol {
                    text: other.to_string(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Ord,
                    font: FontKind::Text,
                })
            }
        }
    }

    fn parse_command(&mut self, depth: usize) -> Option<Atom> {
        self.pos += 1; // consume '\\'
        let cmd = self.read_command_name();
        if cmd.is_empty() {
            return Some(Atom::Space(0.0));
        }

        // Spacing & escaped punctuation commands.
        match cmd {
            " " => return Some(Atom::Space(0.28)),
            "," => return Some(Atom::Space(0.16)),
            ":" | ">" => return Some(Atom::Space(0.22)),
            ";" => return Some(Atom::Space(0.28)),
            "!" => return Some(Atom::Space(-0.12)),
            "%" | "_" | "$" | "#" | "&" => {
                return Some(Atom::Text {
                    text: cmd.to_owned(),
                    bold: false,
                    italic: false,
                    font: FontKind::Text,
                });
            }
            "{" => {
                return Some(Atom::Symbol {
                    text: "{".to_owned(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Open,
                    font: FontKind::Text,
                });
            }
            "}" => {
                return Some(Atom::Symbol {
                    text: "}".to_owned(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Close,
                    font: FontKind::Text,
                });
            }
            "|" => {
                return Some(Atom::Symbol {
                    text: "‖".to_owned(),
                    italic: false,
                    bold: false,
                    spacing: Spacing::Ord,
                    font: FontKind::Math,
                });
            }
            "\\" => {
                self.skip_optional_bracket_arg();
                return Some(Atom::Space(0.5));
            }
            // Fractions & binomials
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let num = self.parse_arg(depth + 1);
                let den = self.parse_arg(depth + 1);
                return Some(Atom::Frac {
                    num: Box::new(num),
                    den: Box::new(den),
                    rule: true,
                });
            }
            "binom" | "dbinom" | "tbinom" => {
                let num = self.parse_arg(depth + 1);
                let den = self.parse_arg(depth + 1);
                return Some(Atom::Delim {
                    left: DelimKind::Paren,
                    right: DelimKind::Paren,
                    body: Box::new(Atom::Frac {
                        num: Box::new(num),
                        den: Box::new(den),
                        rule: false,
                    }),
                });
            }
            // Radical
            "sqrt" => {
                self.skip_ws();
                let index = if self.peek_char() == Some('[') {
                    self.pos += 1;
                    let start = self.pos;
                    let mut bdepth = 1usize;
                    while let Some(c) = self.bump_char() {
                        if c == '[' {
                            bdepth += 1;
                        } else if c == ']' {
                            bdepth -= 1;
                            if bdepth == 0 {
                                break;
                            }
                        }
                    }
                    let end = if bdepth == 0 { self.pos - 1 } else { self.pos };
                    let idx_src = &self.input[start..end];
                    let mut sub_parser = Parser {
                        input: idx_src,
                        pos: 0,
                    };
                    let idx_atom = sub_parser.parse_sequence(depth + 1, StopAt::Eof);
                    Some(Box::new(idx_atom))
                } else {
                    None
                };
                let body = self.parse_arg(depth + 1);
                return Some(Atom::Sqrt {
                    index,
                    body: Box::new(body),
                });
            }
            // Auto-scaled delimiters
            "left" => {
                let left = self.parse_delim();
                let body = self.parse_sequence(depth + 1, StopAt::Right);
                let right = if self.peek_str("\\right") {
                    self.pos += "\\right".len();
                    self.parse_delim()
                } else {
                    DelimKind::None
                };
                return Some(Atom::Delim {
                    left,
                    right,
                    body: Box::new(body),
                });
            }
            "right" => {
                // Stray `\right` without matching `\left`: consume delim safely.
                let _ = self.parse_delim();
                return Some(Atom::Row(Vec::new()));
            }
            // Sizing modifiers (ignored cleanly)
            "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr" | "biggl"
            | "biggr" | "Biggl" | "Biggr" | "displaystyle" | "textstyle" | "scriptstyle"
            | "scriptscriptstyle" | "limits" | "nolimits" | "middle" | "nonumber" | "notag" => {
                return Some(Atom::Space(0.0));
            }
            // Color / style annotations
            "color" | "textcolor" | "label" => {
                let _ = self.read_raw_brace_group();
                return Some(Atom::Space(0.0));
            }
            // Boxed formula
            "boxed" => {
                let inner = self.parse_arg(depth + 1);
                return Some(Atom::Boxed(Box::new(inner)));
            }
            // Environments (matrices, cases, aligned, ...)
            "begin" => {
                let env = self.read_raw_brace_group();
                return Some(self.parse_environment(&env, depth + 1));
            }
            "end" => {
                let _ = self.read_raw_brace_group();
                return Some(Atom::Row(Vec::new()));
            }
            // Text & font styles
            "text" | "textrm" | "mathrm" | "operatorname" | "operatorname*" | "mbox" | "mathsf"
            | "mathtt" => {
                let raw = self.read_raw_brace_group();
                return Some(Atom::Text {
                    text: raw,
                    bold: false,
                    italic: false,
                    font: FontKind::Text,
                });
            }
            "mathbf" | "textbf" | "boldsymbol" | "bm" | "mathbfit" => {
                let raw = self.read_raw_brace_group();
                return Some(Atom::Text {
                    text: raw,
                    bold: true,
                    italic: matches!(cmd, "boldsymbol" | "bm" | "mathbfit"),
                    font: FontKind::Text,
                });
            }
            "mathit" | "textit" | "emph" => {
                let raw = self.read_raw_brace_group();
                return Some(Atom::Text {
                    text: raw,
                    bold: false,
                    italic: true,
                    font: FontKind::Text,
                });
            }
            "mathbb" => {
                let raw = self.read_raw_brace_group();
                let mapped: String = raw.chars().map(map_mathbb).collect();
                return Some(Atom::Text {
                    text: mapped,
                    bold: false,
                    italic: false,
                    font: FontKind::Math,
                });
            }
            "mathcal" | "mathscr" => {
                let raw = self.read_raw_brace_group();
                let mapped: String = raw.chars().map(map_mathcal).collect();
                return Some(Atom::Text {
                    text: mapped,
                    bold: false,
                    italic: false,
                    font: FontKind::Math,
                });
            }
            "mathfrak" => {
                let raw = self.read_raw_brace_group();
                return Some(Atom::Text {
                    text: raw,
                    bold: true,
                    italic: false,
                    font: FontKind::Text,
                });
            }
            "pmod" => {
                let inner = self.parse_arg(depth + 1);
                return Some(Atom::Row(vec![
                    Atom::Space(0.45),
                    Atom::Symbol {
                        text: "(".to_owned(),
                        italic: false,
                        bold: false,
                        spacing: Spacing::Open,
                        font: FontKind::Text,
                    },
                    Atom::Op {
                        text: "mod".to_owned(),
                        limits: false,
                    },
                    Atom::Space(0.18),
                    inner,
                    Atom::Symbol {
                        text: ")".to_owned(),
                        italic: false,
                        bold: false,
                        spacing: Spacing::Close,
                        font: FontKind::Text,
                    },
                ]));
            }
            "not" => {
                if let Some(next) = self.parse_primary(depth + 1, &[]) {
                    if let Atom::Symbol {
                        ref text, spacing, ..
                    } = next
                        && let Some(neg) = negate_symbol(text)
                    {
                        return Some(Atom::Symbol {
                            text: neg.to_owned(),
                            italic: false,
                            bold: false,
                            spacing,
                            font: FontKind::Math,
                        });
                    }
                    return Some(Atom::Row(vec![
                        Atom::Symbol {
                            text: "̸".to_owned(),
                            italic: false,
                            bold: false,
                            spacing: Spacing::Ord,
                            font: FontKind::Text,
                        },
                        next,
                    ]));
                }
                return Some(Atom::Row(Vec::new()));
            }
            _ => {}
        }

        if let Some(kind) = lookup_accent(cmd) {
            let body = self.parse_arg(depth + 1);
            return Some(Atom::Accent {
                kind,
                body: Box::new(body),
            });
        }

        if let Some((kind, sym)) = lookup_big_op(cmd) {
            return Some(Atom::BigOp {
                kind,
                sym: sym.to_owned(),
                sub: None,
                sup: None,
            });
        }

        if let Some((name, limits)) = lookup_named_op(cmd) {
            return Some(Atom::Op {
                text: name.to_owned(),
                limits,
            });
        }

        if let Some(spec) = lookup_symbol(cmd) {
            return Some(Atom::Symbol {
                text: spec.text.to_owned(),
                italic: spec.italic,
                bold: false,
                spacing: spec.spacing,
                font: spec.font,
            });
        }

        // Unknown command: preserve visibly without panicking.
        Some(Atom::Text {
            text: format!("\\{cmd}"),
            bold: false,
            italic: false,
            font: FontKind::Text,
        })
    }

    fn parse_environment(&mut self, env: &str, depth: usize) -> Atom {
        let kind = lookup_matrix_kind(env);
        // Consume optional alignment/column specs like `[t]` or `{cc|c}`.
        self.skip_optional_bracket_arg();
        if env == "array" || env == "tabular" {
            self.skip_ws();
            if self.peek_char() == Some('{') {
                let _ = self.read_raw_brace_group();
            }
        }

        let mut rows: Vec<Vec<Atom>> = Vec::new();
        let mut current_row: Vec<Atom> = Vec::new();

        loop {
            let cell = self.parse_sequence(depth, StopAt::EnvCell);
            current_row.push(cell);
            self.skip_ws();

            if self.peek_char() == Some('&') {
                self.pos += 1;
                continue;
            }
            if self.peek_str("\\\\") {
                self.pos += 2;
                self.skip_optional_bracket_arg();
                rows.push(std::mem::take(&mut current_row));
                continue;
            }
            if self.peek_str("\\end") {
                self.pos += "\\end".len();
                let _ = self.read_raw_brace_group();
                break;
            }
            if self.is_eof() {
                break;
            }
        }

        if !current_row.is_empty() && !(current_row.len() == 1 && current_row[0].is_empty_row()) {
            rows.push(current_row);
        }

        Atom::Matrix { rows, kind }
    }
}

// ---------------------------------------------------------------------------
// Inline Pango renderer (100% guaranteed valid XML)
// ---------------------------------------------------------------------------

fn render_atom_to_pango(atom: &Atom, out: &mut String) {
    match atom {
        Atom::Symbol {
            text,
            italic,
            bold,
            spacing,
            ..
        } => {
            if matches!(spacing, Spacing::Rel) && !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            } else if matches!(spacing, Spacing::Bin)
                && !out.is_empty()
                && !out.ends_with(' ')
                && !out.ends_with('(')
                && !out.ends_with('[')
                && !out.ends_with('{')
            {
                out.push(' ');
            }

            let escaped = glib::markup_escape_text(text);
            if *bold && *italic {
                out.push_str("<b><i>");
                out.push_str(&escaped);
                out.push_str("</i></b>");
            } else if *bold {
                out.push_str("<b>");
                out.push_str(&escaped);
                out.push_str("</b>");
            } else if *italic {
                out.push_str("<i>");
                out.push_str(&escaped);
                out.push_str("</i>");
            } else {
                out.push_str(&escaped);
            }

            if matches!(spacing, Spacing::Rel | Spacing::Bin | Spacing::Punct) {
                out.push(' ');
            }
        }
        Atom::Number(n) => {
            out.push_str(&glib::markup_escape_text(n));
        }
        Atom::Text {
            text, bold, italic, ..
        } => {
            let escaped = glib::markup_escape_text(text);
            if *bold && *italic {
                out.push_str("<b><i>");
                out.push_str(&escaped);
                out.push_str("</i></b>");
            } else if *bold {
                out.push_str("<b>");
                out.push_str(&escaped);
                out.push_str("</b>");
            } else if *italic {
                out.push_str("<i>");
                out.push_str(&escaped);
                out.push_str("</i>");
            } else {
                out.push_str(&escaped);
            }
        }
        Atom::Op { text, .. } => {
            out.push_str(&glib::markup_escape_text(text));
        }
        Atom::Row(items) => {
            for (idx, item) in items.iter().enumerate() {
                if idx > 0
                    && matches!(items[idx - 1], Atom::Op { .. })
                    && !matches!(item, Atom::Symbol { spacing: Spacing::Open, .. } | Atom::Space(_))
                    && !out.ends_with(' ')
                {
                    out.push(' ');
                }
                render_atom_to_pango(item, out);
            }
            trim_trailing_space_if_before_punct(out);
        }
        Atom::Frac { num, den, rule } => {
            if !*rule {
                out.push('(');
                render_atom_to_pango(num, out);
                out.push_str(" choose ");
                render_atom_to_pango(den, out);
                out.push(')');
                return;
            }
            if num.is_simple_inline() {
                render_atom_to_pango(num, out);
            } else {
                out.push('(');
                render_atom_to_pango(num, out);
                out.push(')');
            }
            out.push('/');
            if den.is_simple_inline() {
                render_atom_to_pango(den, out);
            } else {
                out.push('(');
                render_atom_to_pango(den, out);
                out.push(')');
            }
        }
        Atom::Sqrt { index, body } => {
            if let Some(idx) = index {
                out.push_str(PANGO_SUP_OPEN);
                render_atom_to_pango(idx, out);
                out.push_str("</span>");
            }
            out.push('√');
            if body.is_simple_inline() {
                render_atom_to_pango(body, out);
            } else {
                out.push('(');
                render_atom_to_pango(body, out);
                out.push(')');
            }
        }
        Atom::Scripts { base, sub, sup } => {
            render_atom_to_pango(base, out);
            if let Some(s) = sub {
                out.push_str(PANGO_SUB_OPEN);
                render_atom_to_pango(s, out);
                out.push_str("</span>");
            }
            if let Some(p) = sup {
                out.push_str(PANGO_SUP_OPEN);
                render_atom_to_pango(p, out);
                out.push_str("</span>");
            }
        }
        Atom::BigOp { sym, sub, sup, .. } => {
            out.push_str(&glib::markup_escape_text(sym));
            if let Some(s) = sub {
                out.push_str(PANGO_SUB_OPEN);
                render_atom_to_pango(s, out);
                out.push_str("</span>");
            }
            if let Some(p) = sup {
                out.push_str(PANGO_SUP_OPEN);
                render_atom_to_pango(p, out);
                out.push_str("</span>");
            }
        }
        Atom::Delim { left, right, body } => {
            out.push_str(delim_left_str(*left));
            render_atom_to_pango(body, out);
            out.push_str(delim_right_str(*right));
        }
        Atom::Matrix { rows, kind } => {
            let (l, r) = kind.delims();
            out.push_str(delim_left_str(l));
            for (r_idx, row) in rows.iter().enumerate() {
                if r_idx > 0 {
                    out.push_str("; ");
                }
                for (c_idx, cell) in row.iter().enumerate() {
                    if c_idx > 0 {
                        out.push_str(if matches!(kind, MatrixKind::Aligned | MatrixKind::Cases) {
                            " "
                        } else {
                            ", "
                        });
                    }
                    render_atom_to_pango(cell, out);
                }
            }
            out.push_str(delim_right_str(r));
        }
        Atom::Accent { kind, body } => {
            let combining = match kind {
                AccentKind::Hat | AccentKind::WideHat => Some('\u{0302}'),
                AccentKind::Bar | AccentKind::Overline => Some('\u{0304}'),
                AccentKind::Underline => Some('\u{0332}'),
                AccentKind::Vec => Some('\u{20D7}'),
                AccentKind::Tilde | AccentKind::WideTilde => Some('\u{0303}'),
                AccentKind::Dot => Some('\u{0307}'),
                AccentKind::DDot => Some('\u{0308}'),
                AccentKind::Overbrace | AccentKind::Underbrace => None,
            };
            if let Some(comb) = combining {
                if let Some(plain_char) = extract_single_accent_target(body) {
                    let mut s = String::new();
                    s.push(plain_char);
                    s.push(comb);
                    let escaped = glib::markup_escape_text(&s);
                    if plain_char.is_ascii_alphabetic() {
                        out.push_str("<i>");
                        out.push_str(&escaped);
                        out.push_str("</i>");
                    } else {
                        out.push_str(&escaped);
                    }
                    return;
                }
            }
            render_atom_to_pango(body, out);
            if let Some(comb) = combining {
                out.push(comb);
            }
        }
        Atom::Boxed(body) => {
            out.push('[');
            render_atom_to_pango(body, out);
            out.push(']');
        }
        Atom::Space(em) => {
            if *em >= 0.2 {
                if !out.ends_with(' ') {
                    out.push(' ');
                }
            } else if *em >= 0.1 {
                out.push('\u{2009}'); // thin space
            }
        }
    }
}

fn trim_trailing_space_if_before_punct(out: &mut String) {
    // Keep spaces clean when a row finishes with nothing trailing.
    if out.ends_with("  ") {
        while out.ends_with("  ") {
            out.pop();
        }
    }
}

fn extract_single_accent_target(atom: &Atom) -> Option<char> {
    match atom {
        Atom::Symbol { text, .. } | Atom::Text { text, .. } => {
            let mut chars = text.chars();
            let ch = chars.next()?;
            chars.next().is_none().then_some(ch)
        }
        Atom::Row(v) if v.len() == 1 => extract_single_accent_target(&v[0]),
        _ => None,
    }
}

fn delim_left_str(kind: DelimKind) -> &'static str {
    match kind {
        DelimKind::None => "",
        DelimKind::Paren => "(",
        DelimKind::Bracket => "[",
        DelimKind::Brace => "{",
        DelimKind::Bar => "|",
        DelimKind::DoubleBar => "‖",
        DelimKind::Angle => "⟨",
        DelimKind::Floor => "⌊",
        DelimKind::Ceil => "⌈",
    }
}

fn delim_right_str(kind: DelimKind) -> &'static str {
    match kind {
        DelimKind::None => "",
        DelimKind::Paren => ")",
        DelimKind::Bracket => "]",
        DelimKind::Brace => "}",
        DelimKind::Bar => "|",
        DelimKind::DoubleBar => "‖",
        DelimKind::Angle => "⟩",
        DelimKind::Floor => "⌋",
        DelimKind::Ceil => "⌉",
    }
}

// ---------------------------------------------------------------------------
// 2D Box layout engine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct LayoutBox {
    width: f64,
    ascent: f64,
    descent: f64,
    spacing: Spacing,
    content: BoxContent,
}

impl LayoutBox {
    fn height(&self) -> f64 {
        self.ascent + self.descent
    }

    fn empty() -> Self {
        Self {
            width: 0.0,
            ascent: 0.0,
            descent: 0.0,
            spacing: Spacing::Ord,
            content: BoxContent::Empty,
        }
    }
}

#[derive(Debug, Clone)]
enum BoxContent {
    Empty,
    Text {
        text: String,
        font_size: f64,
        italic: bool,
        bold: bool,
        font: FontKind,
        x_offset: f64,
    },
    Row(Vec<(f64, LayoutBox)>),
    Frac {
        num: Box<LayoutBox>,
        num_x: f64,
        num_y: f64,
        den: Box<LayoutBox>,
        den_x: f64,
        den_y: f64,
        rule: bool,
        rule_y: f64,
        rule_thickness: f64,
    },
    Sqrt {
        body: Box<LayoutBox>,
        body_x: f64,
        index: Option<(Box<LayoutBox>, f64, f64)>,
        rad_x: f64,
        rad_w: f64,
        top_y: f64,
        bottom_y: f64,
        stroke_w: f64,
    },
    Scripts {
        base: Box<LayoutBox>,
        sub: Option<(Box<LayoutBox>, f64, f64)>,
        sup: Option<(Box<LayoutBox>, f64, f64)>,
    },
    BigOp {
        kind: BigOpKind,
        sym: String,
        sym_font_size: f64,
        sym_x: f64,
        sym_y: f64,
        sym_w: f64,
        sym_top: f64,
        sym_bottom: f64,
        sub: Option<(Box<LayoutBox>, f64, f64)>,
        sup: Option<(Box<LayoutBox>, f64, f64)>,
    },
    Delim {
        left: DelimKind,
        right: DelimKind,
        body: Box<LayoutBox>,
        body_x: f64,
        left_w: f64,
        right_w: f64,
        top_y: f64,
        bottom_y: f64,
        stroke_w: f64,
    },
    Matrix {
        cells: Vec<(f64, f64, LayoutBox)>,
        left: DelimKind,
        right: DelimKind,
        left_w: f64,
        right_w: f64,
        top_y: f64,
        bottom_y: f64,
        stroke_w: f64,
    },
    Accent {
        kind: AccentKind,
        body: Box<LayoutBox>,
        stroke_w: f64,
        accent_y: f64,
    },
    Boxed {
        body: Box<LayoutBox>,
        pad_x: f64,
        stroke_w: f64,
    },
}

fn select_font(cx: &cairo::Context, font: FontKind, italic: bool, bold: bool, size: f64) {
    let family = match font {
        FontKind::Text => TEXT_FONT_FAMILY,
        FontKind::Math => MATH_FONT_FAMILY,
    };
    let slant = if italic {
        cairo::FontSlant::Italic
    } else {
        cairo::FontSlant::Normal
    };
    let weight = if bold {
        cairo::FontWeight::Bold
    } else {
        cairo::FontWeight::Normal
    };
    cx.select_font_face(family, slant, weight);
    cx.set_font_size(size);
}

fn script_font_size(fs: f64, depth: usize) -> f64 {
    let scale = match depth {
        0 => 0.72,
        1 => 0.62,
        _ => 0.56,
    };
    (fs * scale).max(MIN_FONT_SIZE)
}

fn math_axis(fs: f64) -> f64 {
    fs * 0.27
}

fn inter_atom_space(prev: Spacing, next: Spacing, fs: f64) -> f64 {
    match (prev, next) {
        (_, Spacing::Close) | (Spacing::Open, _) => 0.0,
        (Spacing::Rel, _) | (_, Spacing::Rel) => fs * 0.26,
        (Spacing::Bin, _) | (_, Spacing::Bin) => fs * 0.20,
        (Spacing::Punct, _) => fs * 0.16,
        (Spacing::Op, Spacing::Ord | Spacing::Open | Spacing::Op) => fs * 0.14,
        _ => fs * 0.025,
    }
}

fn delim_width(kind: DelimKind, height: f64, fs: f64) -> f64 {
    match kind {
        DelimKind::None => 0.0,
        DelimKind::Bar => (fs * 0.22).max(4.0),
        DelimKind::DoubleBar => (fs * 0.36).max(6.5),
        DelimKind::Paren | DelimKind::Bracket | DelimKind::Floor | DelimKind::Ceil => {
            (fs * 0.34 + (height - fs).max(0.0) * 0.08).min(fs * 0.85)
        }
        DelimKind::Brace | DelimKind::Angle => {
            (fs * 0.42 + (height - fs).max(0.0) * 0.10).min(fs * 0.95)
        }
    }
}

fn measure_text_box(
    cx: &cairo::Context,
    text: &str,
    font_size: f64,
    italic: bool,
    bold: bool,
    font: FontKind,
    spacing: Spacing,
) -> LayoutBox {
    if text.is_empty() {
        return LayoutBox::empty();
    }
    select_font(cx, font, italic, bold, font_size);
    let (x_bearing, y_bearing, ext_w, ext_h, x_advance) = match cx.text_extents(text) {
        Ok(ext) => (
            ext.x_bearing(),
            ext.y_bearing(),
            ext.width(),
            ext.height(),
            ext.x_advance(),
        ),
        Err(_) => (0.0, -font_size * 0.72, font_size * 0.5, font_size * 0.72, font_size * 0.5),
    };
    let (font_ascent, font_descent) = match cx.font_extents() {
        Ok(fext) => (fext.ascent(), fext.descent()),
        Err(_) => (font_size * 0.78, font_size * 0.22),
    };

    let x_offset = if x_bearing < 0.0 { -x_bearing } else { 0.0 };
    let ink_right = x_offset + x_bearing + ext_w;
    let adv_right = x_offset + x_advance;
    let italic_pad = if italic { font_size * 0.08 } else { 0.0 };
    let width = ink_right.max(adv_right) + italic_pad;

    let ascent = (-y_bearing).max(font_ascent * 0.72).max(0.0);
    let descent = (ext_h + y_bearing).max(0.0).max(font_descent * 0.25);

    LayoutBox {
        width: width.max(0.0),
        ascent,
        descent,
        spacing,
        content: BoxContent::Text {
            text: text.to_owned(),
            font_size,
            italic,
            bold,
            font,
            x_offset,
        },
    }
}

fn layout_atom(
    cx: &cairo::Context,
    atom: &Atom,
    fs: f64,
    depth: usize,
    display: bool,
) -> LayoutBox {
    match atom {
        Atom::Symbol {
            text,
            italic,
            bold,
            spacing,
            font,
        } => measure_text_box(cx, text, fs, *italic, *bold, *font, *spacing),
        Atom::Number(n) => measure_text_box(cx, n, fs, false, false, FontKind::Text, Spacing::Ord),
        Atom::Text {
            text,
            bold,
            italic,
            font,
        } => measure_text_box(cx, text, fs, *italic, *bold, *font, Spacing::Ord),
        Atom::Op { text, .. } => {
            measure_text_box(cx, text, fs, false, false, FontKind::Text, Spacing::Op)
        }
        Atom::Space(em) => LayoutBox {
            width: (fs * em).max(0.0),
            ascent: 0.0,
            descent: 0.0,
            spacing: Spacing::Ord,
            content: BoxContent::Empty,
        },
        Atom::Row(items) => {
            if items.is_empty() {
                return LayoutBox::empty();
            }
            let mut placed: Vec<(f64, LayoutBox)> = Vec::with_capacity(items.len());
            let mut x = 0.0;
            let mut ascent = 0.0_f64;
            let mut descent = 0.0_f64;
            let mut prev_spacing: Option<Spacing> = None;

            for item in items {
                if let Atom::Space(em) = item {
                    x = (x + fs * em).max(0.0);
                    continue;
                }
                let bx = layout_atom(cx, item, fs, depth, display);
                if let Some(ps) = prev_spacing {
                    x += inter_atom_space(ps, bx.spacing, fs);
                }
                ascent = ascent.max(bx.ascent);
                descent = descent.max(bx.descent);
                prev_spacing = Some(bx.spacing);
                let next_x = x + bx.width;
                placed.push((x, bx));
                x = next_x;
            }

            let spacing = placed.last().map_or(Spacing::Ord, |(_, b)| b.spacing);
            LayoutBox {
                width: x,
                ascent,
                descent,
                spacing,
                content: BoxContent::Row(placed),
            }
        }
        Atom::Frac { num, den, rule } => {
            let child_fs = if depth == 0 && display {
                (fs * 0.88).max(MIN_FONT_SIZE)
            } else {
                script_font_size(fs, depth)
            };
            let num_box = layout_atom(cx, num, child_fs, depth + 1, false);
            let den_box = layout_atom(cx, den, child_fs, depth + 1, false);

            let axis = math_axis(fs);
            let rule_thickness = (fs * 0.055).max(0.8);
            let h_pad = if *rule { fs * 0.16 } else { fs * 0.08 };
            let v_gap = if *rule { fs * 0.14 } else { fs * 0.22 };

            let inner_w = num_box.width.max(den_box.width);
            let width = inner_w + h_pad * 2.0;
            let rule_y = -axis;

            let num_x = (width - num_box.width) * 0.5;
            let den_x = (width - den_box.width) * 0.5;
            let num_y = rule_y - rule_thickness * 0.5 - v_gap - num_box.descent;
            let den_y = rule_y + rule_thickness * 0.5 + v_gap + den_box.ascent;

            let ascent = (-(num_y - num_box.ascent)).max(fs * 0.5);
            let descent = (den_y + den_box.descent).max(fs * 0.2);

            LayoutBox {
                width,
                ascent,
                descent,
                spacing: Spacing::Ord,
                content: BoxContent::Frac {
                    num: Box::new(num_box),
                    num_x,
                    num_y,
                    den: Box::new(den_box),
                    den_x,
                    den_y,
                    rule: *rule,
                    rule_y,
                    rule_thickness,
                },
            }
        }
        Atom::Sqrt { index, body } => {
            let body_box = layout_atom(cx, body, fs, depth, display);
            let stroke_w = (fs * 0.06).max(0.9);
            let top_pad = fs * 0.16;
            let bottom_pad = fs * 0.06;
            let body_pad_left = fs * 0.10;
            let body_pad_right = fs * 0.12;

            let top_y = -body_box.ascent - top_pad;
            let bottom_y = body_box.descent + bottom_pad;
            let rad_h = (bottom_y - top_y).max(fs * 0.9);
            let rad_w = (fs * 0.55 + rad_h * 0.08).clamp(fs * 0.5, fs * 0.95);

            let (idx_info, rad_x) = if let Some(idx_atom) = index {
                let idx_fs = (fs * 0.52).max(MIN_FONT_SIZE);
                let idx_box = layout_atom(cx, idx_atom, idx_fs, depth + 1, false);
                let idx_x = 0.0;
                let rx = (idx_box.width - rad_w * 0.38).max(0.0);
                let idx_y = (top_y + rad_h * 0.44).min(-fs * 0.25);
                (Some((Box::new(idx_box), idx_x, idx_y)), rx)
            } else {
                (None, 0.0)
            };

            let body_x = rad_x + rad_w + body_pad_left;
            let width = body_x + body_box.width + body_pad_right;
            let mut ascent = (-top_y + stroke_w).max(body_box.ascent);
            if let Some((ref idx_box, _, idx_y)) = idx_info {
                ascent = ascent.max(-(idx_y - idx_box.ascent));
            }
            let descent = bottom_y.max(body_box.descent);

            LayoutBox {
                width,
                ascent,
                descent,
                spacing: Spacing::Ord,
                content: BoxContent::Sqrt {
                    body: Box::new(body_box),
                    body_x,
                    index: idx_info,
                    rad_x,
                    rad_w,
                    top_y,
                    bottom_y,
                    stroke_w,
                },
            }
        }
        Atom::Scripts { base, sub, sup } => {
            let base_box = layout_atom(cx, base, fs, depth, display);
            let s_fs = script_font_size(fs, depth);
            let sub_box = sub
                .as_ref()
                .map(|a| layout_atom(cx, a, s_fs, depth + 1, false));
            let sup_box = sup
                .as_ref()
                .map(|a| layout_atom(cx, a, s_fs, depth + 1, false));

            let gap_x = fs * 0.04;
            let sx = base_box.width + gap_x;

            let mut sup_y = -(base_box.ascent * 0.56).max(fs * 0.34);
            let mut sub_y = (base_box.descent * 0.72).max(fs * 0.24);

            // Prevent superscript and subscript from colliding vertically.
            if let (Some(sb), Some(pb)) = (&sub_box, &sup_box) {
                let min_gap = fs * 0.14;
                let sup_bottom = sup_y + pb.descent;
                let sub_top = sub_y - sb.ascent;
                if sub_top - sup_bottom < min_gap {
                    let shift = (min_gap - (sub_top - sup_bottom)) * 0.5;
                    sup_y -= shift;
                    sub_y += shift;
                }
            }

            let mut width = base_box.width;
            let mut ascent = base_box.ascent;
            let mut descent = base_box.descent;

            let sub_info = sub_box.map(|b| {
                width = width.max(sx + b.width);
                descent = descent.max(sub_y + b.descent);
                (Box::new(b), sx, sub_y)
            });
            let sup_info = sup_box.map(|b| {
                width = width.max(sx + b.width);
                ascent = ascent.max(-(sup_y - b.ascent));
                (Box::new(b), sx, sup_y)
            });

            LayoutBox {
                width,
                ascent,
                descent,
                spacing: base_box.spacing,
                content: BoxContent::Scripts {
                    base: Box::new(base_box),
                    sub: sub_info,
                    sup: sup_info,
                },
            }
        }
        Atom::BigOp {
            kind,
            sym,
            sub,
            sup,
        } => {
            let axis = math_axis(fs);
            let (sym_w, sym_top, sym_bottom, sym_font_size, sym_y) = match kind {
                BigOpKind::Sum | BigOpKind::Prod | BigOpKind::CoProd => {
                    let h = if display { fs * 1.65 } else { fs * 1.25 };
                    let w = h * 0.72;
                    (w, -axis - h * 0.5, -axis + h * 0.5, h, 0.0)
                }
                BigOpKind::Int(_) | BigOpKind::OInt => {
                    let h = if display { fs * 2.05 } else { fs * 1.4 };
                    let n = match kind {
                        BigOpKind::Int(c) => *c as usize,
                        _ => 1,
                    };
                    let single_w = h * 0.34;
                    let w = single_w * (n as f64) * 0.72 + single_w * 0.28;
                    (w, -axis - h * 0.5, -axis + h * 0.5, h, 0.0)
                }
                BigOpKind::BigCup | BigOpKind::BigCap => {
                    let h = if display { fs * 1.45 } else { fs * 1.15 };
                    let w = h * 0.78;
                    (w, -axis - h * 0.5, -axis + h * 0.5, h, 0.0)
                }
                BigOpKind::Other => {
                    let op_fs = if sym.chars().count() == 1 && display {
                        fs * 1.45
                    } else {
                        fs
                    };
                    let mb = measure_text_box(cx, sym, op_fs, false, false, FontKind::Text, Spacing::Op);
                    let baseline_shift = if sym.chars().count() == 1 && display {
                        -axis + (mb.ascent - mb.descent) * 0.5
                    } else {
                        0.0
                    };
                    (
                        mb.width,
                        baseline_shift - mb.ascent,
                        baseline_shift + mb.descent,
                        op_fs,
                        baseline_shift,
                    )
                }
            };

            let lim_fs = script_font_size(fs, depth);
            let sub_box = sub
                .as_ref()
                .map(|a| layout_atom(cx, a, lim_fs, depth + 1, false));
            let sup_box = sup
                .as_ref()
                .map(|a| layout_atom(cx, a, lim_fs, depth + 1, false));

            if display && kind.limits_above_below() {
                // Stacked limits centered above and below the operator.
                let mut total_w = sym_w;
                if let Some(ref b) = sub_box {
                    total_w = total_w.max(b.width);
                }
                if let Some(ref b) = sup_box {
                    total_w = total_w.max(b.width);
                }
                let sym_x = (total_w - sym_w) * 0.5;
                let v_gap = fs * 0.14;

                let mut ascent = -sym_top;
                let mut descent = sym_bottom;

                let sup_info = sup_box.map(|b| {
                    let bx = (total_w - b.width) * 0.5;
                    let by = sym_top - v_gap - b.descent;
                    ascent = ascent.max(-(by - b.ascent));
                    (Box::new(b), bx, by)
                });
                let sub_info = sub_box.map(|b| {
                    let bx = (total_w - b.width) * 0.5;
                    let by = sym_bottom + v_gap + b.ascent;
                    descent = descent.max(by + b.descent);
                    (Box::new(b), bx, by)
                });

                LayoutBox {
                    width: total_w,
                    ascent,
                    descent,
                    spacing: Spacing::Op,
                    content: BoxContent::BigOp {
                        kind: *kind,
                        sym: sym.clone(),
                        sym_font_size,
                        sym_x,
                        sym_y,
                        sym_w,
                        sym_top,
                        sym_bottom,
                        sub: sub_info,
                        sup: sup_info,
                    },
                }
            } else {
                // Side/corner limits (integrals and inline big ops).
                let gap = fs * 0.06;
                let lim_x = sym_w + gap;
                let is_int = matches!(kind, BigOpKind::Int(_) | BigOpKind::OInt);
                let sup_x = if is_int { sym_w + fs * 0.12 } else { lim_x };
                let sub_x = if is_int { sym_w - fs * 0.02 } else { lim_x };

                let mut width = sym_w;
                let mut ascent = -sym_top;
                let mut descent = sym_bottom;

                let sup_info = sup_box.map(|b| {
                    let by = sym_top + b.ascent * 0.65;
                    width = width.max(sup_x + b.width);
                    ascent = ascent.max(-(by - b.ascent));
                    (Box::new(b), sup_x, by)
                });
                let sub_info = sub_box.map(|b| {
                    let by = sym_bottom - b.descent * 0.35;
                    width = width.max(sub_x + b.width);
                    descent = descent.max(by + b.descent);
                    (Box::new(b), sub_x, by)
                });

                LayoutBox {
                    width,
                    ascent,
                    descent,
                    spacing: Spacing::Op,
                    content: BoxContent::BigOp {
                        kind: *kind,
                        sym: sym.clone(),
                        sym_font_size,
                        sym_x: 0.0,
                        sym_y,
                        sym_w,
                        sym_top,
                        sym_bottom,
                        sub: sub_info,
                        sup: sup_info,
                    },
                }
            }
        }
        Atom::Delim { left, right, body } => {
            let body_box = layout_atom(cx, body, fs, depth, display);
            let axis = math_axis(fs);
            let pad_y = fs * 0.08;
            let raw_top = -body_box.ascent - pad_y;
            let raw_bottom = body_box.descent + pad_y;
            // Keep delimiters symmetric around the math axis.
            let half = (-(raw_top + axis)).max(raw_bottom + axis).max(fs * 0.56);
            let top_y = -axis - half;
            let bottom_y = -axis + half;
            let h = bottom_y - top_y;

            let left_w = delim_width(*left, h, fs);
            let right_w = delim_width(*right, h, fs);
            let h_pad = fs * 0.06;
            let stroke_w = (fs * 0.06).max(0.9);

            let body_x = left_w + if *left != DelimKind::None { h_pad } else { 0.0 };
            let width =
                body_x + body_box.width + if *right != DelimKind::None { h_pad + right_w } else { 0.0 };

            LayoutBox {
                width,
                ascent: (-top_y).max(body_box.ascent),
                descent: bottom_y.max(body_box.descent),
                spacing: Spacing::Ord,
                content: BoxContent::Delim {
                    left: *left,
                    right: *right,
                    body: Box::new(body_box),
                    body_x,
                    left_w,
                    right_w,
                    top_y,
                    bottom_y,
                    stroke_w,
                },
            }
        }
        Atom::Matrix { rows, kind } => {
            let col_count = rows.iter().map(Vec::len).max().unwrap_or(0);
            if rows.is_empty() || col_count == 0 {
                return LayoutBox::empty();
            }

            let cell_boxes: Vec<Vec<LayoutBox>> = rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|c| layout_atom(cx, c, fs, depth, display))
                        .collect()
                })
                .collect();

            let mut col_widths = vec![0.0_f64; col_count];
            let mut row_ascents = vec![fs * 0.6; rows.len()];
            let mut row_descents = vec![fs * 0.25; rows.len()];

            for (r, row) in cell_boxes.iter().enumerate() {
                for (c, bx) in row.iter().enumerate() {
                    col_widths[c] = col_widths[c].max(bx.width);
                    row_ascents[r] = row_ascents[r].max(bx.ascent);
                    row_descents[r] = row_descents[r].max(bx.descent);
                }
            }

            let col_gap = match kind {
                MatrixKind::Aligned => fs * 0.18,
                MatrixKind::Cases => fs * 0.9,
                _ => fs * 0.95,
            };
            let row_gap = fs * 0.42;

            let total_inner_w: f64 =
                col_widths.iter().sum::<f64>() + col_gap * (col_count.saturating_sub(1) as f64);
            let total_h: f64 = (0..rows.len())
                .map(|r| row_ascents[r] + row_descents[r])
                .sum::<f64>()
                + row_gap * (rows.len().saturating_sub(1) as f64);

            let (left, right) = kind.delims();
            let axis = math_axis(fs);
            let top_y = -axis - total_h * 0.5 - fs * 0.08;
            let bottom_y = -axis + total_h * 0.5 + fs * 0.08;
            let delim_h = bottom_y - top_y;
            let left_w = delim_width(left, delim_h, fs);
            let right_w = delim_width(right, delim_h, fs);
            let side_pad = fs * 0.14;
            let start_x = left_w + if left != DelimKind::None { side_pad } else { 0.0 };
            let total_w = start_x
                + total_inner_w
                + if right != DelimKind::None {
                    side_pad + right_w
                } else {
                    0.0
                };

            let mut cells = Vec::new();
            let mut cursor_y = -axis - total_h * 0.5;
            for (r, row) in cell_boxes.into_iter().enumerate() {
                let baseline_y = cursor_y + row_ascents[r];
                let mut cursor_x = start_x;
                for (c, bx) in row.into_iter().enumerate() {
                    let cx_pos = match kind {
                        MatrixKind::Aligned if c % 2 == 0 => cursor_x + (col_widths[c] - bx.width),
                        MatrixKind::Aligned | MatrixKind::Cases => cursor_x,
                        _ => cursor_x + (col_widths[c] - bx.width) * 0.5,
                    };
                    cells.push((cx_pos, baseline_y, bx));
                    cursor_x += col_widths[c] + col_gap;
                }
                cursor_y += row_ascents[r] + row_descents[r] + row_gap;
            }

            let stroke_w = (fs * 0.06).max(0.9);
            LayoutBox {
                width: total_w,
                ascent: -top_y,
                descent: bottom_y,
                spacing: Spacing::Ord,
                content: BoxContent::Matrix {
                    cells,
                    left,
                    right,
                    left_w,
                    right_w,
                    top_y,
                    bottom_y,
                    stroke_w,
                },
            }
        }
        Atom::Accent { kind, body } => {
            let body_box = layout_atom(cx, body, fs, depth, display);
            let stroke_w = (fs * 0.055).max(0.85);
            let gap = fs * 0.10;
            let (ascent, descent, accent_y) = match kind {
                AccentKind::Underline => {
                    let y = body_box.descent + gap + stroke_w * 0.5;
                    (body_box.ascent, y + stroke_w, y)
                }
                AccentKind::Underbrace => {
                    let h = fs * 0.24;
                    let y = body_box.descent + gap;
                    (body_box.ascent, y + h, y)
                }
                AccentKind::Hat | AccentKind::WideHat | AccentKind::Tilde | AccentKind::WideTilde => {
                    let h = fs * 0.22;
                    let y = -body_box.ascent - gap;
                    (body_box.ascent + gap + h, body_box.descent, y)
                }
                AccentKind::Vec => {
                    let h = fs * 0.24;
                    let y = -body_box.ascent - gap - h * 0.45;
                    (body_box.ascent + gap + h, body_box.descent, y)
                }
                AccentKind::Overbrace => {
                    let h = fs * 0.24;
                    let y = -body_box.ascent - gap;
                    (body_box.ascent + gap + h, body_box.descent, y)
                }
                AccentKind::Bar | AccentKind::Overline => {
                    let y = -body_box.ascent - gap - stroke_w * 0.5;
                    (body_box.ascent + gap + stroke_w * 1.5, body_box.descent, y)
                }
                AccentKind::Dot | AccentKind::DDot => {
                    let r = (fs * 0.06).max(1.0);
                    let y = -body_box.ascent - gap - r;
                    (body_box.ascent + gap + r * 2.2, body_box.descent, y)
                }
            };

            LayoutBox {
                width: body_box.width,
                ascent,
                descent,
                spacing: body_box.spacing,
                content: BoxContent::Accent {
                    kind: *kind,
                    body: Box::new(body_box),
                    stroke_w,
                    accent_y,
                },
            }
        }
        Atom::Boxed(body) => {
            let body_box = layout_atom(cx, body, fs, depth, display);
            let pad_x = fs * 0.30;
            let pad_y = fs * 0.22;
            let stroke_w = (fs * 0.055).max(0.9);
            LayoutBox {
                width: body_box.width + pad_x * 2.0,
                ascent: body_box.ascent + pad_y,
                descent: body_box.descent + pad_y,
                spacing: Spacing::Ord,
                content: BoxContent::Boxed {
                    body: Box::new(body_box),
                    pad_x,
                    stroke_w,
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Cairo vector renderer
// ---------------------------------------------------------------------------

fn draw_box(cx: &cairo::Context, bx: &LayoutBox, x: f64, y: f64, fg: [f64; 4]) {
    cx.set_source_rgba(fg[0], fg[1], fg[2], fg[3]);
    match &bx.content {
        BoxContent::Empty => {}
        BoxContent::Text {
            text,
            font_size,
            italic,
            bold,
            font,
            x_offset,
        } => {
            select_font(cx, *font, *italic, *bold, *font_size);
            cx.move_to(x + x_offset, y);
            let _ = cx.show_text(text);
        }
        BoxContent::Row(children) => {
            for (dx, child) in children {
                draw_box(cx, child, x + dx, y, fg);
            }
        }
        BoxContent::Frac {
            num,
            num_x,
            num_y,
            den,
            den_x,
            den_y,
            rule,
            rule_y,
            rule_thickness,
        } => {
            if *rule {
                cx.rectangle(x, y + rule_y - rule_thickness * 0.5, bx.width, *rule_thickness);
                let _ = cx.fill();
            }
            draw_box(cx, num, x + num_x, y + num_y, fg);
            draw_box(cx, den, x + den_x, y + den_y, fg);
        }
        BoxContent::Sqrt {
            body,
            body_x,
            index,
            rad_x,
            rad_w,
            top_y,
            bottom_y,
            stroke_w,
        } => {
            let rx = x + rad_x;
            let ry_top = y + top_y;
            let ry_bot = y + bottom_y;
            let rh = ry_bot - ry_top;

            // Classic radical tick + steep diagonal + crisp horizontal vinculum bar.
            cx.set_line_width(*stroke_w);
            cx.move_to(rx + rad_w * 0.04, ry_top + rh * 0.56);
            cx.line_to(rx + rad_w * 0.22, ry_top + rh * 0.50);
            cx.line_to(rx + rad_w * 0.48, ry_bot - stroke_w * 0.35);
            cx.line_to(rx + rad_w * 0.96, ry_top + stroke_w * 0.5);
            cx.line_to(x + bx.width, ry_top + stroke_w * 0.5);
            let _ = cx.stroke();

            if let Some((idx_box, ix, iy)) = index {
                draw_box(cx, idx_box, x + ix, y + iy, fg);
            }
            draw_box(cx, body, x + body_x, y, fg);
        }
        BoxContent::Scripts { base, sub, sup } => {
            draw_box(cx, base, x, y, fg);
            if let Some((sb, sx, sy)) = sub {
                draw_box(cx, sb, x + sx, y + sy, fg);
            }
            if let Some((pb, px, py)) = sup {
                draw_box(cx, pb, x + px, y + py, fg);
            }
        }
        BoxContent::BigOp {
            kind,
            sym,
            sym_font_size,
            sym_x,
            sym_y,
            sym_w,
            sym_top,
            sym_bottom,
            sub,
            sup,
        } => {
            draw_big_op(
                cx,
                *kind,
                sym,
                *sym_font_size,
                x + sym_x,
                y + sym_top,
                y + sym_bottom,
                *sym_w,
                y + sym_y,
            );
            if let Some((sb, sx, sy)) = sub {
                draw_box(cx, sb, x + sx, y + sy, fg);
            }
            if let Some((pb, px, py)) = sup {
                draw_box(cx, pb, x + px, y + py, fg);
            }
        }
        BoxContent::Delim {
            left,
            right,
            body,
            body_x,
            left_w,
            right_w,
            top_y,
            bottom_y,
            stroke_w,
        } => {
            draw_delim(cx, *left, true, x, left_w, y + top_y, y + bottom_y, *stroke_w);
            draw_box(cx, body, x + body_x, y, fg);
            draw_delim(
                cx,
                *right,
                false,
                x + bx.width - right_w,
                right_w,
                y + top_y,
                y + bottom_y,
                *stroke_w,
            );
        }
        BoxContent::Matrix {
            cells,
            left,
            right,
            left_w,
            right_w,
            top_y,
            bottom_y,
            stroke_w,
        } => {
            draw_delim(cx, *left, true, x, left_w, y + top_y, y + bottom_y, *stroke_w);
            for (cx_off, cy_off, cell) in cells {
                draw_box(cx, cell, x + cx_off, y + cy_off, fg);
            }
            draw_delim(
                cx,
                *right,
                false,
                x + bx.width - right_w,
                right_w,
                y + top_y,
                y + bottom_y,
                *stroke_w,
            );
        }
        BoxContent::Accent {
            kind,
            body,
            stroke_w,
            accent_y,
        } => {
            draw_box(cx, body, x, y, fg);
            draw_accent(cx, *kind, x, x + body.width, y + accent_y, *stroke_w);
        }
        BoxContent::Boxed {
            body,
            pad_x,
            stroke_w,
        } => {
            cx.set_line_width(*stroke_w);
            cx.rectangle(x, y - bx.ascent, bx.width, bx.height());
            let _ = cx.stroke();
            draw_box(cx, body, x + pad_x, y, fg);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_big_op(
    cx: &cairo::Context,
    kind: BigOpKind,
    sym: &str,
    sym_font_size: f64,
    x: f64,
    top: f64,
    bottom: f64,
    w: f64,
    baseline_y: f64,
) {
    let h = (bottom - top).max(1.0);
    let mid_y = (top + bottom) * 0.5;
    let stroke = (h * 0.055).max(1.1);

    match kind {
        BigOpKind::Sum => {
            // Classical serif-inspired Σ using filled/stroked geometry.
            let left = x + w * 0.08;
            let right = x + w * 0.92;
            let serif = h * 0.14;
            let inner = x + w * 0.48;

            cx.set_line_width(stroke);
            cx.move_to(right, top + serif);
            cx.line_to(right, top + stroke * 0.5);
            cx.line_to(left, top + stroke * 0.5);
            cx.line_to(inner, mid_y);
            cx.line_to(left, bottom - stroke * 0.5);
            cx.line_to(right, bottom - stroke * 0.5);
            cx.line_to(right, bottom - serif);
            let _ = cx.stroke();

            // Slight extra weight on the top/bottom horizontal bars for TeX look.
            cx.set_line_width(stroke * 1.15);
            cx.move_to(left, top + stroke * 0.5);
            cx.line_to(right, top + stroke * 0.5);
            cx.move_to(left, bottom - stroke * 0.5);
            cx.line_to(right, bottom - stroke * 0.5);
            let _ = cx.stroke();
        }
        BigOpKind::Prod => {
            let left = x + w * 0.08;
            let right = x + w * 0.92;
            let p1 = x + w * 0.24;
            let p2 = x + w * 0.76;
            cx.set_line_width(stroke * 1.15);
            cx.move_to(left, top + stroke * 0.5);
            cx.line_to(right, top + stroke * 0.5);
            cx.move_to(p1, top + stroke * 0.5);
            cx.line_to(p1, bottom - stroke * 0.5);
            cx.move_to(p2, top + stroke * 0.5);
            cx.line_to(p2, bottom - stroke * 0.5);
            cx.move_to(p1 - w * 0.11, bottom - stroke * 0.5);
            cx.line_to(p1 + w * 0.11, bottom - stroke * 0.5);
            cx.move_to(p2 - w * 0.11, bottom - stroke * 0.5);
            cx.line_to(p2 + w * 0.11, bottom - stroke * 0.5);
            let _ = cx.stroke();
        }
        BigOpKind::CoProd => {
            let left = x + w * 0.08;
            let right = x + w * 0.92;
            let p1 = x + w * 0.24;
            let p2 = x + w * 0.76;
            cx.set_line_width(stroke * 1.15);
            cx.move_to(left, bottom - stroke * 0.5);
            cx.line_to(right, bottom - stroke * 0.5);
            cx.move_to(p1, top + stroke * 0.5);
            cx.line_to(p1, bottom - stroke * 0.5);
            cx.move_to(p2, top + stroke * 0.5);
            cx.line_to(p2, bottom - stroke * 0.5);
            cx.move_to(p1 - w * 0.11, top + stroke * 0.5);
            cx.line_to(p1 + w * 0.11, top + stroke * 0.5);
            cx.move_to(p2 - w * 0.11, top + stroke * 0.5);
            cx.line_to(p2 + w * 0.11, top + stroke * 0.5);
            let _ = cx.stroke();
        }
        BigOpKind::Int(count) => {
            let n = count.max(1) as usize;
            let single_w = h * 0.34;
            let step = single_w * 0.72;
            for i in 0..n {
                draw_integral_sign(cx, x + step * (i as f64), top, bottom, single_w, stroke);
            }
        }
        BigOpKind::OInt => {
            draw_integral_sign(cx, x, top, bottom, w, stroke);
            cx.set_line_width(stroke * 0.85);
            cx.arc(x + w * 0.5, mid_y, h * 0.14, 0.0, 2.0 * PI);
            let _ = cx.stroke();
        }
        BigOpKind::BigCup => {
            let pad = w * 0.12;
            let lw = x + pad;
            let rw = x + w - pad;
            let arc_y = bottom - (rw - lw) * 0.5;
            cx.set_line_width(stroke * 1.15);
            cx.move_to(lw, top + stroke);
            cx.line_to(lw, arc_y.max(top + stroke));
            cx.curve_to(lw, bottom, rw, bottom, rw, arc_y.max(top + stroke));
            cx.line_to(rw, top + stroke);
            let _ = cx.stroke();
        }
        BigOpKind::BigCap => {
            let pad = w * 0.12;
            let lw = x + pad;
            let rw = x + w - pad;
            let arc_y = top + (rw - lw) * 0.5;
            cx.set_line_width(stroke * 1.15);
            cx.move_to(lw, bottom - stroke);
            cx.line_to(lw, arc_y.min(bottom - stroke));
            cx.curve_to(lw, top, rw, top, rw, arc_y.min(bottom - stroke));
            cx.line_to(rw, bottom - stroke);
            let _ = cx.stroke();
        }
        BigOpKind::Other => {
            select_font(cx, FontKind::Text, false, false, sym_font_size);
            cx.move_to(x, baseline_y);
            let _ = cx.show_text(sym);
        }
    }
}

fn draw_integral_sign(cx: &cairo::Context, x: f64, top: f64, bottom: f64, w: f64, stroke: f64) {
    let h = bottom - top;
    let cx_mid = x + w * 0.5;
    let top_x = x + w * 0.78;
    let bot_x = x + w * 0.22;

    cx.set_line_width(stroke * 1.15);
    cx.move_to(top_x, top + h * 0.08);
    cx.curve_to(
        x + w * 0.52,
        top - h * 0.02,
        cx_mid + w * 0.04,
        top + h * 0.22,
        cx_mid,
        (top + bottom) * 0.5,
    );
    cx.curve_to(
        cx_mid - w * 0.04,
        bottom - h * 0.22,
        x + w * 0.48,
        bottom + h * 0.02,
        bot_x,
        bottom - h * 0.08,
    );
    let _ = cx.stroke();

    // Terminal dots for classic engraved integral silhouette.
    let r = stroke * 0.95;
    cx.arc(top_x, top + h * 0.08, r, 0.0, 2.0 * PI);
    let _ = cx.fill();
    cx.arc(bot_x, bottom - h * 0.08, r, 0.0, 2.0 * PI);
    let _ = cx.fill();
}

#[allow(clippy::too_many_arguments)]
fn draw_delim(
    cx: &cairo::Context,
    kind: DelimKind,
    is_left: bool,
    x: f64,
    w: &f64,
    top: f64,
    bottom: f64,
    stroke: f64,
) {
    let w = *w;
    if kind == DelimKind::None || w <= 0.0 {
        return;
    }
    let h = (bottom - top).max(1.0);
    let mid_y = (top + bottom) * 0.5;
    cx.set_line_width(stroke);

    match kind {
        DelimKind::None => {}
        DelimKind::Paren => {
            if is_left {
                cx.move_to(x + w * 0.82, top);
                cx.curve_to(x + w * 0.08, top + h * 0.28, x + w * 0.08, bottom - h * 0.28, x + w * 0.82, bottom);
            } else {
                cx.move_to(x + w * 0.18, top);
                cx.curve_to(x + w * 0.92, top + h * 0.28, x + w * 0.92, bottom - h * 0.28, x + w * 0.18, bottom);
            }
            let _ = cx.stroke();
        }
        DelimKind::Bracket => {
            let lip = (w * 0.55).max(3.0);
            if is_left {
                let lx = x + w * 0.30;
                cx.move_to(lx + lip, top);
                cx.line_to(lx, top);
                cx.line_to(lx, bottom);
                cx.line_to(lx + lip, bottom);
            } else {
                let rx = x + w * 0.70;
                cx.move_to(rx - lip, top);
                cx.line_to(rx, top);
                cx.line_to(rx, bottom);
                cx.line_to(rx - lip, bottom);
            }
            let _ = cx.stroke();
        }
        DelimKind::Brace => {
            let mid_x = x + w * 0.5;
            if is_left {
                cx.move_to(x + w * 0.84, top);
                cx.curve_to(mid_x - w * 0.04, top, mid_x + w * 0.04, mid_y - h * 0.06, x + w * 0.14, mid_y);
                cx.curve_to(mid_x + w * 0.04, mid_y + h * 0.06, mid_x - w * 0.04, bottom, x + w * 0.84, bottom);
            } else {
                cx.move_to(x + w * 0.16, top);
                cx.curve_to(mid_x + w * 0.04, top, mid_x - w * 0.04, mid_y - h * 0.06, x + w * 0.86, mid_y);
                cx.curve_to(mid_x - w * 0.04, mid_y + h * 0.06, mid_x + w * 0.04, bottom, x + w * 0.16, bottom);
            }
            let _ = cx.stroke();
        }
        DelimKind::Bar => {
            cx.move_to(x + w * 0.5, top);
            cx.line_to(x + w * 0.5, bottom);
            let _ = cx.stroke();
        }
        DelimKind::DoubleBar => {
            cx.move_to(x + w * 0.30, top);
            cx.line_to(x + w * 0.30, bottom);
            cx.move_to(x + w * 0.70, top);
            cx.line_to(x + w * 0.70, bottom);
            let _ = cx.stroke();
        }
        DelimKind::Angle => {
            if is_left {
                cx.move_to(x + w * 0.82, top);
                cx.line_to(x + w * 0.18, mid_y);
                cx.line_to(x + w * 0.82, bottom);
            } else {
                cx.move_to(x + w * 0.18, top);
                cx.line_to(x + w * 0.82, mid_y);
                cx.line_to(x + w * 0.18, bottom);
            }
            let _ = cx.stroke();
        }
        DelimKind::Floor => {
            let lip = (w * 0.55).max(3.0);
            if is_left {
                let lx = x + w * 0.30;
                cx.move_to(lx, top);
                cx.line_to(lx, bottom);
                cx.line_to(lx + lip, bottom);
            } else {
                let rx = x + w * 0.70;
                cx.move_to(rx, top);
                cx.line_to(rx, bottom);
                cx.line_to(rx - lip, bottom);
            }
            let _ = cx.stroke();
        }
        DelimKind::Ceil => {
            let lip = (w * 0.55).max(3.0);
            if is_left {
                let lx = x + w * 0.30;
                cx.move_to(lx + lip, top);
                cx.line_to(lx, top);
                cx.line_to(lx, bottom);
            } else {
                let rx = x + w * 0.70;
                cx.move_to(rx - lip, top);
                cx.line_to(rx, top);
                cx.line_to(rx, bottom);
            }
            let _ = cx.stroke();
        }
    }
}

fn draw_accent(cx: &cairo::Context, kind: AccentKind, x0: f64, x1: f64, y: f64, stroke: f64) {
    let w = (x1 - x0).max(2.0);
    let mid = (x0 + x1) * 0.5;
    cx.set_line_width(stroke);

    match kind {
        AccentKind::Bar | AccentKind::Overline | AccentKind::Underline => {
            cx.move_to(x0, y);
            cx.line_to(x1, y);
            let _ = cx.stroke();
        }
        AccentKind::Hat => {
            let hw = (w * 0.42).clamp(3.0, 7.0);
            let h = hw * 0.55;
            cx.move_to(mid - hw, y);
            cx.line_to(mid, y - h);
            cx.line_to(mid + hw, y);
            let _ = cx.stroke();
        }
        AccentKind::WideHat => {
            let h = (w * 0.16).clamp(3.0, 7.5);
            cx.move_to(x0, y);
            cx.line_to(mid, y - h);
            cx.line_to(x1, y);
            let _ = cx.stroke();
        }
        AccentKind::Vec => {
            let ax0 = x0;
            let ax1 = x1.max(x0 + 6.0);
            let head = (stroke * 3.0).clamp(3.0, 5.5);
            cx.move_to(ax0, y);
            cx.line_to(ax1, y);
            cx.move_to(ax1 - head, y - head * 0.65);
            cx.line_to(ax1, y);
            cx.line_to(ax1 - head, y + head * 0.65);
            let _ = cx.stroke();
        }
        AccentKind::Tilde => {
            let hw = (w * 0.45).clamp(3.5, 7.5);
            let amp = hw * 0.45;
            cx.move_to(mid - hw, y - amp * 0.2);
            cx.curve_to(mid - hw * 0.4, y - amp * 1.4, mid + hw * 0.4, y + amp * 0.8, mid + hw, y - amp * 0.4);
            let _ = cx.stroke();
        }
        AccentKind::WideTilde => {
            let amp = (w * 0.10).clamp(2.5, 6.0);
            cx.move_to(x0, y - amp * 0.2);
            cx.curve_to(x0 + w * 0.30, y - amp * 1.6, x0 + w * 0.70, y + amp * 0.9, x1, y - amp * 0.4);
            let _ = cx.stroke();
        }
        AccentKind::Dot => {
            let r = (stroke * 1.05).max(1.1);
            cx.arc(mid, y, r, 0.0, 2.0 * PI);
            let _ = cx.fill();
        }
        AccentKind::DDot => {
            let r = (stroke * 1.0).max(1.0);
            let sep = (w * 0.22).max(r * 2.4);
            cx.arc(mid - sep * 0.5, y, r, 0.0, 2.0 * PI);
            let _ = cx.fill();
            cx.arc(mid + sep * 0.5, y, r, 0.0, 2.0 * PI);
            let _ = cx.fill();
        }
        AccentKind::Overbrace => {
            let h = (stroke * 3.5).clamp(3.5, 7.0);
            cx.move_to(x0, y);
            cx.curve_to(x0, y - h, mid, y, mid, y - h);
            cx.curve_to(mid, y, x1, y - h, x1, y);
            let _ = cx.stroke();
        }
        AccentKind::Underbrace => {
            let h = (stroke * 3.5).clamp(3.5, 7.0);
            cx.move_to(x0, y);
            cx.curve_to(x0, y + h, mid, y, mid, y + h);
            cx.curve_to(mid, y, x1, y + h, x1, y);
            let _ = cx.stroke();
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::markdown::is_valid_gtk_label_markup;

    #[test]
    fn parses_core_latex_constructs() {
        let frac = parse_latex_lines(r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}");
        assert_eq!(frac.len(), 1);
        assert!(matches!(frac[0], Atom::Frac { rule: true, .. }));

        let sum = parse_latex_lines(r"\sum_{i=1}^{n} i^2");
        assert!(matches!(&sum[0], Atom::Row(v) if matches!(v[0], Atom::BigOp { kind: BigOpKind::Sum, sub: Some(_), sup: Some(_), .. })));

        let integral = parse_latex_lines(r"\int_0^\infty e^{-x^2} dx");
        assert!(matches!(&integral[0], Atom::Row(v) if matches!(v[0], Atom::BigOp { kind: BigOpKind::Int(1), sub: Some(_), sup: Some(_), .. })));

        let pmat = parse_latex_lines(r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}");
        assert!(matches!(
            &pmat[0],
            Atom::Matrix {
                kind: MatrixKind::Paren,
                rows,
            } if rows.len() == 2 && rows[0].len() == 2
        ));

        let cases = parse_latex_lines(r"f(x) = \begin{cases} x & x \ge 0 \\ -x & x < 0 \end{cases}");
        assert!(matches!(&cases[0], Atom::Row(v) if v.iter().any(|a| matches!(a, Atom::Matrix { kind: MatrixKind::Cases, .. }))));

        let vec_hat = parse_latex_lines(r"\vec{v} + \hat{u} + \overline{AB}");
        assert!(matches!(&vec_hat[0], Atom::Row(v) if v.iter().any(|a| matches!(a, Atom::Accent { kind: AccentKind::Vec, .. }))));
    }

    #[test]
    fn handles_malformed_and_half_streamed_latex_without_panic() {
        let samples = [
            "",
            "   ",
            "x^{2",
            "x_{i",
            r"\frac{1}{",
            r"\sqrt[3]{x + 1",
            r"\left( \frac{a}{b}",
            r"\begin{pmatrix} 1 & 2 \\ 3",
            r"\mathbf{bold",
            r"\unknowncmd{a}{b}",
            "{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{{x",
            r"a < b & c > d",
            r"\not = \not \in \mathbb{R}",
            r"\text{a < b & c}",
        ];
        for s in samples {
            let pango = latex_inline_to_pango(s);
            assert!(
                is_valid_gtk_label_markup(&pango),
                "invalid Pango `{pango}` for input `{s}`"
            );
            // Rendering must never panic even on malformed input.
            let _ = render_display_math_texture(s, [0.1, 0.1, 0.1, 1.0], 16.0, 2.0);
        }
    }

    #[test]
    fn inline_pango_formats_symbols_scripts_and_fonts() {
        let p = latex_inline_to_pango(r"\alpha + x^{2} + y_{i} + \mathbb{R} + \sin(x) + \mathbf{v}");
        assert!(is_valid_gtk_label_markup(&p), "invalid: {p}");
        assert!(p.contains("α"));
        assert!(p.contains("<span size='x-small' rise='2800'>2</span>"));
        assert!(p.contains("<span size='x-small' rise='-1800'><i>i</i></span>"));
        assert!(p.contains("ℝ"));
        assert!(p.contains("sin"));
        assert!(p.contains("<b>v</b>"));

        let comb = latex_inline_to_pango(r"C_{12}^9");
        assert!(is_valid_gtk_label_markup(&comb), "invalid: {comb}");
        assert!(comb.contains("<span size='x-small' rise='-1800'>12</span>"));
        assert!(comb.contains("<span size='x-small' rise='2800'>9</span>"));

        let euler = latex_inline_to_pango(r"e^{i\pi} + 1 = 0");
        assert!(is_valid_gtk_label_markup(&euler), "invalid: {euler}");
        assert!(euler.contains("<span size='x-small' rise='2800'><i>i</i><i>π</i></span>"));

        let frac = latex_inline_to_pango(r"\frac{a}{b}");
        assert!(is_valid_gtk_label_markup(&frac));
        assert!(frac.contains("<i>a</i>/<i>b</i>"));

        let sqrt = latex_inline_to_pango(r"\sqrt{x+1}");
        assert!(is_valid_gtk_label_markup(&sqrt));
        assert!(sqrt.contains("√("));
    }

    #[test]
    fn renders_display_math_textures_with_positive_dimensions() {
        let samples = [
            r"x = \frac{-b \pm \sqrt{b^2 - 4ac}}{2a}",
            r"\int_{-\infty}^{\infty} e^{-x^2}\,dx = \sqrt{\pi}",
            r"\sum_{k=1}^{n} k = \frac{n(n+1)}{2}",
            r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}",
            r"a = 1 \\ b = 2",
        ];
        for tex in samples {
            let rendered = render_display_math_texture(tex, [0.1, 0.1, 0.1, 1.0], 16.0, 2.0);
            let (_tex, w, h) = rendered.unwrap_or_else(|| panic!("failed to render `{tex}`"));
            assert!(w > 10 && h > 10, "degenerate size {w}x{h} for `{tex}`");
        }
        assert!(render_display_math_texture("   ", [0.0, 0.0, 0.0, 1.0], 16.0, 2.0).is_none());
    }
}
