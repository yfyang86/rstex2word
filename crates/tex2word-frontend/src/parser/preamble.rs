//! Document set-up read from the source text: siunitx and algorithm options,
//! natbib punctuation, cleveref names, the abstract heading, class date
//! rules and a few whole-source rewrites (module-level helpers of
//! `frontend/parser.py`).

use std::io;

use tex2word_bib::render::CitePunct;
use tex2word_ir::pyos;
use tex2word_ir::pystr;
use tex2word_ir::walk::math_latex_mut;
use tex2word_ir::{Document, Value};

use super::frontmatter::balanced_end;
use super::helpers::lazy_re;
use crate::colors::ColorTable;
use crate::preprocess::strip_comments;
use crate::siunitx;

lazy_re!(
    USEPACKAGE_OPTS_RE,
    r"\\usepackage\s*\[([^\]]*)\]\s*\{([^}]*)\}"
);
lazy_re!(
    USEPACKAGE_RE,
    r"\\(?:usepackage|RequirePackage)\s*(?:\[([^\]]*)\])?\s*\{([^}]*)\}"
);
lazy_re!(
    DOCCLASS_NAME_RE,
    r"\\documentclass\s*(?:\[[^\]]*\])?\s*\{([^}]*)\}"
);

/// `(options, package names)` of every `\usepackage[..]{..}`.
fn packages_with_options(source: &str) -> Vec<(&str, Vec<&str>)> {
    USEPACKAGE_OPTS_RE
        .find_iter(source)
        .iter()
        .map(|m| {
            (
                m.group_str(1),
                m.group_str(2).split(',').map(pystr::strip).collect(),
            )
        })
        .collect()
}

// --------------------------------------------------------------------------- //
// Package options
// --------------------------------------------------------------------------- //

lazy_re!(LINESNUMBERED_RE, r"\\LinesNumbered\b");

/// (algpseudocode/algorithmic `noend`, algorithm2e numbers its lines).
pub(super) fn algorithm_options(source: &str) -> (bool, bool) {
    let (mut noend, mut numbered) = (false, false);
    for (opts, names) in packages_with_options(source) {
        let flags: Vec<&str> = opts.split(',').map(pystr::strip).collect();
        let loads = |n: &[&str]| names.iter().any(|p| n.contains(p));
        if loads(&["algpseudocode", "algorithmic", "algorithmicx"]) && flags.contains(&"noend") {
            noend = true;
        }
        if names.contains(&"algorithm2e")
            && (flags.contains(&"linesnumbered") || flags.contains(&"linesnumberedhidden"))
        {
            numbered = true;
        }
    }
    (noend, numbered || LINESNUMBERED_RE.is_match(source))
}

lazy_re!(SISETUP_RE, r"\\sisetup\s*\{");

/// The document's siunitx options: package options, then every `\sisetup`.
pub(super) fn sisetup(source: &str) -> siunitx::Options {
    let mut opts = siunitx::Options::new();
    let mut update = |text: &str| {
        for (k, v) in siunitx::parse_keyvals(text) {
            opts.insert(k, v);
        }
    };
    for (o, names) in packages_with_options(source) {
        if names.contains(&"siunitx") {
            update(o);
        }
    }
    for m in SISETUP_RE.find_iter(source) {
        let mut depth = 1i64;
        let mut end = source.len();
        for (off, c) in source[m.end()..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                end = m.end() + off + 1;
                break;
            }
        }
        // Python's source[m.end():i - 1] drops the last character read
        let body = &source[m.end()..end];
        let cut = body.char_indices().next_back().map_or(0, |(i, _)| i);
        update(&body[..cut]);
    }
    opts
}

lazy_re!(
    CREFNAME_RE,
    r"\\(crefname|Crefname)\s*\{([^{}]*)\}\s*\{([^{}]*)\}\s*\{([^{}]*)\}"
);

/// cleveref's package options and `\crefname`/`\Crefname` overrides.
pub(super) fn cleveref_setup(preamble: &str) -> Value {
    let mut options: Vec<Value> = Vec::new();
    for (opts, names) in packages_with_options(preamble) {
        if names.contains(&"cleveref") {
            options.extend(
                opts.split(',')
                    .map(pystr::strip)
                    .filter(|o| !o.is_empty())
                    .map(|o| Value::Str(o.into())),
            );
        }
    }
    let mut plain: Vec<(String, Value)> = Vec::new();
    let mut capital: Vec<(String, Value)> = Vec::new();
    for m in CREFNAME_RE.find_iter(preamble) {
        let table = if m.group_str(1) == "crefname" {
            &mut plain
        } else {
            &mut capital
        };
        let kind = pystr::strip(m.group_str(2)).to_string();
        let names = Value::Array(vec![
            Value::Str(pystr::strip(m.group_str(3)).into()),
            Value::Str(pystr::strip(m.group_str(4)).into()),
        ]);
        match table.iter_mut().find(|(k, _)| *k == kind) {
            Some((_, v)) => *v = names,
            None => table.push((kind, names)),
        }
    }
    Value::Object(vec![
        ("options".into(), Value::Array(options)),
        ("crefname".into(), Value::Object(plain)),
        ("Crefname".into(), Value::Object(capital)),
    ])
}

// --------------------------------------------------------------------------- //
// Class rules
// --------------------------------------------------------------------------- //

/// Classes whose `\maketitle` prints no date at all (`\date` is ignored).
pub(super) const NO_DATE_CLASSES: &[&str] = &["IEEEtran", "ieeeconf", "llncs", "acmart", "sn-jnl"];
/// Classes that print a date only when `\date` is given.
pub(super) const NO_DEFAULT_DATE_CLASSES: &[&str] = &["amsart", "amsproc", "amsbook"];

lazy_re!(
    ABSTRACTNAME_NEW_RE,
    r"\\(?:re)?newcommand\*?\s*\{?\\abstractname\}?\s*\{([^{}]*)\}"
);
lazy_re!(ABSTRACTNAME_DEF_RE, r"\\def\\abstractname\s*\{([^{}]*)\}");

/// The abstract's name and how the class prints it.
pub(super) fn abstract_heading(
    doc_class: &str,
    source: &str,
    language: Option<&str>,
) -> (String, String) {
    let declared = ABSTRACTNAME_NEW_RE
        .search(source)
        .or_else(|| ABSTRACTNAME_DEF_RE.search(source));
    let name = if let Some(m) = declared {
        pystr::strip(m.group_str(1)).to_string()
    } else if doc_class.starts_with("ctex") {
        "摘要".into()
    } else {
        let lang = pystr::lower(language.unwrap_or("").split('-').next().unwrap_or(""));
        match lang.as_str() {
            "de" => "Zusammenfassung",
            "fr" => "Résumé",
            "es" => "Resumen",
            "it" => "Sommario",
            "pt" => "Resumo",
            "nl" => "Samenvatting",
            "ru" => "Аннотация",
            "pl" => "Streszczenie",
            "zh" => "摘要",
            "ja" => "概要",
            "ko" => "요약",
            _ => "Abstract",
        }
        .into()
    };
    let form = match doc_class {
        "letter" | "moderncv" | "beamer" | "revtex4" | "revtex4-1" | "revtex4-2" => "none",
        "IEEEtran" => "dash",
        "amsart" | "amsproc" | "amsbook" | "llncs" | "svjour3" | "svmult" | "lipics-v2021"
        | "smfart" => "runin",
        _ => "block",
    };
    (name, form.into())
}

/// Conference style packages whose `\maketitle` prints no date.
fn is_no_date_style(name: &str) -> bool {
    lazy_re!(
        NO_DATE_STYLES,
        r"^(iclr\d*_conference|icml\d*|neurips_?\d*|nips_?\d*|aaai\d*|acl\d*|emnlp\d*|naacl\d*|eacl\d*|coling\d*|colm\d*_conference|tmlr|cvpr|iccv|eccv|wacv|ijcai\d*|aistats\d*|uai\d*|corl_?\d*|collas\d*_conference|interspeech|spconf)$"
    );
    NO_DATE_STYLES.match_start(name).is_some()
}

/// A local `.sty`/`.cls` next to the document, comments stripped.
fn local_file(base_dir: &str, name: &str) -> io::Result<Option<String>> {
    let path = pyos::join(base_dir, &[name]);
    if !pyos::isfile(&path) {
        return Ok(None);
    }
    // errors="replace"; OSError skips the file
    let Ok(bytes) = std::fs::read(&path) else {
        return Ok(None);
    };
    let text = pyos::universal_newlines(&String::from_utf8_lossy(&bytes));
    Ok(Some(strip_comments(&text)))
}

lazy_re!(
    DEFINES_MAKETITLE_RE,
    r"\\(?:re)?(?:def|newcommand|renewcommand)\s*\{?\\@?maketitle\b"
);

/// A conference style that replaces `\maketitle` with one that has no date
/// line: a known style package, or a local `.sty`/`.cls` that defines
/// `\maketitle` and never uses `\@date`.
pub(super) fn style_prints_no_date(source: &str, base_dir: &str) -> io::Result<bool> {
    let mut names: Vec<&str> = Vec::new();
    for m in USEPACKAGE_RE.find_iter(source) {
        names.extend(m.group_str(2).split(',').map(pystr::strip));
    }
    let mut files: Vec<String> = names.iter().map(|n| format!("{n}.sty")).collect();
    if let Some(m) = DOCCLASS_NAME_RE.search(source) {
        files.push(format!("{}.cls", pystr::strip(m.group_str(1))));
    }
    if names.iter().any(|n| is_no_date_style(n)) {
        return Ok(true);
    }
    for name in files {
        if let Some(text) = local_file(base_dir, &name)? {
            if DEFINES_MAKETITLE_RE.is_match(&text) && !text.contains("\\@date") {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// --------------------------------------------------------------------------- //
// natbib
// --------------------------------------------------------------------------- //

fn brackets(name: &str) -> Option<(&'static str, &'static str)> {
    Some(match name {
        "round" => ("(", ")"),
        "square" => ("[", "]"),
        "curly" => ("{", "}"),
        "angle" => ("<", ">"),
        _ => return None,
    })
}

/// (open, close, citation separator, mode, author-year sep, year-year sep)
type Preset = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

/// natbib's built-in `\bibstyle@<name>` presets.
fn preset(name: &str) -> Option<Preset> {
    const AY: Preset = ("(", ")", ";", "a", ",", ",");
    const PLAIN: Preset = ("[", "]", ",", "n", "", ",");
    const PLAINNAT: Preset = ("[", "]", ",", "a", ",", ",");
    Some(match name {
        "chicago" | "copernicus" | "egu" | "egs" | "pass" | "anngeo" | "nlinproc" => AY,
        "named" => ("[", "]", ";", "a", ",", ","),
        "agu" => ("[", "]", ";", "a", ",", ", "),
        "agsm" | "kluwer" => ("(", ")", ",", "a", "", ","),
        "dcu" => ("(", ")", ";", "a", ";", ","),
        "aa" => ("(", ")", ";", "a", "", ","),
        "cospar" => ("/", "/", ",", "n", "", ""),
        "esa" => ("(Ref. ", ")", ",", "n", "", ""),
        "nature" => ("", "", ",", "n", "", ","),
        "plain" | "alpha" | "abbrv" | "unsrt" => PLAIN,
        "plainnat" | "abbrvnat" | "unsrtnat" => PLAINNAT,
        _ => return None,
    })
}

fn apply_preset(punct: &mut CitePunct, spec: (&str, &str, &str, &str, &str, &str)) {
    punct.open = spec.0.into();
    punct.close = spec.1.into();
    punct.sep = format!("{} ", spec.2);
    punct.numbers = matches!(spec.3, "n" | "s");
    punct.aysep = spec.4.into();
    punct.yysep = spec.5.into();
}

/// Package options that choose the punctuation and so switch the presets off.
fn is_explicit_option(opt: &str) -> bool {
    matches!(
        opt,
        "round"
            | "square"
            | "angle"
            | "curly"
            | "comma"
            | "semicolon"
            | "colon"
            | "numbers"
            | "super"
            | "nobibstyle"
    )
}

fn natbib_value(value: &str) -> String {
    pystr::strip_chars(pystr::strip(value), "{}")
        .replace('~', " ")
        .replace("\\ ", " ")
}

/// Style packages that load natbib themselves.
fn is_natbib_style(name: &str) -> bool {
    lazy_re!(
        NATBIB_STYLES,
        r"^(iclr\d*_conference|icml\d*|neurips_?\d*|nips_?\d*|jmlr\d*|tmlr|aaai\d*|acl\d*|emnlp\d*|naacl\d*|coling\d*|colm\d*_conference|aistats\d*|uai\d*|collas\d*_conference|rlc|rlj|corl_?\d*|eacl\d*|acl_natbib)$"
    );
    NATBIB_STYLES.match_start(name).is_some()
}

lazy_re!(
    PASSOPTIONS_RE,
    r"\\PassOptionsToPackage\s*\{([^}]*)\}\s*\{natbib\}"
);
lazy_re!(
    CITESTYLE_RE,
    concat!(
        r"\\(setcitestyle|citestyle)\s*\{((?:[^{}]|\{[^{}]*\})*)\}|\\bibpunct\s*",
        r"(?:\[[^\]]*\])?\s*",
        r"\{([^{}]*)\}\s*\{([^{}]*)\}\s*\{([^{}]*)\}\s*\{([^{}]*)\}\s*\{([^{}]*)\}\s*\{([^{}]*)\}\s*"
    )
);
lazy_re!(SETSTYLE_SPLIT_RE, r",(?![^{]*\})");
lazy_re!(BIBSTYLE_NAME_RE, r"\\bibliographystyle\s*\{([^{}]*)\}");

struct NatbibScan<'a> {
    base_dir: &'a str,
    punct: CitePunct,
    options: Vec<String>,
    /// local style files first, the document last
    texts: Vec<String>,
}

impl NatbibScan<'_> {
    fn scan(&mut self, text: &str, depth: usize) -> io::Result<()> {
        for m in PASSOPTIONS_RE.find_iter(text) {
            self.options
                .extend(m.group_str(1).split(',').map(|o| pystr::strip(o).into()));
        }
        for m in USEPACKAGE_RE.find_iter(text) {
            for name in m.group_str(2).split(',').map(pystr::strip) {
                if name == "natbib" {
                    self.punct.natbib = true;
                    self.options
                        .extend(m.group_str(1).split(',').map(|o| pystr::strip(o).into()));
                } else if is_natbib_style(name) {
                    self.punct.natbib = true;
                } else if name == "apalike" {
                    // apalike.sty: "(Jones, 1990; ...)", no natbib
                    self.punct.plain_open = "(".into();
                    self.punct.plain_close = ")".into();
                    self.punct.plain_sep = "; ".into();
                }
                if depth == 0 && name != "natbib" && !name.is_empty() {
                    // a local style file may load natbib
                    if let Some(local) = local_file(self.base_dir, &format!("{name}.sty"))? {
                        self.texts.push(local.clone());
                        self.scan(&local, depth + 1)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// How natbib punctuates citations in this document: whether it is loaded
/// (directly, or by a conference style file), its package options,
/// `\bibpunct` / `\setcitestyle` / `\citestyle`, and the preset natbib applies
/// for the `\bibliographystyle` when none of those chose.
pub(super) fn natbib_setup(source: &str, base_dir: &str) -> io::Result<CitePunct> {
    let mut scan = NatbibScan {
        base_dir,
        punct: CitePunct::default(),
        options: Vec::new(),
        texts: Vec::new(),
    };
    scan.scan(source, 0)?;
    let NatbibScan {
        mut punct,
        mut options,
        mut texts,
        ..
    } = scan;
    texts.push(source.to_string());
    let mut live = true; // the \bibstyle@<name> hook
                         // \ProcessOptions runs the options in natbib's declaration order
    options.sort_by_key(|o| match o.as_str() {
        "numbers" => 0,
        "super" => 1,
        "authoryear" => 2,
        _ => 3,
    });
    for opt in &options {
        if let Some((open, close)) = brackets(opt) {
            punct.open = open.into();
            punct.close = close.into();
        } else {
            match opt.as_str() {
                "comma" => punct.sep = ", ".into(),
                "semicolon" | "colon" => punct.sep = "; ".into(),
                "numbers" => {
                    punct.numbers = true;
                    punct.sep = ", ".into();
                    punct.open = "[".into();
                    punct.close = "]".into();
                }
                "super" => punct.numbers = true,
                "authoryear" => {
                    punct.numbers = false;
                    punct.sep = "; ".into();
                    punct.open = "(".into();
                    punct.close = ")".into();
                    live = true;
                }
                "bibstyle" => live = true,
                _ => {}
            }
        }
        if is_explicit_option(opt) {
            live = false;
        }
    }

    for text in &texts {
        for m in CITESTYLE_RE.find_iter(text) {
            punct.natbib = true;
            live = false;
            match m.group(1) {
                None => {
                    let (aysep, yysep) =
                        (natbib_value(m.group_str(7)), natbib_value(m.group_str(8)));
                    apply_preset(
                        &mut punct,
                        (
                            m.group_str(3),
                            m.group_str(4),
                            pystr::strip(m.group_str(5)),
                            pystr::strip(m.group_str(6)),
                            &aysep,
                            &yysep,
                        ),
                    );
                }
                Some("citestyle") => {
                    if let Some(spec) = preset(pystr::strip(m.group_str(2))) {
                        apply_preset(&mut punct, spec);
                    }
                }
                Some(_) => {
                    for part in SETSTYLE_SPLIT_RE.split(m.group_str(2), 0) {
                        set_citestyle_key(&mut punct, part.unwrap_or(""));
                    }
                }
            }
        }
    }
    let name = BIBSTYLE_NAME_RE
        .search(source)
        .map_or("", |m| pystr::strip(m.group_str(1)));
    if live && punct.natbib {
        if let Some(spec) = preset(name) {
            apply_preset(&mut punct, spec);
            if name == "agsm" || name == "kluwer" {
                punct.and_word = "&".into(); // these presets set \harvardand
            }
        }
    }
    Ok(punct)
}

/// One `key` or `key=value` of `\setcitestyle`.
fn set_citestyle_key(punct: &mut CitePunct, part: &str) {
    let part = pystr::strip(part);
    let (key, value) = match part.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (part, None),
    };
    let key = pystr::strip(key);
    let Some(value) = value.map(natbib_value) else {
        if let Some((open, close)) = brackets(key) {
            punct.open = open.into();
            punct.close = close.into();
        }
        match key {
            "comma" => punct.sep = ", ".into(),
            "semicolon" | "colon" => punct.sep = "; ".into(),
            "numbers" | "super" => punct.numbers = true,
            "authoryear" => punct.numbers = false,
            _ => {}
        }
        return;
    };
    match key {
        "open" => punct.open = value,
        "close" => punct.close = value,
        "citesep" => punct.sep = format!("{value} "),
        "aysep" => punct.aysep = value,
        "yysep" => punct.yysep = value,
        _ => {}
    }
}

// --------------------------------------------------------------------------- //
// Source and IR rewrites
// --------------------------------------------------------------------------- //

lazy_re!(
    CAPTION_OPEN_RE,
    r"\\(?:sub)?caption(?:of\s*\{[^{}]*\}|box)?\*?\s*(?:\[(?:[^\[\]{}]|\{[^{}]*\})*\]\s*)?\{"
);
lazy_re!(LABEL_IN_CAPTION_RE, r"\\label\s*\{([^{}]*)\}[ \t]*");

/// `\caption{\label{x} Text}` -> `\caption{Text}\label{x}`. A label written
/// inside its caption names that float, exactly like one written after it.
pub(super) fn hoist_caption_labels(text: &str) -> String {
    if !text.contains("\\label") {
        return text.to_string();
    }
    let mut out = String::new();
    let mut pos = 0;
    for m in CAPTION_OPEN_RE.find_iter(text) {
        if m.start() < pos {
            continue;
        }
        let Some(end) = balanced_end(text, m.end() - 1, '{', '}') else {
            continue;
        };
        let inner = &text[m.end()..end];
        let labels = LABEL_IN_CAPTION_RE.findall(inner);
        if labels.is_empty() {
            continue;
        }
        out.push_str(&text[pos..m.end()]);
        out.push_str(pystr::lstrip(&LABEL_IN_CAPTION_RE.sub("", inner)));
        out.push('}');
        for lab in labels {
            out.push_str("\\label{");
            out.push_str(lab);
            out.push('}');
        }
        pos = end + 1;
    }
    out.push_str(&text[pos..]);
    out
}

lazy_re!(AT_META_RE, r"\\@(title|author|date)(?![A-Za-z@])");
lazy_re!(THANKS_RE, r"\\(?:thanks|footnote)\s*\{");

/// What the last `\title{…}`/`\author{…}`/`\date{…}` stored, without its
/// `\thanks` notes.
fn stored_front_matter(text: &str, name: &str) -> Option<String> {
    let re = tex2word_ir::re::Regex::new(&format!(r"\\{name}\s*(?:\[[^\]]*\])?\s*\{{"));
    let Some(m) = re.find_iter(text).pop() else {
        return (name == "date").then(|| "\\today".to_string());
    };
    let end = balanced_end(text, m.end() - 1, '{', '}')?;
    let mut value = text[m.end()..end].to_string();
    while let Some(t) = THANKS_RE.search(&value) {
        let Some(t_end) = balanced_end(&value, t.end() - 1, '{', '}') else {
            break;
        };
        value = format!("{}{}", &value[..t.start()], &value[t_end + 1..]);
    }
    Some(value)
}

/// `\@title` / `\@author` / `\@date` in the body (often reached through a
/// `\let\mytitle\@title` in the preamble): what `\title{...}` stored.
pub(super) fn saved_front_matter(body: &str, preamble: &str) -> String {
    if !AT_META_RE.is_match(body) {
        return body.to_string();
    }
    let text = format!("{preamble}{body}");
    let mut found: Vec<(&str, Option<String>)> = Vec::new();
    AT_META_RE.sub_fn(body, |m| {
        let name = match m.group_str(1) {
            "title" => "title",
            "author" => "author",
            _ => "date",
        };
        let value = match found.iter().find(|(n, _)| *n == name) {
            Some((_, v)) => v.clone(),
            None => {
                let v = stored_front_matter(&text, name);
                found.push((name, v.clone()));
                v
            }
        };
        value.map_or_else(|| m.as_str().to_string(), |v| format!("{{{v}}}"))
    })
}

lazy_re!(
    MATH_COLOUR_RE,
    r"\\(textcolor|mathcolor|color|colorbox)\s*\{([^{}]*)\}"
);

/// Rewrite colour names inside formulas to `[HTML]{RRGGBB}`: the math engine
/// knows xcolor's own names, not the ones this document defines.
pub(super) fn resolve_math_colours(doc: &mut Document, table: &ColorTable) {
    math_latex_mut(&mut doc.blocks, &mut doc.meta, |latex| {
        if !latex.contains("color") {
            return;
        }
        *latex = MATH_COLOUR_RE.sub_fn(latex, |m| match table.resolve(m.group_str(2), None) {
            Some(hex) => format!("\\{}[HTML]{{{hex}}}", m.group_str(1)),
            None => m.as_str().to_string(),
        });
    });
}
