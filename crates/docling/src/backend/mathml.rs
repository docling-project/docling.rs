//! MathML → LaTeX, for the formulas OpenDocument files embed (#1386).
//!
//! LibreOffice Math stores a formula as an embedded object — a `draw:frame`
//! holding `<draw:object xlink:href="./Object 1"/>`, whose
//! `Object 1/content.xml` is a MathML `<math>` (flat ODF inlines the same
//! `<math>` in the `draw:object`). Python docling reads no formula from it;
//! this is an extension in the shape of the DOCX backend's OMML conversion
//! (`omml.rs`): the ODF walkers wrap the LaTeX in `$…$` inside a sentence and
//! emit a `formula` item when the formula stands alone in its paragraph.
//!
//! The conversion covers Presentation MathML — what LibreOffice writes:
//! token elements (`mi`/`mn`/`mo`/`mtext`/`ms`/`mspace`), `mrow`/`mstyle`/
//! `mpadded`/`semantics`, `mfrac`, `msqrt`/`mroot`, the scripts
//! (`msub`/`msup`/`msubsup`/`munder`/`mover`/`munderover`/
//! `mmultiscripts`), `mfenced`, stretchy `\left…\right` fences, `mtable`,
//! `menclose` and `mphantom`. The StarMath `<annotation>` is LibreOffice's
//! own source syntax, not LaTeX, so it is never output. An unknown element
//! contributes its children's conversion. Output is compact (`x^{2}`,
//! `\frac{a}{b}`), the style `omml.rs` writes, with a space only where a
//! command name would otherwise run into a following letter.

use roxmltree::Node as XmlNode;

/// The MathML namespace — a `<math>` from any other vocabulary is not one.
pub(super) const MATHML_NS: &str = "http://www.w3.org/1998/Math/MathML";

/// Nesting the converter follows before it stops descending; a formula a
/// person writes is a few dozen levels deep at most, the XML parser's own
/// depth cap (`xml_depth`) is higher, and recursion here is per level —
/// three frames a level (`conv` → `mrow` → `conv_children`), ~8 KiB a level
/// in a debug build. At 64 the deepest formula converts in under 512 KiB,
/// well inside a 2 MiB worker thread; the former 200 took ~1.6 MiB there.
const MAX_DEPTH: usize = 64;

/// Whether `n` is a MathML `<math>` element.
pub(super) fn is_math(n: XmlNode) -> bool {
    n.is_element() && n.tag_name().name() == "math" && n.tag_name().namespace() == Some(MATHML_NS)
}

/// The LaTeX of a MathML `<math>` element (or any MathML subtree), trimmed;
/// empty when it holds nothing to write.
pub(super) fn to_latex(math: XmlNode) -> String {
    conv(math, 0).trim().to_string()
}

/// The LaTeX of a formula written in MathML (#1583, #1588): the TeX source
/// an `<annotation encoding="application/x-tex">` carries (what MathJax,
/// LaTeXML and pandoc write beside the presentation markup — the formula
/// as its author wrote it), else the presentation markup converted
/// ([`to_latex`]). `None` when neither holds anything.
pub(super) fn formula_latex(math: XmlNode) -> Option<String> {
    let annotated = math
        .descendants()
        .filter(|n| n.is_element() && name(*n) == "annotation")
        .find(|n| {
            attr(*n, "encoding").is_some_and(|e| {
                let e = e.trim().to_ascii_lowercase();
                matches!(
                    e.as_str(),
                    "application/x-tex" | "tex" | "latex" | "application/x-latex"
                )
            })
        })
        .map(|n| {
            n.descendants()
                .filter(|t| t.is_text())
                .filter_map(|t| t.text())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|t| !t.is_empty());
    annotated
        .or_else(|| Some(to_latex(math)))
        .filter(|t| !t.is_empty())
}

fn name<'i>(n: XmlNode<'_, 'i>) -> &'i str {
    n.tag_name().name()
}

fn elems<'a, 'i>(n: XmlNode<'a, 'i>) -> impl Iterator<Item = XmlNode<'a, 'i>> {
    n.children().filter(XmlNode::is_element)
}

fn attr<'a>(n: XmlNode<'a, '_>, local: &str) -> Option<&'a str> {
    n.attributes()
        .find(|a| a.name() == local)
        .map(|a| a.value())
}

/// A token element's text, whitespace collapsed and trimmed (MathML's
/// token whitespace rule).
fn token_text(n: XmlNode) -> String {
    let raw: String = n
        .descendants()
        .filter(|d| d.is_text())
        .filter_map(|d| d.text())
        .collect();
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `s` ends in a control word (`\alpha`), so a following letter
/// needs a space to stay a separate token.
fn ends_with_command(s: &str) -> bool {
    let Some(i) = s.rfind('\\') else {
        return false;
    };
    let tail = &s[i + 1..];
    !tail.is_empty() && tail.chars().all(|c| c.is_ascii_alphabetic())
}

/// Append `piece` to `out`, with a space between a control word and a
/// letter that would otherwise extend it.
fn push(out: &mut String, piece: &str) {
    if piece.is_empty() {
        return;
    }
    if ends_with_command(out) && piece.starts_with(|c: char| c.is_ascii_alphabetic()) {
        out.push(' ');
    }
    out.push_str(piece);
}

/// The children's conversions, concatenated.
fn conv_children(n: XmlNode, depth: usize) -> String {
    let mut out = String::new();
    for c in elems(n) {
        let piece = conv(c, depth + 1);
        push(&mut out, &piece);
    }
    out
}

/// The `i`-th element child's conversion (empty when missing).
fn arg(n: XmlNode, i: usize, depth: usize) -> String {
    elems(n)
        .nth(i)
        .map(|c| conv(c, depth + 1))
        .unwrap_or_default()
}

/// `s` as one script/base atom: a single character, one control word, or
/// one braced group stays as is; anything longer is braced.
fn atom(s: &str) -> String {
    if is_atom(s) {
        s.to_string()
    } else {
        format!("{{{s}}}")
    }
}

fn is_atom(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        None => false,
        Some('\\') => {
            let rest = &s[1..];
            // `\alpha`, `\{` — a control word or a control symbol, alone.
            !rest.is_empty()
                && (rest.chars().all(|c| c.is_ascii_alphabetic()) || rest.chars().count() == 1)
        }
        Some('{') => matches_closing(s),
        Some(_) => chars.next().is_none(),
    }
}

/// Whether `s`'s opening `{` closes at its very end (`{a}{b}` does not).
fn matches_closing(s: &str) -> bool {
    let mut depth = 0i32;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return i == s.len() - 1;
                }
            }
            _ => {}
        }
    }
    false
}

/// A script's LaTeX: always braced (`x^{2}`), so the output reads the same
/// whatever the script holds.
fn script(s: &str) -> String {
    format!("{{{s}}}")
}

/// A base that already carries a script (`x^{2}` under another `^`) is
/// grouped, so the second script does not double the first.
fn base(s: &str) -> String {
    if s.is_empty() {
        "{}".to_string()
    } else {
        atom(s)
    }
}

fn conv(n: XmlNode, depth: usize) -> String {
    if depth > MAX_DEPTH || !n.is_element() {
        return String::new();
    }
    match name(n) {
        "annotation" | "annotation-xml" | "none" | "mprescripts" | "malignmark" | "maligngroup" => {
            String::new()
        }
        "mi" => mi(n),
        "mn" => chars_latex(&token_text(n), false),
        "mo" => {
            let t = token_text(n);
            chars_latex(&t, true)
        }
        "mtext" => text(&token_text_raw(n)),
        "ms" => {
            let l = attr(n, "lquote").unwrap_or("\"");
            let r = attr(n, "rquote").unwrap_or("\"");
            text(&format!("{l}{}{r}", token_text_raw(n)))
        }
        "mspace" => mspace(n),
        "mrow" | "math" | "mstyle" | "mpadded" | "merror" | "semantics" | "mtd" => mrow(n, depth),
        "maction" => arg(n, 0, depth),
        "mphantom" => format!("\\phantom{{{}}}", conv_children(n, depth)),
        "mfrac" => {
            let (num, den) = (arg(n, 0, depth), arg(n, 1, depth));
            if attr(n, "linethickness")
                .is_some_and(|t| t.trim().trim_end_matches("px") == "0" || t.trim() == "0pt")
            {
                format!("\\genfrac{{}}{{}}{{0pt}}{{}}{{{num}}}{{{den}}}")
            } else if attr(n, "bevelled") == Some("true") {
                format!("{}/{}", atom(&num), atom(&den))
            } else {
                format!("\\frac{{{num}}}{{{den}}}")
            }
        }
        "msqrt" => format!("\\sqrt{{{}}}", conv_children(n, depth)),
        "mroot" => format!("\\sqrt[{}]{{{}}}", arg(n, 1, depth), arg(n, 0, depth)),
        "msub" => format!("{}_{}", base(&arg(n, 0, depth)), script(&arg(n, 1, depth))),
        "msup" => format!("{}^{}", base(&arg(n, 0, depth)), script(&arg(n, 1, depth))),
        "msubsup" => format!(
            "{}_{}^{}",
            base(&arg(n, 0, depth)),
            script(&arg(n, 1, depth)),
            script(&arg(n, 2, depth))
        ),
        "munder" => under_over(n, depth, Some(1), None),
        "mover" => under_over(n, depth, None, Some(1)),
        "munderover" => under_over(n, depth, Some(1), Some(2)),
        "mmultiscripts" => multiscripts(n, depth),
        "mfenced" => mfenced(n, depth),
        "mtable" => mtable(n, depth),
        "menclose" => {
            let inner = conv_children(n, depth);
            let notation = attr(n, "notation").unwrap_or("longdiv");
            if notation.split_whitespace().any(|t| t == "radical") {
                format!("\\sqrt{{{inner}}}")
            } else if notation
                .split_whitespace()
                .any(|t| t == "box" || t == "roundedbox")
            {
                format!("\\boxed{{{inner}}}")
            } else if notation.split_whitespace().any(|t| t == "updiagonalstrike") {
                format!("\\cancel{{{inner}}}")
            } else {
                inner
            }
        }
        _ => conv_children(n, depth),
    }
}

/// A token's text without collapsing (for `mtext`, whose spaces matter),
/// newlines folded to spaces.
fn token_text_raw(n: XmlNode) -> String {
    let raw: String = n
        .descendants()
        .filter(|d| d.is_text())
        .filter_map(|d| d.text())
        .collect();
    raw.replace(['\n', '\r', '\t'], " ").trim().to_string()
}

/// `\text{…}` with LaTeX's text-mode specials escaped; empty for blank text.
fn text(s: &str) -> String {
    if s.trim().is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\textbackslash{}"),
            '{' | '}' | '$' | '%' | '&' | '#' | '_' => {
                out.push('\\');
                out.push(c);
            }
            '^' => out.push_str("\\^{}"),
            '~' => out.push_str("\\~{}"),
            _ => out.push(c),
        }
    }
    format!("\\text{{{out}}}")
}

fn mspace(n: XmlNode) -> String {
    let width = attr(n, "width").unwrap_or("").trim();
    let em: Option<f64> = width.strip_suffix("em").and_then(|v| v.trim().parse().ok());
    match em {
        Some(w) if w >= 2.0 => "\\qquad ".into(),
        Some(w) if w >= 1.0 => "\\quad ".into(),
        Some(w) if w > 0.0 && w < 0.2 => "\\,".into(),
        _ if width.is_empty() => String::new(),
        _ => "\\ ".into(),
    }
}

/// Multi-letter identifiers LaTeX has an operator command for.
const FUNCTIONS: &[&str] = &[
    "arccos", "arcsin", "arctan", "arg", "cos", "cosh", "cot", "coth", "csc", "deg", "det", "dim",
    "exp", "gcd", "hom", "inf", "ker", "lg", "lim", "liminf", "limsup", "ln", "log", "max", "min",
    "Pr", "sec", "sin", "sinh", "sup", "tan", "tanh",
];

fn mi(n: XmlNode) -> String {
    let t = token_text(n);
    if t.is_empty() {
        return String::new();
    }
    let single = t.chars().count() == 1;
    let variant = attr(n, "mathvariant");
    if !single && variant.is_none_or(|v| v == "normal") && FUNCTIONS.contains(&t.as_str()) {
        return format!("\\{t}");
    }
    let body = chars_latex(&t, false);
    let letters = t.chars().all(char::is_alphanumeric);
    let wrap = match variant {
        // A single letter is italic by default; a word, upright.
        None if single => None,
        None | Some("normal") if letters && !(single && is_symbolic(&t)) => Some("mathrm"),
        Some("bold") => Some("mathbf"),
        Some("italic") if !single => Some("mathit"),
        Some("bold-italic") => Some("boldsymbol"),
        Some("double-struck") => Some("mathbb"),
        Some("script") | Some("bold-script") => Some("mathcal"),
        Some("fraktur") | Some("bold-fraktur") => Some("mathfrak"),
        Some("sans-serif") | Some("bold-sans-serif") | Some("sans-serif-italic") => Some("mathsf"),
        Some("monospace") => Some("mathtt"),
        _ => None,
    };
    match wrap {
        Some(cmd) => format!("\\{cmd}{{{body}}}"),
        None => body,
    }
}

/// A character LaTeX writes as a command of its own (`π` → `\pi`): an
/// upright variant cannot be expressed by `\mathrm` around it.
fn is_symbolic(t: &str) -> bool {
    t.chars().all(|c| symbol(c).is_some())
}

/// Each character's LaTeX, joined. `op` marks operator text, where a few
/// ASCII characters read as operators (`{` → `\{`, `|` stays).
fn chars_latex(t: &str, op: bool) -> String {
    let mut out = String::new();
    for c in t.chars() {
        let piece: String = match c {
            // Invisible operators: function application, times, separator, plus.
            '\u{2061}'..='\u{2064}' | '\u{200b}' => continue,
            '{' | '}' | '#' | '$' | '%' | '&' | '_' => format!("\\{c}"),
            '\\' => "\\backslash".into(),
            '~' => "\\sim".into(),
            '^' if op => "\\hat{}".into(),
            '^' => "\\^{}".into(),
            ' ' | '\u{a0}' => " ".into(),
            _ => match symbol(c) {
                Some(s) => s.to_string(),
                None => c.to_string(),
            },
        };
        push(&mut out, &piece);
    }
    out
}

/// LaTeX for the characters formulas draw from that are not ASCII.
fn symbol(c: char) -> Option<&'static str> {
    Some(match c {
        // Greek, lower case.
        'α' => "\\alpha",
        'β' => "\\beta",
        'γ' => "\\gamma",
        'δ' => "\\delta",
        'ε' => "\\varepsilon",
        'ϵ' => "\\epsilon",
        'ζ' => "\\zeta",
        'η' => "\\eta",
        'θ' => "\\theta",
        'ϑ' => "\\vartheta",
        'ι' => "\\iota",
        'κ' => "\\kappa",
        'λ' => "\\lambda",
        'μ' | 'µ' => "\\mu",
        'ν' => "\\nu",
        'ξ' => "\\xi",
        'ο' => "o",
        'π' => "\\pi",
        'ϖ' => "\\varpi",
        'ρ' => "\\rho",
        'ϱ' => "\\varrho",
        'σ' => "\\sigma",
        'ς' => "\\varsigma",
        'τ' => "\\tau",
        'υ' => "\\upsilon",
        'φ' => "\\varphi",
        'ϕ' => "\\phi",
        'χ' => "\\chi",
        'ψ' => "\\psi",
        'ω' => "\\omega",
        // Greek, upper case (the ones Latin letters do not stand in for).
        'Γ' => "\\Gamma",
        'Δ' => "\\Delta",
        'Θ' => "\\Theta",
        'Λ' => "\\Lambda",
        'Ξ' => "\\Xi",
        'Π' => "\\Pi",
        'Σ' => "\\Sigma",
        'Υ' => "\\Upsilon",
        'Φ' => "\\Phi",
        'Ψ' => "\\Psi",
        'Ω' => "\\Omega",
        // Binary operators.
        '−' => "-",
        '±' => "\\pm",
        '∓' => "\\mp",
        '×' => "\\times",
        '÷' => "\\div",
        '·' | '⋅' => "\\cdot",
        '∗' => "\\ast",
        '∘' => "\\circ",
        '∙' => "\\bullet",
        '⊕' => "\\oplus",
        '⊖' => "\\ominus",
        '⊗' => "\\otimes",
        '⊙' => "\\odot",
        '∧' => "\\wedge",
        '∨' => "\\vee",
        '∩' => "\\cap",
        '∪' => "\\cup",
        '∖' => "\\setminus",
        '⁄' | '∕' => "/",
        // Relations.
        '≤' | '⩽' => "\\leq",
        '≥' | '⩾' => "\\geq",
        '≠' => "\\neq",
        '≈' => "\\approx",
        '≡' => "\\equiv",
        '≅' => "\\cong",
        '≃' => "\\simeq",
        '∼' => "\\sim",
        '∝' => "\\propto",
        '≪' => "\\ll",
        '≫' => "\\gg",
        '≺' => "\\prec",
        '≻' => "\\succ",
        '∈' => "\\in",
        '∉' => "\\notin",
        '∋' => "\\ni",
        '⊂' => "\\subset",
        '⊃' => "\\supset",
        '⊆' => "\\subseteq",
        '⊇' => "\\supseteq",
        '⊄' => "\\not\\subset",
        '∣' => "\\mid",
        '∥' => "\\parallel",
        '⊥' => "\\perp",
        '⊢' => "\\vdash",
        '⊨' => "\\models",
        '≔' => "\\coloneqq",
        '≝' => "\\stackrel{\\text{def}}{=}",
        // Arrows.
        '→' => "\\rightarrow",
        '←' => "\\leftarrow",
        '↔' => "\\leftrightarrow",
        '⇒' => "\\Rightarrow",
        '⇐' => "\\Leftarrow",
        '⇔' => "\\Leftrightarrow",
        '↦' => "\\mapsto",
        '↑' => "\\uparrow",
        '↓' => "\\downarrow",
        '⟶' => "\\longrightarrow",
        '⟹' => "\\Longrightarrow",
        '⟺' => "\\Longleftrightarrow",
        // Large operators.
        '∑' => "\\sum",
        '∏' => "\\prod",
        '∐' => "\\coprod",
        '∫' => "\\int",
        '∬' => "\\iint",
        '∭' => "\\iiint",
        '∮' => "\\oint",
        '⋃' => "\\bigcup",
        '⋂' => "\\bigcap",
        '⨁' => "\\bigoplus",
        '⨂' => "\\bigotimes",
        '⋁' => "\\bigvee",
        '⋀' => "\\bigwedge",
        // Delimiters.
        '⟨' | '〈' => "\\langle",
        '⟩' | '〉' => "\\rangle",
        '⌈' => "\\lceil",
        '⌉' => "\\rceil",
        '⌊' => "\\lfloor",
        '⌋' => "\\rfloor",
        '‖' => "\\|",
        // Miscellaneous.
        '∞' => "\\infty",
        '∂' => "\\partial",
        '∇' => "\\nabla",
        '∀' => "\\forall",
        '∃' => "\\exists",
        '∄' => "\\nexists",
        '¬' => "\\neg",
        '∅' => "\\emptyset",
        'ℵ' => "\\aleph",
        'ℏ' => "\\hbar",
        'ℓ' => "\\ell",
        '℘' => "\\wp",
        'ℜ' => "\\Re",
        'ℑ' => "\\Im",
        'ℕ' => "\\mathbb{N}",
        'ℤ' => "\\mathbb{Z}",
        'ℚ' => "\\mathbb{Q}",
        'ℝ' => "\\mathbb{R}",
        'ℂ' => "\\mathbb{C}",
        '°' => "^{\\circ}",
        '′' => "'",
        '″' => "''",
        '…' => "\\ldots",
        '⋯' => "\\cdots",
        '⋮' => "\\vdots",
        '⋱' => "\\ddots",
        '√' => "\\surd",
        '∠' => "\\angle",
        '△' => "\\triangle",
        '□' => "\\square",
        '∴' => "\\therefore",
        '∵' => "\\because",
        _ => return None,
    })
}

/// An `mrow`: its children, with a stretchy fence pair (LibreOffice's
/// `left( … right)`: `<mo fence="true" stretchy="true">` at both ends) as
/// `\left( … \right)`.
fn mrow(n: XmlNode, depth: usize) -> String {
    let kids: Vec<XmlNode> = elems(n).collect();
    let stretchy_fence = |c: &XmlNode| {
        name(*c) == "mo"
            && attr(*c, "fence") == Some("true")
            && attr(*c, "stretchy") == Some("true")
    };
    if kids.len() >= 2 && stretchy_fence(&kids[0]) && stretchy_fence(&kids[kids.len() - 1]) {
        let mut out = format!("\\left{}", fence(&token_text(kids[0])));
        for c in &kids[1..kids.len() - 1] {
            push(&mut out, &conv(*c, depth + 1));
        }
        push(
            &mut out,
            &format!("\\right{}", fence(&token_text(kids[kids.len() - 1]))),
        );
        return out;
    }
    conv_children(n, depth)
}

/// A delimiter after `\left`/`\right`; an empty one is `.` (no fence).
fn fence(t: &str) -> String {
    let t = t.trim();
    match t {
        "" => ".".into(),
        "{" => "\\{".into(),
        "}" => "\\}".into(),
        "|" | "∣" => "|".into(),
        "‖" | "∥" => "\\|".into(),
        _ => {
            let mut chars = t.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) => symbol(c).map_or_else(|| c.to_string(), str::to_string),
                _ => ".".into(),
            }
        }
    }
}

/// Accents `mover` draws over its base (the overscript's operator text).
fn over_accent(t: &str) -> Option<&'static str> {
    Some(match t {
        "^" | "ˆ" | "\u{302}" => "\\hat",
        "¯" | "‾" | "_" | "\u{305}" | "\u{304}" | "―" | "—" | "-" | "−" => "\\overline",
        "→" | "\u{20d7}" => "\\vec",
        "←" => "\\overleftarrow",
        "↔" => "\\overleftrightarrow",
        "~" | "˜" | "\u{303}" | "∼" => "\\tilde",
        "˙" | "." | "\u{307}" | "⋅" => "\\dot",
        "¨" | ".." | "\u{308}" => "\\ddot",
        "ˇ" | "\u{30c}" => "\\check",
        "˘" | "\u{306}" => "\\breve",
        "´" | "\u{301}" => "\\acute",
        "`" | "\u{300}" => "\\grave",
        "⏞" | "︷" => "\\overbrace",
        "⌢" => "\\overgroup",
        _ => return None,
    })
}

fn under_accent(t: &str) -> Option<&'static str> {
    Some(match t {
        "¯" | "‾" | "_" | "\u{332}" | "―" | "—" | "-" | "−" => "\\underline",
        "⏟" | "︸" => "\\underbrace",
        _ => return None,
    })
}

/// Whether a base takes limits as `_`/`^` scripts: a large operator
/// (`∑`, `∫`, …) or an operator-named identifier (`lim`, `max`).
fn takes_limits(base_node: XmlNode, base: &str) -> bool {
    matches!(
        base,
        "\\sum"
            | "\\prod"
            | "\\coprod"
            | "\\int"
            | "\\iint"
            | "\\iiint"
            | "\\oint"
            | "\\bigcup"
            | "\\bigcap"
            | "\\bigoplus"
            | "\\bigotimes"
            | "\\bigvee"
            | "\\bigwedge"
            | "\\lim"
            | "\\liminf"
            | "\\limsup"
            | "\\max"
            | "\\min"
            | "\\sup"
            | "\\inf"
            | "\\det"
            | "\\gcd"
            | "\\Pr"
    ) || (name(base_node) == "mo" && attr(base_node, "largeop") == Some("true"))
}

/// `munder` / `mover` / `munderover`: limits on a large operator as scripts,
/// an accent as its command, else `\underset` / `\overset`.
fn under_over(n: XmlNode, depth: usize, under: Option<usize>, over: Option<usize>) -> String {
    let Some(base_node) = elems(n).next() else {
        return String::new();
    };
    let b = conv(base_node, depth + 1);
    let script_node = |i: Option<usize>| i.and_then(|i| elems(n).nth(i));
    let (un, ov) = (script_node(under), script_node(over));
    let u = un.map(|x| conv(x, depth + 1)).unwrap_or_default();
    let o = ov.map(|x| conv(x, depth + 1)).unwrap_or_default();
    if takes_limits(base_node, &b) {
        let mut out = b;
        if un.is_some() {
            out.push('_');
            out.push_str(&script(&u));
        }
        if ov.is_some() {
            out.push('^');
            out.push_str(&script(&o));
        }
        return out;
    }
    let mut out = b;
    if let Some(un) = un {
        let accent = (name(un) == "mo")
            .then(|| under_accent(&token_text(un)))
            .flatten();
        out = match accent {
            Some(cmd) => format!("{cmd}{{{out}}}"),
            None => format!("\\underset{{{u}}}{{{out}}}"),
        };
    }
    if let Some(ov) = ov {
        let accent = (name(ov) == "mo")
            .then(|| over_accent(&token_text(ov)))
            .flatten();
        out = match accent {
            Some(cmd) => format!("{cmd}{{{out}}}"),
            None => format!("\\overset{{{o}}}{{{out}}}"),
        };
    }
    out
}

/// `mmultiscripts`: `base (sub sup)* [<mprescripts/> (sub sup)*]` —
/// prescripts on an empty group before the base, postscripts after it.
fn multiscripts(n: XmlNode, depth: usize) -> String {
    let kids: Vec<XmlNode> = elems(n).collect();
    let Some((&first, rest)) = kids.split_first() else {
        return String::new();
    };
    let split = rest.iter().position(|c| name(*c) == "mprescripts");
    let (post, pre) = match split {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, &[][..]),
    };
    let pairs = |list: &[XmlNode]| {
        let mut s = String::new();
        for pair in list.chunks(2) {
            let sub = conv(pair[0], depth + 1);
            let sup = pair.get(1).map(|x| conv(*x, depth + 1)).unwrap_or_default();
            if !sub.is_empty() {
                s.push('_');
                s.push_str(&script(&sub));
            }
            if !sup.is_empty() {
                s.push('^');
                s.push_str(&script(&sup));
            }
        }
        s
    };
    let mut out = String::new();
    let pre = pairs(pre);
    if !pre.is_empty() {
        out.push_str("{}");
        out.push_str(&pre);
    }
    out.push_str(&base(&conv(first, depth + 1)));
    out.push_str(&pairs(post));
    out
}

/// `mfenced`: its children between `open` and `close` (default parens),
/// separated by `separators` (default `,`; the last one repeats).
fn mfenced(n: XmlNode, depth: usize) -> String {
    let open = attr(n, "open").unwrap_or("(");
    let close = attr(n, "close").unwrap_or(")");
    let seps: Vec<char> = attr(n, "separators")
        .unwrap_or(",")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let mut out = format!("\\left{}", fence(open));
    for (i, c) in elems(n).enumerate() {
        if i > 0 {
            if let Some(sep) = seps.get(i - 1).or(seps.last()) {
                push(&mut out, &chars_latex(&sep.to_string(), true));
            }
        }
        push(&mut out, &conv(c, depth + 1));
    }
    push(&mut out, &format!("\\right{}", fence(close)));
    out
}

/// `mtable`: a `matrix` environment, rows `\\`-separated, cells `&`; an
/// `mlabeledtr`'s label cell (its first) is left out.
fn mtable(n: XmlNode, depth: usize) -> String {
    let rows: Vec<String> = elems(n)
        .filter(|r| matches!(name(*r), "mtr" | "mlabeledtr"))
        .map(|r| {
            let skip = usize::from(name(r) == "mlabeledtr");
            elems(r)
                .skip(skip)
                .map(|c| conv(c, depth + 2))
                .collect::<Vec<_>>()
                .join(" & ")
        })
        .collect();
    format!("\\begin{{matrix}}{}\\end{{matrix}}", rows.join(" \\\\ "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn latex(body: &str) -> String {
        let xml = format!(
            r#"<math xmlns="{MATHML_NS}" display="block"><semantics>{body}<annotation encoding="StarMath 5.0">ignored</annotation></semantics></math>"#
        );
        let doc = roxmltree::Document::parse(&xml).unwrap();
        to_latex(doc.root_element())
    }

    #[test]
    fn scripts_fractions_and_roots() {
        assert_eq!(latex("<msup><mi>x</mi><mn>2</mn></msup>"), "x^{2}");
        assert_eq!(
            latex(
                "<mrow><mi>x</mi><mo>=</mo><mfrac><mrow><mo>−</mo><mi>b</mi><mo>±</mo>\
                 <msqrt><msup><mi>b</mi><mn>2</mn></msup><mo>−</mo><mn>4</mn><mi>a</mi>\
                 <mi>c</mi></msqrt></mrow><mrow><mn>2</mn><mi>a</mi></mrow></mfrac></mrow>"
            ),
            "x=\\frac{-b\\pm\\sqrt{b^{2}-4ac}}{2a}"
        );
        assert_eq!(latex("<mroot><mi>x</mi><mn>3</mn></mroot>"), "\\sqrt[3]{x}");
        assert_eq!(
            latex("<msubsup><mi>x</mi><mi>i</mi><mn>2</mn></msubsup>"),
            "x_{i}^{2}"
        );
        // A scripted base is grouped before the next script.
        assert_eq!(
            latex("<msup><msub><mi>x</mi><mi>i</mi></msub><mn>2</mn></msup>"),
            "{x_{i}}^{2}"
        );
        assert_eq!(
            latex("<mfrac linethickness=\"0\"><mi>n</mi><mi>k</mi></mfrac>"),
            "\\genfrac{}{}{0pt}{}{n}{k}"
        );
    }

    #[test]
    fn large_operators_functions_and_fences() {
        assert_eq!(
            latex(
                "<mrow><munderover><mo>∑</mo><mrow><mi>i</mi><mo>=</mo><mn>1</mn></mrow>\
                 <mi>n</mi></munderover><msub><mi>α</mi><mi>i</mi></msub><mo>≤</mo>\
                 <mi mathvariant=\"normal\">sin</mi><mrow><mo fence=\"true\" form=\"prefix\" \
                 stretchy=\"true\">(</mo><mi>x</mi><mo fence=\"true\" form=\"postfix\" \
                 stretchy=\"true\">)</mo></mrow></mrow>"
            ),
            "\\sum_{i=1}^{n}\\alpha_{i}\\leq\\sin\\left(x\\right)"
        );
        assert_eq!(
            latex("<munder><mi>lim</mi><mrow><mi>x</mi><mo>→</mo><mn>0</mn></mrow></munder>"),
            "\\lim_{x\\rightarrow0}"
        );
        assert_eq!(
            latex("<mfenced open=\"{\" close=\"\"><mi>a</mi><mi>b</mi></mfenced>"),
            "\\left\\{a,b\\right."
        );
        // A control word followed by a letter keeps them apart.
        assert_eq!(latex("<mi>π</mi><mi>r</mi>"), "\\pi r");
    }

    #[test]
    fn accents_text_variants_and_tables() {
        assert_eq!(
            latex("<mover accent=\"true\"><mi>v</mi><mo>→</mo></mover>"),
            "\\vec{v}"
        );
        assert_eq!(
            latex("<mover><mi>x</mi><mo>¯</mo></mover>"),
            "\\overline{x}"
        );
        assert_eq!(
            latex("<mover><mi>x</mi><mi>def</mi></mover>"),
            "\\overset{\\mathrm{def}}{x}"
        );
        assert_eq!(latex("<mtext>if x &gt; 0</mtext>"), "\\text{if x > 0}");
        assert_eq!(latex("<mi mathvariant=\"bold\">v</mi>"), "\\mathbf{v}");
        assert_eq!(
            latex("<mi mathvariant=\"double-struck\">R</mi>"),
            "\\mathbb{R}"
        );
        assert_eq!(latex("<mi>speed</mi>"), "\\mathrm{speed}");
        assert_eq!(
            latex(
                "<mrow><mo fence=\"true\" stretchy=\"true\">(</mo><mtable><mtr><mtd><mn>1</mn></mtd>\
                 <mtd><mn>0</mn></mtd></mtr><mtr><mtd><mn>0</mn></mtd><mtd><mn>1</mn></mtd></mtr>\
                 </mtable><mo fence=\"true\" stretchy=\"true\">)</mo></mrow>"
            ),
            "\\left(\\begin{matrix}1 & 0 \\\\ 0 & 1\\end{matrix}\\right)"
        );
        // The StarMath annotation never leaks; an empty formula is empty.
        assert_eq!(latex(""), "");
        assert_eq!(latex("<mi>{</mi><mo>%</mo>"), "\\{\\%");
    }

    /// `body` (a `<math>`'s content) parsed on a thread with room for
    /// roxmltree's own per-level recursion — production input is capped
    /// by `DOCLING_RS_MAX_XML_DEPTH` before it gets here — then converted
    /// on a thread with `stack` bytes, as a runtime worker would.
    fn latex_on_stack(body: String, stack: usize) -> String {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(move || {
                let xml = format!(r#"<math xmlns="{MATHML_NS}">{body}</math>"#);
                let doc = roxmltree::Document::parse(&xml).unwrap();
                let root = doc.root_element();
                std::thread::scope(|scope| {
                    std::thread::Builder::new()
                        .stack_size(stack)
                        .spawn_scoped(scope, || to_latex(root))
                        .unwrap()
                        .join()
                        .expect("no stack overflow")
                })
            })
            .unwrap()
            .join()
            .unwrap()
    }

    /// Nothing past the depth cap is read, and nothing overflows — the
    /// conversion on a 1 MiB thread, in a debug build too.
    #[test]
    fn deep_nesting_is_bounded() {
        let deep = "<mrow><msqrt>".repeat(200) + "<mi>x</mi>" + &"</msqrt></mrow>".repeat(200);
        let out = latex_on_stack(deep, 1 << 20);
        assert!(!out.contains('x'), "past the cap: {out}");
        // A deep but real formula — fractions nested 20 levels, 40 MathML
        // levels — converts in full on the same small stack.
        let frac = "<mfrac><mi>a</mi>".repeat(20) + "<mi>b</mi>" + &"</mfrac>".repeat(20);
        let out = latex_on_stack(frac, 1 << 20);
        assert_eq!(out.matches("\\frac").count(), 20, "{out}");
        assert!(out.contains('b'), "{out}");
    }
}
