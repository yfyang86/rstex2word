//! siunitx units and numbers -> Unicode text (port of `frontend/siunitx.py`).
//!
//! Renders `\si`/`\unit`/`\SI`/`\qty`/`\num`/`\ang` to plain Unicode (e.g.
//! `\SI{5}{\kilo\gram}` -> `5 kg`) when the user hasn't redefined them (the
//! macro expander runs first).

use std::sync::LazyLock;

use tex2word_ir::pystr;
use tex2word_ir::re::Regex;
use tex2word_ir::Dict;
use tex2word_latexwalker::{Node, NodeKind};

/// Thin space between a value and its unit / between units.
pub const THIN: &str = "\u{2009}";

/// SI prefixes (`\kilo`, `\milli`, …) -> symbols.
fn prefix(name: &str) -> Option<&'static str> {
    Some(match name {
        "yocto" => "y",
        "zepto" => "z",
        "atto" => "a",
        "femto" => "f",
        "pico" => "p",
        "nano" => "n",
        "micro" => "µ",
        "milli" => "m",
        "centi" => "c",
        "deci" => "d",
        "deca" => "da",
        "deka" => "da",
        "hecto" => "h",
        "kilo" => "k",
        "mega" => "M",
        "giga" => "G",
        "tera" => "T",
        "peta" => "P",
        "exa" => "E",
        "zetta" => "Z",
        "yotta" => "Y",
        _ => return None,
    })
}

/// SI units (`\metre`, `\joule`, …) -> symbols.
fn unit(name: &str) -> Option<&'static str> {
    Some(match name {
        "metre" => "m",
        "meter" => "m",
        "gram" => "g",
        "second" => "s",
        "kilogram" => "kg",
        "kelvin" => "K",
        "ampere" => "A",
        "mole" => "mol",
        "candela" => "cd",
        "newton" => "N",
        "pascal" => "Pa",
        "joule" => "J",
        "watt" => "W",
        "coulomb" => "C",
        "volt" => "V",
        "farad" => "F",
        "ohm" => "Ω",
        "siemens" => "S",
        "weber" => "Wb",
        "tesla" => "T",
        "henry" => "H",
        "hertz" => "Hz",
        "lumen" => "lm",
        "lux" => "lx",
        "becquerel" => "Bq",
        "gray" => "Gy",
        "sievert" => "Sv",
        "katal" => "kat",
        "litre" => "L",
        "liter" => "L",
        "electronvolt" => "eV",
        "celsius" => "°C",
        "degreeCelsius" => "°C",
        "percent" => "%",
        "degree" => "°",
        "arcminute" => "′",
        "arcsecond" => "″",
        "bar" => "bar",
        "angstrom" => "Å",
        "day" => "d",
        "hour" => "h",
        "minute" => "min",
        "tonne" => "t",
        "dalton" => "Da",
        "radian" => "rad",
        "steradian" => "sr",
        _ => return None,
    })
}

/// postfix powers: `\metre\squared`
fn power(name: &str) -> Option<&'static str> {
    match name {
        "squared" => Some("²"),
        "cubed" => Some("³"),
        _ => None,
    }
}

/// prefix powers: `\cubic\metre`
fn prepower(name: &str) -> Option<&'static str> {
    match name {
        "square" => Some("²"),
        "cubic" => Some("³"),
        _ => None,
    }
}

fn sup(c: char) -> char {
    match c {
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
        other => other,
    }
}

static NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([+-]?)(\d*)(?:[.,](\d*))?(?:[eE]([+-]?\d+))?$"));

/// siunitx options (`key -> value`); the document's `\sisetup` settings and a
/// command's own `[...]` options.
pub type Options = Dict<String>;

/// `key=value, flag` (one level of braces) -> dict; a bare key is "true".
pub fn parse_keyvals(text: &str) -> Options {
    let mut out = Options::new();
    let mut depth = 0i64;
    let mut cur = String::new();
    let mut parts = Vec::new();
    for ch in text.chars() {
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
        }
        if ch == ',' && depth == 0 {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    parts.push(cur);
    for part in &parts {
        let (key, value) = match part.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (part.as_str(), None),
        };
        let key = pystr::strip(key);
        if key.is_empty() {
            continue;
        }
        let value = match value {
            Some(v) => {
                let v = pystr::strip(v);
                if v.starts_with('{') && v.ends_with('}') {
                    v.get(1..v.len() - 1).unwrap_or("")
                } else {
                    v
                }
            }
            None => "true",
        };
        out.insert(key, value.to_string());
    }
    out
}

fn separator(value: &str) -> String {
    // not a full strip: the thin space is the default separator
    let v = value.trim_matches(' ');
    match v {
        "\\," | "\\thinspace" => THIN,
        "~" => "\u{a0}",
        "\\ " | "\\;" | "\\:" | "\\quad" => " ",
        other => other,
    }
    .to_string()
}

fn group(digits: &str, from_left: bool, sep: &str) -> String {
    let chars: Vec<char> = digits.chars().collect();
    let head = if from_left {
        3
    } else {
        match chars.len() % 3 {
            0 => 3,
            n => n,
        }
    }
    .min(chars.len());
    let mut out: String = chars[..head].iter().collect();
    for chunk in chars[head..].chunks(3) {
        out.push_str(sep);
        out.extend(chunk);
    }
    out
}

/// Render a number as siunitx prints it: digits grouped in threes with a thin
/// space once a part has 5 or more digits (`12345` -> `12 345`), `1.5e3` ->
/// `1.5×10³`; anything else passes through. `settings` is the document's
/// format, `options` the command's own.
pub fn num_to_text(s: &str, settings: &Options, options: Option<&Options>) -> String {
    let option = |key: &str, default: &str| -> String {
        options
            .and_then(|o| o.get(key))
            .or_else(|| settings.get(key))
            .map_or_else(|| default.to_string(), String::clone)
    };
    let raw = pystr::strip(s);
    let compact = raw
        .replace("\\,", "")
        .replace("{,}", ",")
        .replace(' ', "")
        .replace(THIN, "");
    let Some(m) = NUMBER.match_start(&compact) else {
        return raw.to_string();
    };
    let present = |i: usize| m.group(i).is_some_and(|g| !g.is_empty());
    if !(present(2) || present(3)) {
        return raw.to_string();
    }
    let sign = m.group_str(1);
    let mut whole = m.group_str(2).to_string();
    let mut frac = m.group(3).map(str::to_string);
    let mode = pystr::lower(&option("group-digits", "all"));
    let mode = match mode.as_str() {
        "true" => "all",
        "false" => "none",
        other => other,
    };
    let minimum = pystr::parse_int(&option("group-minimum-digits", "5")).unwrap_or(5);
    let sep = separator(&option("group-separator", THIN));
    let long = |part: &str| pystr::char_len(part) as i64 >= minimum;
    if matches!(mode, "all" | "integer") && long(&whole) && !whole.is_empty() {
        whole = group(&whole, false, &sep);
    }
    if let Some(f) = frac.as_mut() {
        if !f.is_empty() && matches!(mode, "all" | "decimal") && long(f) {
            *f = group(f, true, &sep);
        }
    }
    let mut out = sign.to_string();
    if frac.is_some() && whole.is_empty() {
        out.push('0');
    } else {
        out.push_str(&whole);
    }
    if let Some(f) = frac {
        let marker = option("output-decimal-marker", ".");
        let marker = pystr::strip_chars(&marker, "{}");
        out.push_str(if marker.is_empty() { "." } else { marker });
        out.push_str(&f);
    }
    if let Some(exp) = m.group(4) {
        let exp = pystr::lstrip_chars(exp, "+");
        out.push_str("×10");
        out.extend(exp.chars().map(sup));
    }
    out
}

/// Render a sequence of unit macros/chars (a `\si` argument) to symbols.
pub fn units_to_text(nodes: &[Node]) -> String {
    let mut out = String::new();
    // next unit attaches without a separator (start, or after a prefix/per)
    let mut attach = true;
    // a \cubic/\square waiting to apply to the next unit
    let mut pending_power = "";
    for n in nodes {
        match &n.kind {
            NodeKind::Macro { macroname, .. } => {
                let name = macroname.as_str();
                if let Some(p) = prepower(name) {
                    pending_power = p;
                } else if let Some(p) = prefix(name) {
                    if !out.is_empty() && !attach {
                        out.push_str(THIN);
                    }
                    out.push_str(p);
                    attach = true;
                } else if let Some(u) = unit(name) {
                    if !out.is_empty() && !attach {
                        out.push_str(THIN);
                    }
                    out.push_str(u);
                    out.push_str(pending_power);
                    pending_power = "";
                    attach = false;
                } else if let Some(p) = power(name) {
                    out.push_str(p);
                    attach = false;
                } else if name == "per" {
                    out.push('/');
                    attach = true;
                }
            }
            NodeKind::Chars { chars } => {
                out.push_str(chars);
                attach = false;
            }
            NodeKind::Group { nodelist, .. } => {
                out.push_str(&units_to_text(nodelist));
                attach = false;
            }
            _ => {}
        }
    }
    pystr::strip(&out).to_string()
}

/// Render an angle: `30` -> `30°`; `30;15;0` -> `30°15′`.
pub fn ang_to_text(s: &str) -> String {
    let parts: Vec<&str> = s.split(';').map(pystr::strip).collect();
    if parts.len() == 3 {
        let mut out = String::new();
        if !parts[0].is_empty() {
            out.push_str(&format!("{}°", parts[0]));
        }
        if !parts[1].is_empty() && parts[1] != "0" {
            out.push_str(&format!("{}′", parts[1]));
        }
        if !parts[2].is_empty() && parts[2] != "0" {
            out.push_str(&format!("{}″", parts[2]));
        }
        return if out.is_empty() {
            "0°".to_string()
        } else {
            out
        };
    }
    format!("{}°", pystr::strip(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_angles() {
        let none = Options::new();
        let num = |s: &str| num_to_text(s, &none, None);
        assert_eq!(num(" 1.5e+3 "), "1.5×10³");
        assert_eq!(num("-2E-12"), "-2×10⁻¹²");
        assert_eq!(num("42"), "42");
        assert_eq!(num("12345"), "12\u{2009}345");
        assert_eq!(num("0.123456"), "0.123\u{2009}456");
        let options = parse_keyvals("group-separator={,}, group-minimum-digits=4");
        assert_eq!(num_to_text("1234,5", &options, None), "1,234.5");
        assert_eq!(ang_to_text("30;15;0"), "30°15′");
        assert_eq!(ang_to_text(";;"), "0°");
        assert_eq!(ang_to_text(" 30 "), "30°");
    }
}
