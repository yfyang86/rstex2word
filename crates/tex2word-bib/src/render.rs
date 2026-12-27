//! CSL-JSON -> formatted reference strings + in-text citation resolution
//! (port of `bib/render.py`).
//!
//! A pragmatic static formatter supporting two styles: `numeric` ([1], [2],
//! ...) and `author-year` ((Author, 2020)). The optional `--csl` engine
//! (citeproc-py) is outside the core install; asking for it warns and falls
//! back to this formatter, as the reference does without the extra.

use tex2word_ir::pystr;
use tex2word_ir::walk::{self, NodeRef};
use tex2word_ir::{
    Bibliography, Block, CSLItem, Cite, ConversionReport, Dict, Document, Inline, Value,
};

/// bibliographystyle -> one of the two supported style families.
pub fn style_family(bibstyle: &str) -> String {
    let name = pystr::lower(pystr::strip(bibstyle));
    if name == "numeric" || name == "author-year" {
        return name; // already a family (idempotent)
    }
    match name.as_str() {
        "plainnat" | "apalike" | "abbrvnat" | "agsm" | "harvard" | "chicago" | "apa" => {
            "author-year"
        }
        _ => "numeric",
    }
    .into()
}

/// How in-text citations are punctuated (natbib's `\bibpunct`).
#[derive(Debug, Clone, PartialEq)]
pub struct CitePunct {
    pub open: String,
    pub close: String,
    /// between citations
    pub sep: String,
    /// between author and year
    pub aysep: String,
    /// between years of one author
    pub yysep: String,
    /// "Smith and Jones" ("&" for APA styles)
    pub and_word: String,
    /// natbib is loaded: a bare `\cite` is textual in author-year mode, and
    /// `\citet` in numeric mode names the authors
    pub natbib: bool,
    /// brackets of a citation LaTeX itself prints (no natbib): "[1]"
    pub plain_open: String,
    pub plain_close: String,
    pub plain_sep: String,
    /// natbib's numbers/super option: numeric whatever the .bst says
    pub numbers: bool,
}

impl Default for CitePunct {
    fn default() -> Self {
        CitePunct {
            open: "(".into(),
            close: ")".into(),
            sep: "; ".into(),
            aysep: ",".into(),
            yysep: ",".into(),
            and_word: "and".into(),
            natbib: false,
            plain_open: "[".into(),
            plain_close: "]".into(),
            plain_sep: ", ".into(),
            numbers: false,
        }
    }
}

/// The resolved bibliography (`render.Bibliography`).
#[derive(Debug, Clone, Default)]
pub struct Biblio {
    pub entries: Vec<CSLItem>,
    pub style: String,
    pub punct: CitePunct,
    /// citekey -> in-text label (e.g. "1" or "Smith, 2020")
    pub labels: Dict<String>,
    /// citekey -> 1-based position (numeric ordering)
    pub numbers: Dict<i64>,
}

// --------------------------------------------------------------------------- //
// Name / field helpers
// --------------------------------------------------------------------------- //

fn names<'a>(item: &'a CSLItem, role: &str) -> &'a [Value] {
    item.csl_fields
        .get(role)
        .and_then(Value::as_array)
        .unwrap_or(&[])
}

/// A non-empty (truthy) field as Python's `str()` prints it.
fn field(item: &CSLItem, key: &str) -> Option<String> {
    item.csl_fields
        .get(key)
        .filter(|v| v.py_truthy())
        .map(Value::py_str)
}

fn year(item: &CSLItem) -> String {
    let suffix = item
        .csl_fields
        .get("_suffix")
        .map_or(String::new(), Value::py_str);
    match field(item, "_year") {
        // natbib label from the .bbl
        Some(y) => y + &suffix,
        None => bare_year(item) + &suffix,
    }
}

/// The year without its a/b suffix.
fn plain_year(item: &CSLItem) -> String {
    let y = year(item);
    let mut chars = y.chars().rev();
    match (chars.next(), chars.next()) {
        (Some(s), Some(d)) if s.is_ascii_lowercase() && pystr::is_decimal(d) => {
            y[..y.len() - 1].to_string()
        }
        _ => y,
    }
}

fn bare_year(item: &CSLItem) -> String {
    if let Some(issued) = item
        .csl_fields
        .get("issued")
        .filter(|v| v.as_object().is_some())
    {
        if let Some(parts) = issued.get("date-parts").filter(|p| p.py_truthy()) {
            if let Some(first) = parts
                .as_array()
                .and_then(|a| a.first())
                .filter(|f| f.py_truthy())
            {
                if let Some(v) = first.as_array().and_then(|a| a.first()) {
                    return v.py_str();
                }
            }
        }
    }
    "n.d.".into()
}

fn name_part(name: &Value, key: &str) -> String {
    name.get(key).map_or(String::new(), Value::py_str)
}

fn family(name: &Value) -> String {
    pystr::strip(&name_part(name, "family")).to_string()
}

fn initials(given: &str) -> String {
    pystr::split_ws(given)
        .into_iter()
        .map(|p| format!("{}.", p.chars().next().unwrap()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The in-text author form: "Smith", "Smith and Jones", "Smith et al.".
fn author_label(item: &CSLItem, and_word: &str, full: bool) -> String {
    if let Some(short) = field(item, "_short") {
        // natbib label from the .bbl: exactly what LaTeX prints
        return match field(item, "_long") {
            Some(long) if full => long,
            _ => short,
        };
    }
    let mut ns = names(item, "author");
    if ns.is_empty() {
        ns = names(item, "editor");
    }
    if ns.is_empty() {
        return item.id.clone();
    }
    let fams: Vec<String> = ns.iter().map(family).collect();
    match fams.len() {
        1 => fams[0].clone(),
        2 => format!("{} {and_word} {}", fams[0], fams[1]),
        n if full => format!("{}, {and_word} {}", fams[..n - 1].join(", "), fams[n - 1]),
        _ => format!("{} et al.", fams[0]),
    }
}

fn has_author(item: &CSLItem) -> bool {
    field(item, "_short").is_some()
        || !names(item, "author").is_empty()
        || !names(item, "editor").is_empty()
}

fn format_authors(item: &CSLItem) -> String {
    let rendered: Vec<String> = names(item, "author")
        .iter()
        .map(|n| {
            let fam = family(n);
            let given = name_part(n, "given");
            if given.is_empty() {
                fam
            } else {
                let s = format!("{fam}, {}", initials(&given));
                pystr::strip(&s).trim_end_matches(',').to_string()
            }
        })
        .collect();
    match rendered.len() {
        0 => String::new(),
        1 => rendered[0].clone(),
        n => format!("{} & {}", rendered[..n - 1].join(", "), rendered[n - 1]),
    }
}

// --------------------------------------------------------------------------- //
// Reference list formatting
// --------------------------------------------------------------------------- //

/// Render a single CSL item as a formatted reference string.
pub fn format_reference(item: &CSLItem) -> String {
    let f = &item.csl_fields;
    let get = |k: &str| f.get(k).filter(|v| v.py_truthy());
    // a real CSL engine may have pre-formatted this entry
    if let Some(v) = get("_formatted") {
        return pystr::strip(&v.py_str()).to_string();
    }
    // thebibliography \bibitem entries carry only free-text 'note'
    if names(item, "author").is_empty() && !f.contains_key("title") {
        if let Some(note) = f.get("note") {
            return pystr::strip(&note.py_str()).to_string();
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let authors = format_authors(item);
    if authors.is_empty() {
        parts.push(format!("({}).", year(item)));
    } else {
        parts.push(format!("{authors} ({}).", year(item)));
    }
    if let Some(title) = get("title") {
        parts.push(format!("{}.", title.py_str()));
    }
    if let Some(container) = get("container-title") {
        let mut detail = container.py_str();
        if let Some(v) = get("volume") {
            detail.push_str(&format!(", {}", v.py_str()));
        }
        if let Some(v) = get("issue") {
            detail.push_str(&format!("({})", v.py_str()));
        }
        if let Some(v) = get("page") {
            detail.push_str(&format!(", {}", v.py_str()));
        }
        parts.push(format!("{detail}."));
    } else if let Some(p) = get("publisher") {
        parts.push(format!("{}.", p.py_str()));
    }
    if let Some(doi) = get("DOI") {
        parts.push(format!("https://doi.org/{}", doi.py_str()));
    } else if let Some(url) = get("URL") {
        parts.push(url.py_str());
    }
    let joined: Vec<&str> = parts
        .iter()
        .map(String::as_str)
        .filter(|p| !p.is_empty())
        .collect();
    pystr::strip(&joined.join(" ")).to_string()
}

// --------------------------------------------------------------------------- //
// In-text citation rendering
// --------------------------------------------------------------------------- //

fn cite_one(key: &str, biblio: &Biblio) -> String {
    biblio
        .labels
        .get(key)
        .cloned()
        .unwrap_or_else(|| key.to_string())
}

/// Years of one author: "1990, 1991"; the same year's a/b forms share it,
/// "1990a,b" (natbib).
fn year_runs(years: &[String], yysep: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut prev = String::new();
    for y in years {
        let mut chars = y.chars().rev();
        let (base, suffix) = match (chars.next(), chars.next()) {
            (Some(s), Some(d)) if pystr::is_alpha(s) && pystr::is_digit(d) => {
                let cut = y.len() - s.len_utf8();
                (y[..cut].to_string(), y[cut..].to_string())
            }
            _ => (y.clone(), String::new()),
        };
        match out.last_mut() {
            Some(last) if !suffix.is_empty() && base == prev => {
                last.push_str(yysep);
                last.push_str(&suffix);
            }
            _ => out.push(y.clone()),
        }
        prev = base;
    }
    out.join(&format!("{yysep} "))
}

fn lookup<'a>(biblio: &'a Biblio, key: &str) -> Option<&'a CSLItem> {
    biblio.entries.iter().rev().find(|e| e.id == key)
}

/// `(author, [years])` per citation; consecutive works of the same authors
/// share one entry, as natbib prints them.
fn author_groups(cite: &Cite, biblio: &Biblio) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for k in &cite.keys {
        let Some(item) = lookup(biblio, k) else {
            groups.push((k.clone(), Vec::new()));
            continue;
        };
        let author = author_label(item, &biblio.punct.and_word, cite.full);
        match groups.last_mut() {
            Some((a, years)) if *a == author && !years.is_empty() => years.push(year(item)),
            _ => groups.push((author, vec![year(item)])),
        }
    }
    groups
}

/// Render an in-text marker for a `Cite` node against the bibliography,
/// following natbib: `\citep` "(A, 1990; B, 1991)", `\citet` "A (1990)",
/// `\citealp` "A, 1990", `\citealt` "A 1990", `\citeauthor` "A", `\citeyear`
/// "1990", `\citeyearpar` "(1990)".
pub fn render_citation(cite: &Cite, biblio: &Biblio) -> String {
    let p = &biblio.punct;
    let mut mode = cite.mode.as_str();
    let numeric = biblio.style == "numeric";
    if cite.bare && p.natbib && !numeric && mode == "paren" {
        mode = "text"; // natbib: \cite is \citet in author-year mode
    }

    if mode == "author" {
        return cite
            .keys
            .iter()
            .map(|k| {
                lookup(biblio, k)
                    .map_or_else(|| k.clone(), |it| author_label(it, &p.and_word, cite.full))
            })
            .collect::<Vec<_>>()
            .join(&p.sep);
    }
    if mode == "year" || mode == "yearpar" {
        // natbib prints no a/b suffix on a year when it cites by number
        let year_of = if numeric && p.natbib {
            plain_year
        } else {
            year
        };
        let listed = cite
            .keys
            .iter()
            .map(|k| lookup(biblio, k).map_or_else(|| k.clone(), year_of))
            .collect::<Vec<_>>()
            .join(&p.sep);
        return if mode == "yearpar" {
            format!("{}{listed}{}", p.open, p.close)
        } else {
            listed
        };
    }
    if mode == "num" {
        return cite
            .keys
            .iter()
            .map(|k| {
                biblio
                    .numbers
                    .get(k)
                    .map_or_else(|| "?".to_string(), i64::to_string)
            })
            .collect::<Vec<_>>()
            .join(", ");
    }

    let pre = cite
        .prefix
        .as_deref()
        .filter(|p| !p.is_empty())
        .map_or(String::new(), |p| format!("{p} "));
    let post = cite
        .suffix
        .as_deref()
        .filter(|s| !s.is_empty())
        .map_or(String::new(), |s| format!(", {s}"));

    if numeric {
        // natbib punctuates numbers like any citation; LaTeX itself uses "[1, 2]"
        let (nopen, nclose, nsep) = if p.natbib {
            (&p.open, &p.close, &p.sep)
        } else {
            (&p.plain_open, &p.plain_close, &p.plain_sep)
        };
        let inner = cite
            .keys
            .iter()
            .map(|k| cite_one(k, biblio))
            .collect::<Vec<_>>()
            .join(nsep);
        if (mode == "text" || mode == "alt") && p.natbib {
            // natbib numbers: \citet names the authors, "Jones et al. [3]";
            // works of the same authors share the name
            let mut named: Vec<(Option<String>, Vec<&String>)> = Vec::new();
            for k in &cite.keys {
                let author = lookup(biblio, k)
                    .filter(|it| has_author(it))
                    .map(|it| author_label(it, &p.and_word, cite.full));
                match named.last_mut() {
                    Some((a, keys)) if *a == author => keys.push(k),
                    _ => named.push((author, vec![k])),
                }
            }
            let mut parts: Vec<String> = Vec::new();
            for (n, (author, keys)) in named.iter().enumerate() {
                let last = n == named.len() - 1;
                let post = if last { post.as_str() } else { "" };
                let nums = keys
                    .iter()
                    .map(|k| cite_one(k, biblio))
                    .collect::<Vec<_>>()
                    .join(", ");
                let num = if mode == "alt" {
                    let pre = if n == 0 { pre.as_str() } else { "" };
                    format!("{pre}{nums}{post}")
                } else {
                    format!("{nopen}{pre}{nums}{post}{nclose}")
                };
                parts.push(match author.as_deref().filter(|a| !a.is_empty()) {
                    Some(a) => format!("{a} {num}"),
                    None => num,
                });
            }
            return parts.join(nsep);
        }
        if mode == "alp" || mode == "alt" {
            return format!("{pre}{inner}{post}");
        }
        return format!("{nopen}{pre}{inner}{post}{nclose}");
    }

    // author-year
    let groups = author_groups(cite, biblio);
    if mode == "text" {
        let mut textual: Vec<String> = Vec::new();
        for (n, (author, years)) in groups.iter().enumerate() {
            if years.is_empty() {
                textual.push(author.clone());
                continue;
            }
            let last = n == groups.len() - 1;
            let post = if last { post.as_str() } else { "" };
            textual.push(format!(
                "{author} {}{pre}{}{post}{}",
                p.open,
                year_runs(years, &p.yysep),
                p.close
            ));
        }
        return textual.join(&p.sep);
    }
    let aysep = if mode == "alt" {
        " ".to_string()
    } else {
        format!("{} ", p.aysep)
    };
    let inner = groups
        .iter()
        .map(|(author, years)| {
            if years.is_empty() {
                author.clone()
            } else {
                format!("{author}{aysep}{}", year_runs(years, &p.yysep))
            }
        })
        .collect::<Vec<_>>()
        .join(&p.sep);
    if mode == "alp" || mode == "alt" {
        return format!("{pre}{inner}{post}");
    }
    format!("{}{pre}{inner}{post}{}", p.open, p.close)
}

// --------------------------------------------------------------------------- //
// Assembly
// --------------------------------------------------------------------------- //

/// Build the bibliography for the cited keys in the chosen style. A `_order`
/// (from a `.bbl`/`thebibliography`) fixes the order; a `_label` overrides
/// the computed in-text label.
pub fn build_bibliography(
    items: &Dict<CSLItem>,
    cited_keys: &[String],
    style: &str,
    punct: CitePunct,
) -> Biblio {
    let numeric = style == "numeric";
    let known: Vec<&str> = cited_keys
        .iter()
        .map(String::as_str)
        .filter(|k| items.contains_key(k))
        .collect();
    let item = |k: &str| items.get(k).unwrap();
    // a typeset list (.bbl, thebibliography) prints every entry it holds, cited
    // or not, and numbers them by position
    let listed: Vec<&str> = items
        .iter()
        .filter(|(_, it)| it.csl_fields.contains_key("_order"))
        .map(|(k, _)| k.as_str())
        .collect();
    let mut ordered: Vec<&str> = known.clone();
    if !listed.is_empty() {
        ordered = listed.clone();
        ordered.extend(known.iter().filter(|k| !listed.contains(k)));
        let order_of = |k: &str| {
            item(k)
                .csl_fields
                .get("_order")
                .and_then(Value::as_f64)
                .unwrap_or((1u64 << 30) as f64)
        };
        ordered.sort_by(|a, b| {
            order_of(a)
                .partial_cmp(&order_of(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    } else if !numeric {
        ordered.sort_by_key(|k| {
            (
                pystr::lower(&author_label(item(k), "and", false)),
                year(item(k)),
            )
        });
    }
    let mut biblio = Biblio {
        style: style.to_string(),
        punct,
        ..Biblio::default()
    };
    let and_word = biblio.punct.and_word.clone();
    let mut entries: Vec<CSLItem> = ordered.iter().map(|k| item(k).clone()).collect();
    if !numeric {
        disambiguate_years(&mut entries, &and_word);
    }
    for (i, (key, it)) in ordered.iter().zip(entries).enumerate() {
        let n = i as i64 + 1;
        biblio.numbers.insert(*key, n);
        let explicit = field(&it, "_label");
        let label = match explicit {
            Some(e) if numeric && !biblio.punct.numbers => e,
            _ if numeric => n.to_string(),
            _ => format!(
                "{}{} {}",
                author_label(&it, &and_word, false),
                biblio.punct.aysep,
                year(&it)
            ),
        };
        biblio.entries.push(it);
        biblio.labels.insert(*key, label);
    }
    biblio
}

/// Works of the same authors in the same year get a/b/c, as author-year .bst
/// styles do ("Smith, 2020a"). Entries from a .bbl already carry theirs.
fn disambiguate_years(entries: &mut [CSLItem], and_word: &str) {
    let mut seen: Vec<((String, String), Vec<usize>)> = Vec::new();
    for (i, item) in entries.iter_mut().enumerate() {
        item.csl_fields.remove("_suffix");
        if field(item, "_year").is_some() {
            continue;
        }
        let key = (author_label(item, and_word, false), bare_year(item));
        match seen.iter_mut().find(|(k, _)| *k == key) {
            Some((_, group)) => group.push(i),
            None => seen.push((key, vec![i])),
        }
    }
    for (_, group) in seen {
        if group.len() > 1 {
            for (n, i) in group.into_iter().enumerate() {
                if let Some(c) = char::from_u32('a' as u32 + n as u32) {
                    entries[i]
                        .csl_fields
                        .insert("_suffix", Value::Str(c.to_string()));
                }
            }
        }
    }
}

/// Every `Cite` below the metadata and blocks, in reading order -- table
/// cells, captions, theorem bodies and styled spans included (`_walk_cites`).
fn collect_cites(doc: &Document) -> Vec<Cite> {
    let mut out = Vec::new();
    let mut visit = |n: NodeRef<'_>| {
        if let NodeRef::Inline(Inline::Cite(c)) = n {
            out.push(c.clone());
        }
    };
    // the front matter (title notes, abstract) reads before the body
    walk::meta_for_each_node(&doc.meta, &mut visit);
    walk::for_each_node(&doc.blocks, &mut visit);
    out
}

/// Apply `f` to every `Cite` the walk of [`collect_cites`] reaches.
fn for_each_cite_mut(doc: &mut Document, mut f: impl FnMut(&mut Cite)) {
    let mut visit = |list: &mut Vec<Inline>| {
        for n in list.iter_mut() {
            if let Inline::Cite(c) = n {
                f(c);
            }
        }
    };
    walk::meta_inline_lists_mut(&mut doc.meta, &mut visit);
    walk::inline_lists_mut(&mut doc.blocks, &mut visit);
}

/// Resolve cites, fill `Cite.rendered`, and populate the Bibliography block.
pub fn resolve_citations(
    doc: &mut Document,
    items: &Dict<CSLItem>,
    bibstyle: &str,
    report: &mut ConversionReport,
    csl_path: Option<&str>,
    nocite_keys: &[String],
    mut punct: CitePunct,
) -> Biblio {
    let mut style = style_family(bibstyle);
    if punct.numbers {
        style = "numeric".into();
    }
    let lowered = pystr::lower(bibstyle);
    if lowered.contains("apa") && lowered != "apalike" {
        punct.and_word = "&".into();
    }
    let cites = collect_cites(doc);

    let mut cited_order: Vec<String> = Vec::new();
    for cite in &cites {
        for key in &cite.keys {
            if !cited_order.contains(key) {
                cited_order.push(key.clone());
            }
            if !items.contains_key(key) {
                report.warn("\\cite", format!("unknown citation key '{key}'"));
            }
        }
    }
    // \nocite{key} / \nocite{*}: in the reference list, no in-text cite
    for key in nocite_keys {
        let targets: Vec<String> = if key == "*" {
            items.keys().cloned().collect()
        } else {
            vec![key.clone()]
        };
        for k in targets {
            if items.contains_key(&k) && !cited_order.contains(&k) {
                cited_order.push(k);
            }
        }
    }
    if csl_path.is_some_and(|p| !p.is_empty()) {
        // the citeproc engine is an optional extra the core install lacks
        report.warn(
            "--csl",
            "citeproc-py not installed; run `uv sync --extra csl`",
        );
    }
    let biblio = build_bibliography(items, &cited_order, &style, punct);
    for_each_cite_mut(doc, |c| c.rendered = Some(render_citation(c, &biblio)));
    fill_biblio_block(doc, &biblio.entries, &style);
    biblio
}

/// Fill a `\bibliography` placeholder block, else append one at the end.
fn fill_biblio_block(doc: &mut Document, entries: &[CSLItem], style: &str) {
    if let Some(Block::Bibliography(b)) = doc
        .blocks
        .iter_mut()
        .find(|b| matches!(b, Block::Bibliography(_)))
    {
        b.entries = entries.to_vec();
        b.style = style.into();
    } else if !entries.is_empty() {
        doc.blocks.push(Block::Bibliography(Bibliography {
            entries: entries.to_vec(),
            style: style.into(),
        }));
    }
}
