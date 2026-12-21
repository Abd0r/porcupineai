//! Lightweight, dependency-free LaTeX → Unicode math renderer for the TUI.
//!
//! Converts inline (`$...$`, `\(...\)`) and display (`$$...$$`, `\[...\]`)
//! LaTeX into crisp Unicode suitable for any terminal emulator and theme.
//! Never panics on malformed or truncated input.

/// Render a LaTeX math expression into readable Unicode text.
pub fn render_latex(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    render_slice(&chars, 0, chars.len(), &mut out);
    normalize_spaces(&out)
}

fn render_slice(chars: &[char], start: usize, end: usize, out: &mut String) {
    let mut i = start;
    while i < end {
        let c = chars[i];
        if c == '\\' {
            if i + 1 >= end {
                break;
            }
            let next = chars[i + 1];
            // Escaped spacing / punctuation commands
            match next {
                '{' | '}' | '%' | '$' | '_' | '#' | '&' => {
                    out.push(next);
                    i += 2;
                    continue;
                }
                ',' | ';' | ':' | '!' | ' ' => {
                    if next != '!' {
                        out.push(' ');
                    }
                    i += 2;
                    continue;
                }
                '\\' => {
                    out.push(' ');
                    i += 2;
                    continue;
                }
                _ => {}
            }
            // Alphabetic control sequence
            if next.is_ascii_alphabetic() {
                let mut j = i + 1;
                while j < end && chars[j].is_ascii_alphabetic() {
                    j += 1;
                }
                let cmd: String = chars[i + 1..j].iter().collect();
                i = j;

                // Sizing modifiers (drop)
                if matches!(cmd.as_str(), "left" | "right" | "big" | "Big" | "bigg" | "Bigg") {
                    continue;
                }
                // Single/two-arg commands
                match cmd.as_str() {
                    "frac" | "dfrac" | "tfrac" => {
                        let (num, ni) = read_math_arg(chars, i, end);
                        let (den, di) = read_math_arg(chars, ni, end);
                        i = di;
                        if let Some(vulgar) = vulgar_fraction(num.trim(), den.trim()) {
                            out.push(vulgar);
                        } else {
                            let n = render_latex(&num);
                            let d = render_latex(&den);
                            out.push_str(&format_fraction(&n, &d));
                        }
                        continue;
                    }
                    "sqrt" => {
                        // Optional root index `[n]`
                        let (idx, after_idx) = if i < end && chars[i] == '[' {
                            read_bracket_arg(chars, i, end)
                        } else {
                            (None, i)
                        };
                        let (arg, ni) = read_math_arg(chars, after_idx, end);
                        i = ni;
                        let inner = render_latex(&arg);
                        if let Some(k) = idx {
                            for ch in k.chars() {
                                out.push(to_superscript(ch).unwrap_or(ch));
                            }
                        }
                        out.push('√');
                        if inner.chars().count() > 1 {
                            out.push('(');
                            out.push_str(&inner);
                            out.push(')');
                        } else {
                            out.push_str(&inner);
                        }
                        continue;
                    }
                    "mathbb" => {
                        let (arg, ni) = read_math_arg(chars, i, end);
                        i = ni;
                        for ch in arg.chars() {
                            out.push(to_blackboard(ch).unwrap_or(ch));
                        }
                        continue;
                    }
                    "text" | "mathrm" | "mathbf" | "mathit" | "mathcal" | "mathsf" | "mathtt"
                    | "operatorname" | "boldsymbol" | "bm" => {
                        let (arg, ni) = read_math_arg(chars, i, end);
                        i = ni;
                        out.push_str(&render_latex(&arg));
                        continue;
                    }
                    "overline" | "bar" => {
                        let (arg, ni) = read_math_arg(chars, i, end);
                        i = ni;
                        let inner = render_latex(&arg);
                        for ch in inner.chars() {
                            out.push(ch);
                            out.push('\u{0304}');
                        }
                        continue;
                    }
                    "hat" | "widehat" => {
                        let (arg, ni) = read_math_arg(chars, i, end);
                        i = ni;
                        let inner = render_latex(&arg);
                        for ch in inner.chars() {
                            out.push(ch);
                            out.push('\u{0302}');
                        }
                        continue;
                    }
                    "tilde" | "widetilde" => {
                        let (arg, ni) = read_math_arg(chars, i, end);
                        i = ni;
                        let inner = render_latex(&arg);
                        for ch in inner.chars() {
                            out.push(ch);
                            out.push('\u{0303}');
                        }
                        continue;
                    }
                    "vec" => {
                        let (arg, ni) = read_math_arg(chars, i, end);
                        i = ni;
                        let inner = render_latex(&arg);
                        for ch in inner.chars() {
                            out.push(ch);
                            out.push('\u{20D7}');
                        }
                        continue;
                    }
                    "quad" => {
                        out.push_str("  ");
                        continue;
                    }
                    "qquad" => {
                        out.push_str("    ");
                        continue;
                    }
                    _ => {}
                }
                if let Some(sym) = latex_symbol(&cmd) {
                    out.push_str(sym);
                    // Preserve word boundary if followed directly by a letter
                    if i < end && chars[i].is_ascii_alphabetic() && sym.ends_with(|c: char| c.is_alphabetic()) {
                        out.push(' ');
                    }
                } else {
                    out.push('\\');
                    out.push_str(&cmd);
                }
                continue;
            }
            out.push(next);
            i += 2;
            continue;
        }
        if c == '^' || c == '_' {
            let is_sup = c == '^';
            let (arg, ni) = read_math_arg(chars, i + 1, end);
            i = ni;
            let rendered = render_latex(&arg);
            let converted: Option<String> = rendered
                .chars()
                .map(|ch| {
                    if is_sup {
                        to_superscript(ch)
                    } else {
                        to_subscript(ch)
                    }
                })
                .collect();
            if let Some(s) = converted {
                out.push_str(&s);
            } else if rendered.chars().count() == 1 {
                out.push(c);
                out.push_str(&rendered);
            } else {
                out.push(c);
                out.push('(');
                out.push_str(&rendered);
                out.push(')');
            }
            continue;
        }
        if c == '{' || c == '}' {
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }
}

fn read_bracket_arg(chars: &[char], start: usize, end: usize) -> (Option<String>, usize) {
    if start >= end || chars[start] != '[' {
        return (None, start);
    }
    let mut i = start + 1;
    while i < end && chars[i] != ']' {
        i += 1;
    }
    if i >= end {
        return (None, start);
    }
    let s: String = chars[start + 1..i].iter().collect();
    (Some(s), i + 1)
}

fn read_math_arg(chars: &[char], start: usize, end: usize) -> (String, usize) {
    let mut i = start;
    while i < end && chars[i].is_whitespace() {
        i += 1;
    }
    if i >= end {
        return (String::new(), i);
    }
    if chars[i] == '{' {
        let mut depth = 1usize;
        let mut j = i + 1;
        while j < end && depth > 0 {
            match chars[j] {
                '\\' if j + 1 < end => {
                    j += 2;
                    continue;
                }
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        let inner_end = if depth == 0 { j - 1 } else { j };
        let s: String = chars[i + 1..inner_end].iter().collect();
        return (s, j);
    }
    if chars[i] == '\\' && i + 1 < end && chars[i + 1].is_ascii_alphabetic() {
        let mut j = i + 1;
        while j < end && chars[j].is_ascii_alphabetic() {
            j += 1;
        }
        let s: String = chars[i..j].iter().collect();
        return (s, j);
    }
    (chars[i].to_string(), i + 1)
}

fn vulgar_fraction(num: &str, den: &str) -> Option<char> {
    match (num, den) {
        ("1", "2") => Some('½'),
        ("1", "3") => Some('⅓'),
        ("2", "3") => Some('⅔'),
        ("1", "4") => Some('¼'),
        ("3", "4") => Some('¾'),
        ("1", "5") => Some('⅕'),
        ("2", "5") => Some('⅖'),
        ("3", "5") => Some('⅗'),
        ("4", "5") => Some('⅘'),
        ("1", "6") => Some('⅙'),
        ("5", "6") => Some('⅚'),
        ("1", "8") => Some('⅛'),
        ("3", "8") => Some('⅜'),
        ("5", "8") => Some('⅝'),
        ("7", "8") => Some('⅞'),
        _ => None,
    }
}

fn format_fraction(num: &str, den: &str) -> String {
    let n_simple = num.chars().count() <= 2 && !num.contains(' ');
    let d_simple = den.chars().count() <= 2 && !den.contains(' ');
    match (n_simple, d_simple) {
        (true, true) => format!("{num}/{den}"),
        (true, false) => format!("{num}/({den})"),
        (false, true) => format!("({num})/{den}"),
        (false, false) => format!("({num})/({den})"),
    }
}

fn normalize_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.chars() {
        if ch == ' ' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
            }
            prev_space = true;
        } else {
            prev_space = false;
            out.push(ch);
        }
    }
    out.trim_end().to_string()
}

fn to_superscript(c: char) -> Option<char> {
    Some(match c {
        '0' => '⁰',
        '1' => '¹',
        '2' => '²',
        '3' => '³',
        '4' => '⁴',
        '5' => '⁵',
        '6' => '⁶',
        '7' => '⁷',
        '8' => '⁸',
        '9' => '⁹',
        '+' => '⁺',
        '-' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'n' => 'ⁿ',
        'i' => 'ⁱ',
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'f' => 'ᶠ',
        'g' => 'ᵍ',
        'h' => 'ʰ',
        'j' => 'ʲ',
        'k' => 'ᵏ',
        'l' => 'ˡ',
        'm' => 'ᵐ',
        'o' => 'ᵒ',
        'p' => 'ᵖ',
        'r' => 'ʳ',
        's' => 'ˢ',
        't' => 'ᵗ',
        'u' => 'ᵘ',
        'v' => 'ᵛ',
        'w' => 'ʷ',
        'x' => 'ˣ',
        'y' => 'ʸ',
        'z' => 'ᶻ',
        _ => return None,
    })
}

fn to_subscript(c: char) -> Option<char> {
    Some(match c {
        '0' => '₀',
        '1' => '₁',
        '2' => '₂',
        '3' => '₃',
        '4' => '₄',
        '5' => '₅',
        '6' => '₆',
        '7' => '₇',
        '8' => '₈',
        '9' => '₉',
        '+' => '₊',
        '-' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        _ => return None,
    })
}

fn to_blackboard(c: char) -> Option<char> {
    Some(match c {
        'C' => 'ℂ',
        'H' => 'ℍ',
        'N' => 'ℕ',
        'P' => 'ℙ',
        'Q' => 'ℚ',
        'R' => 'ℝ',
        'Z' => 'ℤ',
        _ => return None,
    })
}

fn latex_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        // Greek lowercase
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" | "vartheta" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "omicron" => "ο",
        "pi" | "varpi" => "π",
        "rho" | "varrho" => "ρ",
        "sigma" | "varsigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "φ",
        "varphi" => "ϕ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Greek uppercase
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        // Big operators & calculus
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "partial" => "∂",
        "nabla" => "∇",
        "infty" => "∞",
        // Relations
        "le" | "leq" | "leqslant" => "≤",
        "ge" | "geq" | "geqslant" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "mid" => "∣",
        "nmid" => "∤",
        // Sets & logic
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "setminus" => "∖",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        // Arrows
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" | "implies" => "⟹",
        "Leftarrow" => "⟸",
        "Leftrightarrow" | "iff" => "⟺",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        // Arithmetic &misc
        "cdot" => "·",
        "times" => "×",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "circ" => "∘",
        "bullet" => "•",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "dots" | "ldots" | "cdots" => "…",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "aleph" => "ℵ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "prime" => "′",
        "therefore" => "∴",
        "because" => "∵",
        "qed" => "∎",
        "deg" => "°",
        "angle" => "∠",
        "perp" => "⊥",
        "parallel" => "∥",
        "mod" | "bmod" => " mod ",
        "pmod" => " mod ",
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "log" => "log",
        "ln" => "ln",
        "exp" => "exp",
        "lim" => "lim",
        "sup" => "sup",
        "inf" => "inf",
        "min" => "min",
        "max" => "max",
        "dim" => "dim",
        "ker" => "ker",
        "det" => "det",
        "gcd" => "gcd",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_astra_proof_formulas() {
        assert_eq!(render_latex(r"H"), "H");
        assert_eq!(render_latex(r"\le 1/2"), "≤ 1/2");
        assert_eq!(render_latex(r"\beta"), "β");
        assert_eq!(render_latex(r"\ge 1/3"), "≥ 1/3");
        assert_eq!(
            render_latex(r"\left\{\xi(3/2)^n\right\}<\frac12."),
            "{ξ(3/2)ⁿ}<½."
        );
        assert_eq!(
            render_latex(r"\left\{\xi(3/2)^n\right\}\ge\frac12."),
            "{ξ(3/2)ⁿ}≥½."
        );
    }

    #[test]
    fn renders_sums_integrals_fractions_and_blackboard() {
        assert_eq!(render_latex(r"\sum_{i=1}^n x_i^2"), "∑ᵢ₌₁ⁿ xᵢ²");
        assert_eq!(render_latex(r"x \in \mathbb{R}"), "x ∈ ℝ");
        assert_eq!(render_latex(r"\sqrt{a+b}"), "√(a+b)");
        assert_eq!(render_latex(r"\frac{a+b}{c}"), "(a+b)/c");
        assert_eq!(render_latex(r"\forall n \ge 0, \exists k"), "∀ n ≥ 0, ∃ k");
    }
}
