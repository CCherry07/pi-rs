//! Pure-Rust 2D terminal LaTeX math renderer matching `legacy/pi/packages/tui/src/latex.ts`.
//!
//! Converts inline math (`$...$`) and display math (`$$...$$`) into Unicode terminal text and
//! stacked 2D boxes (fractions, square/nth roots, big operator limits, `cases`, and matrices),
//! falling back safely to raw LaTeX source on unsupported syntax, unfinished streaming input,
//! or narrow terminal widths.

use unicode_width::UnicodeWidthStr;

/// A 2D text block with a vertical baseline row index.
#[derive(Clone, Debug, Eq, PartialEq)]
struct MathBox {
    lines: Vec<String>,
    baseline: usize,
    width: usize,
}

impl MathBox {
    fn single(text: impl Into<String>) -> Self {
        let s = text.into();
        let width = UnicodeWidthStr::width(s.as_str());
        Self {
            lines: vec![s],
            baseline: 0,
            width,
        }
    }

    fn from_lines(lines: Vec<String>, baseline: usize) -> Self {
        let width = lines
            .iter()
            .map(|l| UnicodeWidthStr::width(l.as_str()))
            .max()
            .unwrap_or(0);
        let padded = lines
            .into_iter()
            .map(|l| {
                let w = UnicodeWidthStr::width(l.as_str());
                if w < width {
                    format!("{l}{}", " ".repeat(width - w))
                } else {
                    l
                }
            })
            .collect::<Vec<_>>();
        let baseline = baseline.min(padded.len().saturating_sub(1));
        Self {
            lines: padded,
            baseline,
            width,
        }
    }

    fn hcat(boxes: Vec<MathBox>) -> Self {
        if boxes.is_empty() {
            return Self::single("");
        }
        if boxes.len() == 1 {
            return boxes.into_iter().next().unwrap();
        }
        let above = boxes.iter().map(|b| b.baseline).max().unwrap_or(0);
        let below = boxes
            .iter()
            .map(|b| b.lines.len().saturating_sub(1 + b.baseline))
            .max()
            .unwrap_or(0);
        let total_rows = above + 1 + below;
        let mut lines = vec![String::new(); total_rows];
        for b in &boxes {
            let top_pad = above - b.baseline;
            for (row_idx, out_line) in lines.iter_mut().enumerate() {
                if row_idx >= top_pad && row_idx - top_pad < b.lines.len() {
                    out_line.push_str(&b.lines[row_idx - top_pad]);
                } else {
                    out_line.push_str(&" ".repeat(b.width));
                }
            }
        }
        Self::from_lines(lines, above)
    }

    fn is_single_line(&self) -> bool {
        self.lines.len() <= 1
    }

    fn single_text(&self) -> String {
        self.lines.first().cloned().unwrap_or_default()
    }
}

fn center_in_width(line: &str, target_width: usize) -> String {
    let w = UnicodeWidthStr::width(line);
    if w >= target_width {
        return line.to_string();
    }
    let total_pad = target_width - w;
    let left = total_pad / 2;
    let right = total_pad - left;
    format!("{}{line}{}", " ".repeat(left), " ".repeat(right))
}

fn symbol_lookup(name: &str) -> Option<&'static str> {
    Some(match name {
        // Greek lowercase
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "varkappa" => "ϰ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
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
        // Binary operators & relations
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "div" => "÷",
        "cdot" => "·",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "•",
        "oplus" => "⊕",
        "ominus" => "⊖",
        "otimes" => "⊗",
        "oslash" => "⊘",
        "odot" => "⊙",
        "cap" => "∩",
        "cup" => "∪",
        "bigcap" => "⋂",
        "bigcup" => "⋃",
        "setminus" => "∖",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "le" | "leq" | "leqslant" => "≤",
        "ge" | "geq" | "geqslant" => "≥",
        "ne" | "neq" => "≠",
        "equiv" => "≡",
        "approx" => "≈",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "parallel" => "∥",
        "perp" | "bot" => "⊥",
        "top" => "⊤",
        "mid" => "∣",
        "vdash" => "⊢",
        "models" => "⊨",
        "ll" => "≪",
        "gg" => "≫",
        "prec" => "≺",
        "succ" => "≻",
        "preceq" => "≼",
        "succeq" => "≽",
        // Logic & arrows
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "to" | "rightarrow" | "longrightarrow" => "→",
        "leftarrow" | "longleftarrow" | "gets" => "←",
        "leftrightarrow" | "longleftrightarrow" => "↔",
        "Rightarrow" | "Longrightarrow" | "implies" => "⇒",
        "Leftarrow" | "Longleftarrow" => "⇐",
        "Leftrightarrow" | "Longleftrightarrow" | "iff" => "⇔",
        "mapsto" | "longmapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        // Calculus & big operators
        "partial" => "∂",
        "nabla" => "∇",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "infty" => "∞",
        "emptyset" | "varnothing" => "∅",
        "angle" => "∠",
        "therefore" => "∴",
        "because" => "∵",
        "aleph" => "ℵ",
        "prime" => "′",
        "ldots" | "dots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "ell" => "ℓ",
        "hbar" => "ℏ",
        "Im" => "ℑ",
        "Re" => "ℜ",
        "langle" => "⟨",
        "rangle" => "⟩",
        "vert" | "lvert" | "rvert" => "|",
        "Vert" | "lVert" | "rVert" => "‖",
        "lbrace" | "{" => "{",
        "rbrace" | "}" => "}",
        "backslash" => "\\",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "colon" => ":",
        "checkmark" => "✓",
        "%" => "%",
        "$" => "$",
        "&" => "&",
        "#" => "#",
        "_" => "_",
        _ => return None,
    })
}

fn is_named_operator(name: &str) -> bool {
    matches!(
        name,
        "arccos"
            | "arcsin"
            | "arctan"
            | "arg"
            | "cos"
            | "cosh"
            | "cot"
            | "coth"
            | "csc"
            | "deg"
            | "det"
            | "dim"
            | "exp"
            | "gcd"
            | "hom"
            | "inf"
            | "ker"
            | "lg"
            | "lim"
            | "liminf"
            | "limsup"
            | "ln"
            | "log"
            | "max"
            | "min"
            | "Pr"
            | "sec"
            | "sin"
            | "sinh"
            | "sup"
            | "tan"
            | "tanh"
            | "mod"
            | "bmod"
            | "pmod"
    )
}

fn is_big_operator(name: &str) -> bool {
    matches!(
        name,
        "sum" | "prod" | "coprod" | "int" | "iint" | "iiint" | "oint" | "bigcup" | "bigcap" | "lim"
    )
}

fn blackboard_char(ch: char) -> Option<char> {
    Some(match ch {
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

fn superscript_char(ch: char) -> Option<char> {
    Some(match ch {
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
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'f' => 'ᶠ',
        'g' => 'ᵍ',
        'h' => 'ʰ',
        'i' => 'ⁱ',
        'j' => 'ʲ',
        'k' => 'ᵏ',
        'l' => 'ˡ',
        'm' => 'ᵐ',
        'n' => 'ⁿ',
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
        'T' => 'ᵀ',
        _ => return None,
    })
}

fn subscript_char(ch: char) -> Option<char> {
    Some(match ch {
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

fn format_unicode_script(text: &str, sup: bool) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Some(String::new());
    }
    let mut out = String::with_capacity(trimmed.len() * 2);
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            continue;
        }
        let mapped = if sup {
            superscript_char(ch)?
        } else {
            subscript_char(ch)?
        };
        out.push(mapped);
    }
    Some(out)
}

fn accent_combining(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        "hat" | "widehat" => "\u{0302}",
        "bar" | "overline" => "\u{0305}",
        "tilde" | "widetilde" => "\u{0303}",
        "vec" | "overrightarrow" => "\u{20d7}",
        "dot" => "\u{0307}",
        "ddot" => "\u{0308}",
        "acute" => "\u{0301}",
        "grave" => "\u{0300}",
        "check" => "\u{030c}",
        "breve" => "\u{0306}",
        "underline" => "\u{0332}",
        _ => return None,
    })
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    display: bool,
    supported: bool,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, display: bool) -> Self {
        Self {
            src,
            pos: 0,
            display,
            supported: true,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
            self.bump();
        }
    }

    fn read_command_name(&mut self) -> &'a str {
        let start = self.pos;
        if let Some(ch) = self.peek() {
            if ch.is_ascii_alphabetic() {
                while self.peek().is_some_and(|c| c.is_ascii_alphabetic()) {
                    self.bump();
                }
            } else {
                self.bump();
            }
        }
        &self.src[start..self.pos]
    }

    fn read_braced(&mut self) -> Option<&'a str> {
        self.skip_spaces();
        if self.peek() != Some('{') {
            return None;
        }
        self.bump();
        let start = self.pos;
        let mut depth = 1usize;
        while let Some(ch) = self.bump() {
            match ch {
                '\\' => {
                    let _ = self.bump();
                }
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&self.src[start..self.pos - 1]);
                    }
                }
                _ => {}
            }
        }
        self.supported = false;
        None
    }

    fn read_bracketed(&mut self) -> Option<&'a str> {
        self.skip_spaces();
        if self.peek() != Some('[') {
            return None;
        }
        self.bump();
        let start = self.pos;
        let mut depth = 1usize;
        while let Some(ch) = self.bump() {
            match ch {
                '\\' => {
                    let _ = self.bump();
                }
                '[' => depth += 1,
                ']' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&self.src[start..self.pos - 1]);
                    }
                }
                _ => {}
            }
        }
        self.supported = false;
        None
    }

    fn read_arg(&mut self) -> Option<&'a str> {
        self.skip_spaces();
        if self.peek() == Some('{') {
            return self.read_braced();
        }
        if self.peek() == Some('\\') {
            let start = self.pos;
            self.bump();
            let _ = self.read_command_name();
            return Some(&self.src[start..self.pos]);
        }
        let start = self.pos;
        self.bump()?;
        Some(&self.src[start..self.pos])
    }

    fn parse_sub(&mut self, src: &str, display: bool) -> MathBox {
        let mut sub = Parser::new(src, display);
        let result = sub.parse_sequence();
        if !sub.supported {
            self.supported = false;
        }
        result
    }

    fn parse_sequence(&mut self) -> MathBox {
        let mut items: Vec<MathBox> = Vec::new();
        while let Some(ch) = self.peek() {
            match ch {
                ' ' | '\t' | '\r' | '\n' => {
                    self.skip_spaces();
                }
                '}' => {
                    self.bump();
                    break;
                }
                '^' | '_' => {
                    let is_sup = ch == '^';
                    self.bump();
                    if let Some(arg) = self.read_arg() {
                        let rendered = self.parse_sub(arg, false);
                        let text = rendered.single_text();
                        let script = if let Some(uni) = format_unicode_script(&text, is_sup) {
                            MathBox::single(uni)
                        } else if is_sup {
                            MathBox::single(format!("^({text})"))
                        } else {
                            MathBox::single(format!("_({text})"))
                        };
                        items.push(script);
                    }
                }
                '{' => {
                    if let Some(inner) = self.read_braced() {
                        items.push(self.parse_sub(inner, self.display));
                    }
                }
                '\\' => {
                    self.bump();
                    let cmd = self.read_command_name();
                    if let Some(b) = self.parse_command(cmd) {
                        items.push(b);
                    }
                }
                '+' | '-' | '=' | '<' | '>' => {
                    self.bump();
                    let prev_empty = items.is_empty();
                    let sym = if ch == '-' { "−" } else { "" };
                    let token = if ch == '-' {
                        if prev_empty { "−" } else { " − " }
                    } else {
                        match ch {
                            '+' => {
                                if prev_empty {
                                    "+"
                                } else {
                                    " + "
                                }
                            }
                            '=' => " = ",
                            '<' => " < ",
                            '>' => " > ",
                            _ => sym,
                        }
                    };
                    items.push(MathBox::single(token));
                }
                ',' | ';' => {
                    self.bump();
                    items.push(MathBox::single(format!("{ch} ")));
                }
                _ => {
                    self.bump();
                    items.push(MathBox::single(ch.to_string()));
                }
            }
        }
        MathBox::hcat(items)
    }

    fn parse_command(&mut self, cmd: &str) -> Option<MathBox> {
        // Spacing and ignored styling commands
        if matches!(
            cmd,
            "," | ":"
                | ";"
                | " "
                | ">"
                | "enspace"
                | "enskip"
                | "medspace"
                | "thickspace"
                | "thinspace"
        ) {
            return Some(MathBox::single(" "));
        }
        if matches!(cmd, "quad" | "qquad") {
            return Some(MathBox::single("  "));
        }
        if matches!(
            cmd,
            "!" | "negmedspace"
                | "negthickspace"
                | "negthinspace"
                | "displaystyle"
                | "limits"
                | "nolimits"
                | "scriptstyle"
                | "scriptscriptstyle"
                | "textstyle"
                | "bf"
                | "cal"
                | "it"
                | "rm"
                | "sf"
                | "sl"
                | "tt"
                | "left"
                | "right"
                | "big"
                | "Big"
                | "bigg"
                | "Bigg"
                | "bigl"
                | "Bigl"
                | "biggl"
                | "Biggl"
                | "bigr"
                | "Bigr"
                | "biggr"
                | "Biggr"
        ) {
            if matches!(cmd, "left" | "right") {
                self.skip_spaces();
                if self.peek() == Some('.') {
                    self.bump();
                }
            }
            return None;
        }

        // Fractions
        if matches!(cmd, "frac" | "dfrac" | "tfrac" | "cfrac") {
            let num_src = self.read_arg()?;
            let den_src = self.read_arg()?;
            let stack = self.display && cmd != "tfrac";
            let num = self.parse_sub(num_src, false);
            let den = self.parse_sub(den_src, false);
            if !stack {
                let n = num.single_text();
                let d = den.single_text();
                let n_fmt = if n.contains(' ') { format!("({n})") } else { n };
                let d_fmt = if d.contains(' ') { format!("({d})") } else { d };
                return Some(MathBox::single(format!("{n_fmt}/{d_fmt}")));
            }
            let bar_w = num.width.max(den.width).max(1);
            let mut lines = Vec::new();
            for l in &num.lines {
                lines.push(center_in_width(l, bar_w));
            }
            let baseline = lines.len();
            lines.push("─".repeat(bar_w));
            for l in &den.lines {
                lines.push(center_in_width(l, bar_w));
            }
            return Some(MathBox::from_lines(lines, baseline));
        }

        // Square / nth roots
        if cmd == "sqrt" {
            let degree = self.read_bracketed();
            let rad_src = self.read_arg()?;
            let rad = self.parse_sub(rad_src, self.display);
            let deg_prefix = degree
                .and_then(|d| {
                    let rendered = self.parse_sub(d, false).single_text();
                    format_unicode_script(&rendered, true)
                })
                .unwrap_or_default();
            if rad.is_single_line() {
                let inner = rad.single_text();
                let body = if inner.chars().count() <= 1 {
                    inner
                } else {
                    format!("({inner})")
                };
                return Some(MathBox::single(format!("{deg_prefix}√{body}")));
            }
            let mut lines = Vec::with_capacity(rad.lines.len() + 1);
            lines.push(format!(" ┌{}", "─".repeat(rad.width)));
            for (idx, line) in rad.lines.iter().enumerate() {
                if idx + 1 == rad.lines.len() {
                    lines.push(format!("╲│{line}"));
                } else {
                    lines.push(format!(" │{line}"));
                }
            }
            return Some(MathBox::from_lines(lines, rad.baseline + 1));
        }

        // Blackboard bold
        if cmd == "mathbb" {
            let inner = self.read_arg()?;
            let mapped: String = inner
                .chars()
                .map(|c| blackboard_char(c).unwrap_or(c))
                .collect();
            return Some(MathBox::single(mapped));
        }

        // Accents
        if let Some(comb) = accent_combining(cmd) {
            let inner = self.read_arg()?;
            let base = self.parse_sub(inner, false).single_text();
            return Some(MathBox::single(format!("{base}{comb}")));
        }

        // Plain wrappers (\text{...}, \mathrm{...}, \mathbf{...}, etc.)
        if matches!(
            cmd,
            "text"
                | "textrm"
                | "textbf"
                | "textit"
                | "texttt"
                | "textsf"
                | "textnormal"
                | "mathrm"
                | "mathbf"
                | "mathit"
                | "mathcal"
                | "mathsf"
                | "mathtt"
                | "mathfrak"
                | "mathscr"
                | "bm"
                | "boldsymbol"
                | "mbox"
                | "operatorname"
        ) {
            let inner = self.read_arg()?;
            if cmd.starts_with("text") || cmd == "mbox" || cmd == "operatorname" {
                return Some(MathBox::single(inner.to_string()));
            }
            return Some(self.parse_sub(inner, false));
        }

        // Environments (\begin{...} ... \end{...})
        if cmd == "begin" {
            let env = self.read_braced()?;
            let end_tag = format!("\\end{{{env}}}");
            let rest = self.rest();
            let Some(end_offset) = rest.find(&end_tag) else {
                self.supported = false;
                return None;
            };
            let body = &rest[..end_offset];
            self.pos += end_offset + end_tag.len();
            return Some(self.render_environment(env, body));
        }

        // Big operators with optional stacked limits in display mode
        if is_big_operator(cmd) {
            let sym = symbol_lookup(cmd).unwrap_or(cmd);
            let mut sub_txt: Option<String> = None;
            let mut sup_txt: Option<String> = None;
            for _ in 0..2 {
                self.skip_spaces();
                match self.peek() {
                    Some('_') if sub_txt.is_none() => {
                        self.bump();
                        if let Some(arg) = self.read_arg() {
                            sub_txt = Some(self.parse_sub(arg, false).single_text());
                        }
                    }
                    Some('^') if sup_txt.is_none() => {
                        self.bump();
                        if let Some(arg) = self.read_arg() {
                            sup_txt = Some(self.parse_sub(arg, false).single_text());
                        }
                    }
                    _ => break,
                }
            }
            if self.display && (sub_txt.is_some() || sup_txt.is_some()) {
                let w = [
                    UnicodeWidthStr::width(sym),
                    sub_txt.as_deref().map_or(0, UnicodeWidthStr::width),
                    sup_txt.as_deref().map_or(0, UnicodeWidthStr::width),
                ]
                .into_iter()
                .max()
                .unwrap_or(1);
                let mut lines = Vec::new();
                if let Some(sup) = sup_txt {
                    lines.push(center_in_width(&sup, w));
                }
                let baseline = lines.len();
                lines.push(center_in_width(sym, w));
                if let Some(sub) = sub_txt {
                    lines.push(center_in_width(&sub, w));
                }
                return Some(MathBox::from_lines(lines, baseline));
            }
            let mut s = sym.to_string();
            if let Some(sub) = sub_txt {
                if let Some(u) = format_unicode_script(&sub, false) {
                    s.push_str(&u);
                } else {
                    s.push_str(&format!("_({sub})"));
                }
            }
            if let Some(sup) = sup_txt {
                if let Some(u) = format_unicode_script(&sup, true) {
                    s.push_str(&u);
                } else {
                    s.push_str(&format!("^({sup})"));
                }
            }
            return Some(MathBox::single(s));
        }

        if is_named_operator(cmd) {
            return Some(MathBox::single(cmd.to_string()));
        }

        if let Some(sym) = symbol_lookup(cmd) {
            let needs_space = matches!(
                cmd,
                "pm" | "mp"
                    | "times"
                    | "div"
                    | "cdot"
                    | "le"
                    | "leq"
                    | "leqslant"
                    | "ge"
                    | "geq"
                    | "geqslant"
                    | "ne"
                    | "neq"
                    | "equiv"
                    | "approx"
                    | "sim"
                    | "in"
                    | "notin"
                    | "subset"
                    | "subseteq"
                    | "to"
                    | "rightarrow"
                    | "leftarrow"
                    | "leftrightarrow"
                    | "Rightarrow"
                    | "Leftarrow"
                    | "Leftrightarrow"
                    | "implies"
                    | "iff"
                    | "mapsto"
            );
            let out = if needs_space {
                format!(" {sym} ")
            } else {
                sym.to_string()
            };
            return Some(MathBox::single(out));
        }

        // Unknown command -> bail out to raw LaTeX fallback.
        self.supported = false;
        None
    }

    fn render_environment(&mut self, env: &str, body: &str) -> MathBox {
        let raw_rows: Vec<&str> = body
            .split("\\\\")
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .collect();
        match env {
            "cases" => {
                let pairs: Vec<(String, String)> = raw_rows
                    .iter()
                    .map(|row| {
                        let mut cols = row.splitn(2, '&');
                        let val = self
                            .parse_sub(cols.next().unwrap_or("").trim(), false)
                            .single_text();
                        let cond = cols
                            .next()
                            .map(|c| self.parse_sub(c.trim(), false).single_text())
                            .unwrap_or_default();
                        (val, cond)
                    })
                    .collect();
                let val_w = pairs
                    .iter()
                    .map(|(v, _)| UnicodeWidthStr::width(v.as_str()))
                    .max()
                    .unwrap_or(0);
                let contents: Vec<String> = pairs
                    .into_iter()
                    .map(|(val, cond)| {
                        if cond.is_empty() {
                            val
                        } else {
                            let pad = val_w.saturating_sub(UnicodeWidthStr::width(val.as_str()));
                            format!("{val}{}  {cond}", " ".repeat(pad))
                        }
                    })
                    .collect();
                if contents.len() <= 1 {
                    return MathBox::single(
                        contents
                            .first()
                            .map(|c| format!("{{ {c}"))
                            .unwrap_or_default(),
                    );
                }
                let mid = contents.len() / 2;
                let lines = contents
                    .into_iter()
                    .enumerate()
                    .map(|(idx, row)| {
                        let brace = if idx == 0 {
                            "⎧"
                        } else if idx + 1 == raw_rows.len() {
                            "⎩"
                        } else if idx == mid {
                            "⎨"
                        } else {
                            "⎪"
                        };
                        format!("{brace} {row}")
                    })
                    .collect();
                MathBox::from_lines(lines, mid)
            }
            "pmatrix" | "bmatrix" | "Bmatrix" | "vmatrix" | "Vmatrix" | "matrix"
            | "smallmatrix" => {
                let grid: Vec<Vec<String>> = raw_rows
                    .iter()
                    .map(|row| {
                        row.split('&')
                            .map(|cell| self.parse_sub(cell.trim(), false).single_text())
                            .collect()
                    })
                    .collect();
                let col_count = grid.iter().map(Vec::len).max().unwrap_or(0);
                let mut col_widths = vec![0usize; col_count];
                for row in &grid {
                    for (c, cell) in row.iter().enumerate() {
                        col_widths[c] = col_widths[c].max(UnicodeWidthStr::width(cell.as_str()));
                    }
                }
                let joined_rows: Vec<String> = grid
                    .iter()
                    .map(|row| {
                        (0..col_count)
                            .map(|c| {
                                let cell = row.get(c).map(String::as_str).unwrap_or("");
                                center_in_width(cell, col_widths[c])
                            })
                            .collect::<Vec<_>>()
                            .join("  ")
                    })
                    .collect();
                let delim = match env {
                    "pmatrix" => Some(("⎛", "⎞", "⎜", "⎟", "⎝", "⎠")),
                    "bmatrix" => Some(("⎡", "⎤", "⎢", "⎥", "⎣", "⎦")),
                    "Bmatrix" => Some(("⎧", "⎫", "⎨", "⎬", "⎩", "⎭")),
                    "vmatrix" => Some(("│", "│", "│", "│", "│", "│")),
                    "Vmatrix" => Some(("║", "║", "║", "║", "║", "║")),
                    _ => None,
                };
                let lines = if let Some((tl, tr, ml, mr, bl, br)) = delim {
                    if joined_rows.len() == 1 {
                        let (l, r) = match env {
                            "pmatrix" => ("(", ")"),
                            "bmatrix" => ("[", "]"),
                            "Bmatrix" => ("{", "}"),
                            "vmatrix" => ("|", "|"),
                            _ => ("‖", "‖"),
                        };
                        vec![format!("{l} {} {r}", joined_rows[0])]
                    } else {
                        let last = joined_rows.len() - 1;
                        joined_rows
                            .into_iter()
                            .enumerate()
                            .map(|(idx, row)| {
                                let (l, r) = if idx == 0 {
                                    (tl, tr)
                                } else if idx == last {
                                    (bl, br)
                                } else {
                                    (ml, mr)
                                };
                                format!("{l} {row} {r}")
                            })
                            .collect()
                    }
                } else {
                    joined_rows
                };
                let baseline = lines.len() / 2;
                MathBox::from_lines(lines, baseline)
            }
            "aligned" | "align" | "align*" | "gather" | "gather*" => {
                let mut out_lines = Vec::new();
                for row in &raw_rows {
                    let cleaned = row.replace('&', "");
                    let rendered = self.parse_sub(&cleaned, self.display);
                    out_lines.extend(rendered.lines);
                }
                let baseline = out_lines.len() / 2;
                MathBox::from_lines(out_lines, baseline)
            }
            _ => {
                self.supported = false;
                MathBox::single(body.to_string())
            }
        }
    }
}

/// Returns `true` if the LaTeX source has balanced braces and environments.
fn has_balanced_delimiters(source: &str) -> bool {
    let mut braces = 0i32;
    let mut chars = source.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let _ = chars.next();
            }
            '{' => braces += 1,
            '}' => {
                braces -= 1;
                if braces < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    braces == 0
}

/// Render inline LaTeX math into a single Unicode string. Returns `None` on unsupported syntax
/// or unfinished streaming input so the caller can fall back to the raw source.
pub(crate) fn render_inline_math(source: &str, streaming: bool) -> Option<String> {
    let trimmed = source.trim();
    if trimmed.is_empty() || (streaming && !has_balanced_delimiters(trimmed)) {
        return None;
    }
    let mut parser = Parser::new(trimmed, false);
    let rendered = parser.parse_sequence();
    if !parser.supported || !rendered.is_single_line() {
        return None;
    }
    let text = rendered.single_text().trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// Render display LaTeX math into 2D terminal lines. Returns `None` when unsupported,
/// unfinished while streaming, or wider than `max_width`.
pub(crate) fn render_display_math(
    source: &str,
    max_width: Option<usize>,
    streaming: bool,
) -> Option<Vec<String>> {
    let trimmed = source.trim();
    if trimmed.is_empty() || (streaming && !has_balanced_delimiters(trimmed)) {
        return None;
    }
    let mut parser = Parser::new(trimmed, true);
    let rendered = parser.parse_sequence();
    if !parser.supported {
        return None;
    }
    let lines: Vec<String> = rendered
        .lines
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .collect();
    let max_line_w = lines
        .iter()
        .map(|l| UnicodeWidthStr::width(l.as_str()))
        .max()
        .unwrap_or(0);
    if max_line_w == 0 {
        return None;
    }
    if max_width.is_some_and(|w| max_line_w > w) {
        return None;
    }
    Some(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_math_renders_greek_symbols_and_scripts() {
        assert_eq!(
            render_inline_math(r"\alpha^2 + \beta_0 = \gamma", false).as_deref(),
            Some("α² + β₀ = γ")
        );
        assert_eq!(
            render_inline_math(r"x \in \mathbb{R}", false).as_deref(),
            Some("x ∈ ℝ")
        );
    }

    #[test]
    fn display_math_stacks_fractions_limits_and_matrices() {
        let frac = render_display_math(r"\frac{a + b}{c}", Some(40), false).unwrap();
        assert_eq!(frac.len(), 3);
        assert!(frac[1].contains("─────"));

        let sum = render_display_math(r"\sum_{i=1}^{n} x_i", Some(40), false).unwrap();
        assert_eq!(sum.len(), 3);
        assert!(sum[1].contains('∑'));

        let mat = render_display_math(
            r"\begin{pmatrix} 1 & 2 \\ 3 & 4 \end{pmatrix}",
            Some(40),
            false,
        )
        .unwrap();
        assert_eq!(mat.len(), 2);
        assert!(mat[0].starts_with('⎛'));
        assert!(mat[1].starts_with('⎝'));
    }

    #[test]
    fn display_math_respects_width_and_streaming_guards() {
        assert!(
            render_display_math(r"\frac{very_long_numerator}{denominator}", Some(8), false)
                .is_none()
        );
        assert!(render_inline_math(r"\frac{a", true).is_none());
        assert!(render_inline_math(r"\unsupportedcmd{x}", false).is_none());
    }
}
