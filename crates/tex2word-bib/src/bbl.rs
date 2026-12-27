//! Parsing a BibTeX `.bbl` file -- the formatted `.bst` output (port of
//! `bib/bbl.py`). Its `\bibitem` entries become note-bearing CSL items
//! (`_order` keeps the order; `_short`/`_year`/`_long` carry a natbib label,
//! `_label` any other label).

use std::sync::LazyLock;

use tex2word_ir::pystr;
use tex2word_ir::re::{Flags, Regex};
use tex2word_ir::{CSLItem, Dict, Value};
use tex2word_latexwalker::latex2text;

macro_rules! lazy_re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat));
    };
    ($name:ident, $pat:expr, $flags:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::with_flags($pat, $flags));
    };
}

// \bibitem[label]{key}  (label optional, for author-year styles)
lazy_re!(
    BIBITEM_RE,
    r"\\bibitem\s*(?:\[(?P<label>(?:[^\[\]]|\[[^\]]*\])*)\])?\s*\{(?P<key>[^}]*)\}"
);
// noise commands inside .bbl entries that should become a space
lazy_re!(NEWBLOCK_RE, r"\\(?:newblock|bibinfo|urlprefix|doibase)\b");
// line-breaking hints print nothing
lazy_re!(PENALTY_RE, r"\\penalty\s*-?\d+\s?");
// printed as it stands
lazy_re!(URL_RE, r"\\(?:url|path|nolinkurl)\s*\{([^{}]*)\}");
// 2004{\natexlab{a}} -> 2004a
lazy_re!(NATEXLAB_RE, r"\{?\\natexlab\s*\{([^{}]*)\}\}?");
lazy_re!(NATEXLAB_CMD_RE, r"\\natexlab\s*");
lazy_re!(CS_RE, r"\\[A-Za-z]+");
lazy_re!(WS_RE, r"\s+");
lazy_re!(THEBIB_RE, r"\\begin\{thebibliography\}.*?\}", Flags::S);

// a braced group, one level of nesting
macro_rules! g {
    () => {
        r"\{((?:[^{}]|\{[^{}]*\})*)\}"
    };
}
// harvard.sty's entries: \harvarditem[short]{long}{year}{key}
lazy_re!(
    HARVARDITEM_RE,
    concat!(
        r"\\harvarditem\s*(?:\[((?:[^\[\]]|\[[^\]]*\])*)\])?\s*",
        g!(),
        r"\s*",
        g!(),
        r"\s*",
        g!()
    )
);
lazy_re!(HARVARDAND_RE, r"\\harvardand\b\\?");
lazy_re!(HARVARDLEFT_RE, r"\\harvardyearleft\s*");
lazy_re!(HARVARDRIGHT_RE, r"\\harvardyearright\s*");
lazy_re!(
    CITEAUTHORYEAR_RE,
    concat!(r"\\citeauthoryear\s*", g!(), r"\s*", g!(), r"\s*", g!())
);
lazy_re!(
    ASTRONCITE_RE,
    concat!(r"\\astroncite\s*", g!(), r"\s*", g!())
);
lazy_re!(
    CITENAME_RE,
    concat!(r"\\citename\s*", g!(), r"\s*(.+)$"),
    Flags::S
);
lazy_re!(
    APALIKE_LABEL,
    r"^(.*\S),\s*((?:\d{4}|n\.d\.|in press)[a-z]?)$"
);

/// `latex_to_text`, or a crude strip of commands and braces when it fails.
fn to_text(text: &str) -> String {
    match latex2text::latex_to_text(text) {
        Ok(t) => t,
        Err(_) => CS_RE.sub("", text).replace(['{', '}'], ""),
    }
}

fn clean(text: &str) -> String {
    let text = NATEXLAB_RE.sub(r"\1", text);
    let text = NEWBLOCK_RE.sub(" ", &text);
    let text = PENALTY_RE.sub("", &text);
    let text = URL_RE.sub_fn(&text, |m| {
        m.group_str(1)
            .replace('%', "\\%")
            .replace('#', "\\#")
            .replace('_', "\\_")
            .replace('&', "\\&")
            .replace('~', "\\textasciitilde{}")
    });
    let out = to_text(&text);
    let collapsed = WS_RE.sub(" ", &out);
    let dot = if pystr::strip(&out).is_empty() {
        ""
    } else {
        "."
    };
    format!("{}{dot}", pystr::strip_chars(&collapsed, " .,"))
}

fn thebib_body(text: &str) -> &str {
    let start = THEBIB_RE.search(text).map_or(0, |m| m.end());
    let end = text.find(r"\end{thebibliography}").unwrap_or(text.len());
    text.get(start..end).unwrap_or("")
}

/// Rewrite harvard-style entries as natbib ones (`\bibitem[S(Y)L]{key}`).
fn harvard(body: &str, and_word: &str) -> String {
    if !body.contains("\\harvarditem") {
        return body.to_string();
    }
    let body = HARVARDITEM_RE.sub_fn(body, |m| {
        let (long, year, key) = (m.group_str(2), m.group_str(3), m.group_str(4));
        let short = m.group(1).filter(|s| !s.is_empty()).unwrap_or(long);
        format!("\\bibitem[{short}({year}){long}]{{{key}}}")
    });
    let and_word = and_word.replace('&', "\\&");
    let body = HARVARDAND_RE.sub_fn(&body, |_| and_word.clone());
    let body = HARVARDLEFT_RE.sub("(", &body);
    HARVARDRIGHT_RE.sub(")", &body)
}

/// Parse a `.bbl` (or inline `thebibliography`) into `{key: CSLItem}`.
/// `harvard_and` is what `\harvardand` prints ("&" for agsm and kluwer).
pub fn parse_bbl(text: &str, harvard_and: &str) -> Dict<CSLItem> {
    let body = harvard(thebib_body(text), harvard_and);
    let mut items = Dict::new();
    let matches = BIBITEM_RE.find_iter(&body);
    for (idx, m) in matches.iter().enumerate() {
        let order = idx + 1;
        let key = pystr::strip(m.name("key").unwrap_or(""));
        if key.is_empty() {
            continue;
        }
        let chunk_end = matches.get(order).map_or(body.len(), |n| n.start());
        let raw = body.get(m.end()..chunk_end).unwrap_or("");
        let mut fields = Dict::new();
        fields.insert("note", Value::Str(clean(raw)));
        fields.insert("_order", Value::Int(order as i64));
        if let Some(label) = m.name("label").filter(|l| !l.is_empty()) {
            match natbib_label(label) {
                Some((short, year, long)) => {
                    fields.insert("_short", Value::Str(short));
                    fields.insert("_year", Value::Str(year));
                    fields.insert("_long", Value::Str(long));
                }
                None => fields.insert("_label", Value::Str(clean_label(label))),
            }
        }
        items.insert(
            key,
            CSLItem {
                id: key.to_string(),
                item_type: "document".into(),
                csl_fields: fields,
            },
        );
    }
    items
}

/// A label as printed: TeX markup resolved, nothing added or trimmed
/// ("et al." keeps its period).
fn clean_label(text: &str) -> String {
    let text = NATEXLAB_CMD_RE.sub("", text);
    let out = to_text(&text).replace('\u{a0}', " ");
    pystr::strip(&WS_RE.sub(" ", &out)).to_string()
}

/// natbib's `\bibitem[Short(Year)Long]`: the in-text author form, the year
/// (with its a/b suffix) and the full author list; `None` for any other label
/// (`[Knu84]`, `[Smith, 1990]`), which is printed as it stands.
fn natbib_label(label: &str) -> Option<(String, String, String)> {
    if let Some(m) = CITEAUTHORYEAR_RE.search(label) {
        // chicago.bst: \citeauthoryear{long}{short}{year}
        return Some((
            clean_label(m.group_str(2)),
            clean_label(m.group_str(3)),
            clean_label(m.group_str(1)),
        ));
    }
    if let Some(m) = ASTRONCITE_RE.search(label) {
        // astron.bst: \astroncite{short}{year}
        return Some((
            clean_label(m.group_str(1)),
            clean_label(m.group_str(2)),
            String::new(),
        ));
    }
    if let Some(m) = CITENAME_RE.search(label) {
        // named.bst: \citename{short, }year
        let short = clean_label(m.group_str(1));
        return Some((
            pystr::rstrip_chars(&short, ", ").to_string(),
            clean_label(m.group_str(2)),
            String::new(),
        ));
    }
    let mut depth = 0i64;
    let mut open_at = None;
    let mut close_at = None;
    for (i, ch) in label.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth -= 1,
            '(' if depth == 0 && open_at.is_none() => open_at = Some(i),
            ')' if depth == 0 && open_at.is_some() => {
                close_at = Some(i);
                break;
            }
            _ => {}
        }
    }
    let (open_at, close_at) = (open_at.filter(|&o| o > 0)?, close_at?);
    let short = clean_label(&label[..open_at]);
    let year = clean_label(&label[open_at + 1..close_at]);
    if short.is_empty() || year.is_empty() {
        return None;
    }
    Some((short, year, clean_label(&label[close_at + 1..])))
}

/// natbib also understands apalike's `\bibitem[Jones et al., 1990]`: the text
/// before the last comma is the author, the rest the year. Only natbib does:
/// plain LaTeX prints such a label as it stands.
pub fn natbib_reads_labels(items: &mut Dict<CSLItem>) {
    for (_, item) in items.iter_mut() {
        let Some(label) = item.csl_fields.get("_label").map(Value::py_str) else {
            continue;
        };
        if item.csl_fields.contains_key("_short") {
            continue;
        }
        if let Some(m) = APALIKE_LABEL.match_start(&label) {
            item.csl_fields.remove("_label");
            item.csl_fields
                .insert("_short", Value::Str(m.group_str(1).into()));
            item.csl_fields
                .insert("_year", Value::Str(m.group_str(2).into()));
            item.csl_fields.insert("_long", Value::Str(String::new()));
        }
    }
}

/// Author-year when the entries carry natbib labels (`Short(Year)Long`);
/// otherwise numeric, where an opaque label (alpha's `[Knu84]`) replaces the
/// number.
pub fn bbl_style(items: &Dict<CSLItem>) -> String {
    if items
        .values()
        .any(|it| it.csl_fields.contains_key("_short"))
    {
        "author-year".into()
    } else {
        "numeric".into()
    }
}
