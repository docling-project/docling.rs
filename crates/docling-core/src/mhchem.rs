//! mhchem's `\ce{…}` and `\pu{…}` as Typst math (#1377) — the common
//! subset chemistry in Markdown / LaTeX math writes: Typst has no mhchem,
//! and a formula holding one used to go to the Typst export as raw LaTeX.
//!
//! A `\ce` argument is read as mhchem reads it, token by token (whitespace
//! separates them):
//!
//! * a species — an optional coefficient (`2`, `0.5`), an optional isotope
//!   prefix (`^{14}_{6}`), the formula (elements, their counts as
//!   subscripts, `( )` / `[ ]` groups, bonds `-` `=` `#` as text), a charge (`^2-`,
//!   `^{3+}`, or a bare trailing `+` / `-`), a state (`(aq)`, `(s)`, `(l)`,
//!   `(g)`); hydrate parts joined by `.` / `*` (a `·`); the electron `e-`
//!   stays italic — `upright(C a C O_(3))`, `5 e^(-)`;
//! * an operator `+`, an arrow (`->`, `<-`, `<->`, `<-->`, `<=>`, `<=>>`,
//!   `<<=>`) with up to two `[…]` labels set over and under it
//!   (`limits(⟶)^(Δ)`), `^` (a gas, `↑`) and `v` (a precipitate, `↓`);
//! * `$…$`, which is LaTeX math.
//!
//! Anything outside this subset returns `None`, and the caller keeps the
//! whole formula LaTeX (`#raw(…, lang: "latex")`), as before.
//!
//! `\pu{25 kJ mol-1}`: numbers as they are, units upright with their
//! exponents (`25 "kJ" "mol"^(-1)`).

use crate::typst::latex_to_typst_math;

/// `\ce{arg}` as Typst math, `None` outside the subset.
pub(crate) fn ce(arg: &str) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    for token in tokens(arg)? {
        out.push(match token {
            Token::Math(latex) => latex_to_typst_math(&latex)?,
            Token::Word(w) => word(&w)?,
        });
    }
    (!out.is_empty()).then(|| out.join(" "))
}

/// `\pu{arg}` as Typst math, `None` outside the subset.
pub(crate) fn pu(arg: &str) -> Option<String> {
    let mut out: Vec<String> = Vec::new();
    for t in arg.split_whitespace() {
        if t.parse::<f64>().is_ok() || t.chars().all(|c| c.is_ascii_digit() || c == '.') {
            out.push(t.to_string());
            continue;
        }
        // A unit and its exponent: `mol-1`, `m2`, `s^-1`.
        let split = t
            .char_indices()
            .find(|&(_, c)| c == '^' || c == '-' || c.is_ascii_digit())
            .map_or(t.len(), |(i, _)| i);
        let (unit, exp) = t.split_at(split);
        let exp = exp.trim_start_matches('^');
        if unit.is_empty()
            || !unit
                .chars()
                .all(|c| c.is_alphabetic() || matches!(c, '°' | '%'))
            || !(exp.is_empty()
                || exp
                    .strip_prefix('-')
                    .unwrap_or(exp)
                    .chars()
                    .all(|c| c.is_ascii_digit())
                    && exp != "-")
        {
            return None;
        }
        let mut u = crate::typst::string_lit(unit);
        if !exp.is_empty() {
            u.push_str(&format!("^({exp})"));
        }
        out.push(u);
    }
    (!out.is_empty()).then(|| out.join(" "))
}

enum Token {
    Word(String),
    Math(String),
}

/// The argument's whitespace-separated words, a `$…$` one token of its own,
/// an arrow's `[…]` labels kept with it (they may hold spaces).
fn tokens(arg: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = arg.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        if chars[i] == '$' {
            let end = (i + 1..chars.len()).find(|&k| chars[k] == '$')?;
            out.push(Token::Math(chars[i + 1..end].iter().collect()));
            i = end + 1;
            continue;
        }
        let start = i;
        let mut bracket = 0i32;
        let mut brace = 0i32;
        while i < chars.len() && (bracket > 0 || brace > 0 || !chars[i].is_whitespace()) {
            match chars[i] {
                '[' => bracket += 1,
                ']' => bracket -= 1,
                '{' => brace += 1,
                '}' => brace -= 1,
                _ => {}
            }
            i += 1;
        }
        if bracket != 0 || brace != 0 {
            return None;
        }
        out.push(Token::Word(chars[start..i].iter().collect()));
    }
    Some(out)
}

const ARROWS: &[(&str, &str)] = &[
    ("<=>>", "⇌"),
    ("<<=>", "⇌"),
    ("<-->", "⇄"),
    ("<=>", "⇌"),
    ("<->", "⟷"),
    ("->", "⟶"),
    ("<-", "⟵"),
];

/// One word: an operator, an arrow, a gas / precipitate mark, or species.
fn word(w: &str) -> Option<String> {
    match w {
        "+" => return Some("+".into()),
        "^" => return Some("↑".into()),
        "v" => return Some("↓".into()),
        "=" => return Some("=".into()),
        _ => {}
    }
    for (spelling, arrow) in ARROWS {
        if let Some(rest) = w.strip_prefix(spelling) {
            return arrow_with_labels(arrow, rest);
        }
    }
    species_chain(w)
}

/// An arrow and its `[above][below]` labels: each label is LaTeX math when
/// it holds a macro or `$…$`, else mhchem text itself (`->[H2O]`).
fn arrow_with_labels(arrow: &str, rest: &str) -> Option<String> {
    let mut labels = Vec::new();
    let mut rest = rest;
    while let Some(inner) = rest.strip_prefix('[') {
        let mut depth = 0i32;
        let close = inner.char_indices().find(|&(_, c)| {
            match c {
                '[' | '{' => depth += 1,
                ']' if depth == 0 => return true,
                ']' | '}' => depth -= 1,
                _ => {}
            }
            false
        })?;
        labels.push(&inner[..close.0]);
        rest = &inner[close.0 + 1..];
    }
    if !rest.is_empty() || labels.len() > 2 {
        return None;
    }
    let label = |l: &str| -> Option<String> {
        let l = l.trim();
        if l.is_empty() {
            Some(String::new())
        } else if l.contains('\\') || l.contains('$') {
            latex_to_typst_math(l.trim_matches('$'))
        } else {
            ce(l)
        }
    };
    let above = match labels.first() {
        Some(l) => label(l)?,
        None => String::new(),
    };
    let below = match labels.get(1) {
        Some(l) => label(l)?,
        None => String::new(),
    };
    if above.is_empty() && below.is_empty() {
        return Some(arrow.to_string());
    }
    let mut out = format!("limits({arrow})");
    if !above.is_empty() {
        out.push_str(&format!("^({above})"));
    }
    if !below.is_empty() {
        out.push_str(&format!("_({below})"));
    }
    Some(out)
}

/// Species joined by a hydrate dot (`.` / `*` after a formula, not inside
/// a leading coefficient).
fn species_chain(w: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut seen_letter = false;
    for (i, c) in w.char_indices() {
        if c.is_alphabetic() {
            seen_letter = true;
        }
        if (c == '*' || c == '.' || c == '·') && seen_letter {
            parts.push(&w[start..i]);
            start = i + c.len_utf8();
            seen_letter = false;
        }
    }
    parts.push(&w[start..]);
    let rendered = parts.into_iter().map(species).collect::<Option<Vec<_>>>()?;
    Some(rendered.join(" · "))
}

/// One species: coefficient, isotope prefix, formula, charge, state.
fn species(w: &str) -> Option<String> {
    let mut s = w;
    if s.is_empty() {
        return None;
    }
    // The coefficient: digits (a decimal or fraction) before the formula.
    let coef_len = s
        .char_indices()
        .take_while(|&(_, c)| c.is_ascii_digit() || c == '.' || c == '/')
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    let coefficient = &s[..coef_len];
    s = &s[coef_len..];
    if s.is_empty() {
        // A bare number (`2`): mhchem prints it as is.
        return Some(coefficient.to_string());
    }
    // A state of aggregation at the end: `(aq)`, `(s)`, `(l)`, `(g)`.
    let mut state = None;
    if let Some(open) = s.rfind('(') {
        let tail = &s[open..];
        if tail.len() > 2
            && tail.ends_with(')')
            && tail[1..tail.len() - 1]
                .chars()
                .all(|c| c.is_ascii_lowercase())
        {
            state = Some(tail.to_string());
            s = &s[..open];
        }
    }
    // An isotope prefix: `^{A}_{Z}` / `^A_Z` (either may be missing).
    let mut prefix = String::new();
    if s.starts_with(['^', '_']) {
        let (sup, sub, rest) = isotope_prefix(s)?;
        prefix = String::from("\"\"");
        if let Some(sub) = sub {
            prefix.push_str(&format!("_({sub})"));
        }
        if let Some(sup) = sup {
            prefix.push_str(&format!("^({sup})"));
        }
        s = rest;
    }
    // The charge: `^…` to the end, or a bare trailing `+` / `-` run.
    let (body, charge) = split_charge(s)?;
    let mut out = String::new();
    if !coefficient.is_empty() {
        out.push_str(coefficient);
        out.push(' ');
    }
    if body == "e" {
        // The electron: italic, as mhchem sets it.
        out.push('e');
    } else {
        let formula = formula(body)?;
        out.push_str(&prefix);
        if !prefix.is_empty() {
            out.push(' ');
        }
        out.push_str("upright(");
        out.push_str(&formula);
        if let Some(c) = &charge {
            out.push_str(&format!("^({c})"));
        }
        out.push(')');
        if let Some(state) = state {
            out.push(' ');
            out.push_str(&crate::typst::string_lit(&state));
        }
        return Some(out);
    }
    if let Some(c) = charge {
        out.push_str(&format!("^({c})"));
    }
    if let Some(state) = state {
        out.push(' ');
        out.push_str(&crate::typst::string_lit(&state));
    }
    Some(out)
}

/// `^{A}_{Z}rest` / `_{Z}^{A}rest` / `^A_Zrest`: the mass and atomic
/// numbers, and what follows.
fn isotope_prefix(s: &str) -> Option<(Option<String>, Option<String>, &str)> {
    let mut sup = None;
    let mut sub = None;
    let mut rest = s;
    while let Some(op) = rest.chars().next().filter(|c| matches!(c, '^' | '_')) {
        let after = &rest[1..];
        let (value, next) = if let Some(inner) = after.strip_prefix('{') {
            let close = inner.find('}')?;
            (&inner[..close], &inner[close + 1..])
        } else {
            let n = after
                .char_indices()
                .take_while(|&(_, c)| c.is_ascii_digit())
                .map(|(i, c)| i + c.len_utf8())
                .last()?;
            (&after[..n], &after[n..])
        };
        if value.is_empty() || !value.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        if op == '^' {
            sup = Some(value.to_string());
        } else {
            sub = Some(value.to_string());
        }
        rest = next;
    }
    Some((sup, sub, rest))
}

/// The formula and its charge: `SO4^2-` → (`SO4`, `2-`), `Fe^{3+}` →
/// (`Fe`, `3+`), `MnO4-` → (`MnO4`, `-`), `H+` → (`H`, `+`). A `-` inside
/// is a bond (`CH3-CH=CH2`), not a charge.
fn split_charge(s: &str) -> Option<(&str, Option<String>)> {
    if let Some(caret) = s.find('^') {
        let (body, charge) = (&s[..caret], &s[caret + 1..]);
        let charge = charge
            .strip_prefix('{')
            .and_then(|c| c.strip_suffix('}'))
            .unwrap_or(charge);
        if body.is_empty()
            || charge.is_empty()
            || !charge
                .chars()
                .all(|c| c.is_ascii_digit() || matches!(c, '+' | '-'))
        {
            return None;
        }
        return Some((body, Some(charge.to_string())));
    }
    let trailing = s.len() - s.trim_end_matches(['+', '-']).len();
    if trailing > 0 && trailing < s.len() {
        let (body, charge) = s.split_at(s.len() - trailing);
        // A bond at the end (`CH3-`) is no charge only when the formula
        // continues; at the end of a species it is one.
        return Some((body, Some(charge.to_string())));
    }
    Some((s, None))
}

/// The formula's atoms: elements (each letter its own atom — Typst reads
/// `Ca` as one identifier), their counts as subscripts, groups, bonds.
fn formula(body: &str) -> Option<String> {
    let chars: Vec<char> = body.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    let mut opened = 0i32;
    while i < chars.len() {
        let c = chars[i];
        match c {
            'A'..='Z' => {
                if !out.is_empty() && !out.ends_with(['(', '[']) {
                    out.push(' ');
                }
                out.push(c);
                i += 1;
                while i < chars.len() && chars[i].is_ascii_lowercase() {
                    out.push(' ');
                    out.push(chars[i]);
                    i += 1;
                }
                continue;
            }
            '0'..='9' => {
                // A count: the subscript of what precedes it.
                if out.is_empty() {
                    return None;
                }
                let start = i;
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
                let n: String = chars[start..i].iter().collect();
                out.push_str(&format!("_({n})"));
                continue;
            }
            '(' | '[' => {
                if !out.is_empty() && !out.ends_with(['(', '[']) {
                    out.push(' ');
                }
                opened += 1;
                out.push(c);
            }
            ')' | ']' => {
                opened -= 1;
                if opened < 0 {
                    return None;
                }
                out.push(c);
            }
            // Bonds as text: math's `-` / `=` would take an operator's
            // spacing, where mhchem sets a short bond (`CH3-CH=CH2`).
            '-' => out.push_str(" \"-\" "),
            '=' => out.push_str(" \"=\" "),
            '#' => out.push_str(" \"≡\" "),
            _ => return None,
        }
        i += 1;
    }
    if opened != 0 || out.is_empty() {
        return None;
    }
    Some(
        out.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace("( ", "(")
            .replace("[ ", "["),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn species_and_reactions() {
        assert_eq!(ce("H2O").as_deref(), Some("upright(H_(2) O)"));
        assert_eq!(ce("SO4^2-").as_deref(), Some("upright(S O_(4)^(2-))"));
        assert_eq!(ce("Fe^{3+}").as_deref(), Some("upright(F e^(3+))"));
        assert_eq!(ce("H+").as_deref(), Some("upright(H^(+))"));
        assert_eq!(
            ce("CuSO4.5H2O").as_deref(),
            Some("upright(C u S O_(4)) · 5 upright(H_(2) O)")
        );
        assert_eq!(
            ce("CH4 + 2O2 -> CO2 + 2H2O").as_deref(),
            Some("upright(C H_(4)) + 2 upright(O_(2)) ⟶ upright(C O_(2)) + 2 upright(H_(2) O)")
        );
        assert_eq!(
            ce("N2 + 3H2 <=> 2NH3").as_deref(),
            Some("upright(N_(2)) + 3 upright(H_(2)) ⇌ 2 upright(N H_(3))")
        );
        assert_eq!(
            ce(r"CaCO3 ->[\Delta] CaO + CO2 ^").as_deref(),
            Some("upright(C a C O_(3)) limits(⟶)^(Δ) upright(C a O) + upright(C O_(2)) ↑")
        );
        assert_eq!(
            ce("Ba^2+ + SO4^2- -> BaSO4 v").as_deref(),
            Some("upright(B a^(2+)) + upright(S O_(4)^(2-)) ⟶ upright(B a S O_(4)) ↓")
        );
        assert_eq!(
            ce("^{14}_{6}C").as_deref(),
            Some("\"\"_(6)^(14) upright(C)")
        );
        assert_eq!(ce("NaCl(aq)").as_deref(), Some("upright(N a C l) \"(aq)\""));
        assert_eq!(
            ce("[Cu(NH3)4]^2+").as_deref(),
            Some("upright([C u (N H_(3))_(4)]^(2+))")
        );
        assert_eq!(
            ce("CH3-CH=CH2").as_deref(),
            Some("upright(C H_(3) \"-\" C H \"=\" C H_(2))")
        );
        assert_eq!(ce("HC#CH").as_deref(), Some("upright(H C \"≡\" C H)"));
        assert_eq!(
            ce("MnO4- + 8H+ + 5e- -> Mn^2+ + 4H2O").as_deref(),
            Some(
                "upright(M n O_(4)^(-)) + 8 upright(H^(+)) + 5 e^(-) ⟶ upright(M n^(2+)) + 4 upright(H_(2) O)"
            )
        );
        assert_eq!(
            ce("A ->[H2O][\\text{heat}] B").as_deref(),
            Some("upright(A) limits(⟶)^(upright(H_(2) O))_(\"heat\") upright(B)")
        );
        // Outside the subset: the caller keeps LaTeX.
        assert_eq!(ce(r"\chemfig{C}"), None);
        assert_eq!(ce("Fe^{x}"), None);
    }

    #[test]
    fn physical_units() {
        assert_eq!(pu("25 kJ mol-1").as_deref(), Some("25 \"kJ\" \"mol\"^(-1)"));
        assert_eq!(pu("9.81 m s^-2").as_deref(), Some("9.81 \"m\" \"s\"^(-2)"));
        assert_eq!(pu("5 kJ/mol"), None);
    }
}
