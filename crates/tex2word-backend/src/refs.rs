//! Cross-reference runs: `\ref`/`\eqref`/`\pageref` fields, and the named
//! forms (cleveref's `\cref` family, hyperref's `\autoref`), whose type names
//! and grouping follow `backend/document.py`.

use tex2word_ir::pystr;
use tex2word_ir::{Dict, LabelInfo, Ref, Value};
use tex2word_ooxml::xml::Element;

use crate::fields;

/// (`\cref` singular, plural, `\Cref` singular, plural)
type Names = [&'static str; 4];

/// cleveref's default names. Only equations and figures are abbreviated; the
/// `noabbrev` option spells them out too ([`unabbreviated`]).
fn cref_names(kind: &str) -> Option<Names> {
    Some(match kind {
        "equation" => ["eq.", "eqs.", "Equation", "Equations"],
        "figure" => ["fig.", "figs.", "Figure", "Figures"],
        "table" => ["table", "tables", "Table", "Tables"],
        "section" => ["section", "sections", "Section", "Sections"],
        "chapter" => ["chapter", "chapters", "Chapter", "Chapters"],
        "part" => ["part", "parts", "Part", "Parts"],
        "appendix" => ["appendix", "appendices", "Appendix", "Appendices"],
        "algorithm" => ["algorithm", "algorithms", "Algorithm", "Algorithms"],
        "listing" => ["listing", "listings", "Listing", "Listings"],
        "enumi" => ["item", "items", "Item", "Items"],
        "page" => ["page", "pages", "Page", "Pages"],
        _ => return None,
    })
}

fn unabbreviated(kind: &str) -> Option<Names> {
    Some(match kind {
        "equation" => ["equation", "equations", "Equation", "Equations"],
        "figure" => ["figure", "figures", "Figure", "Figures"],
        _ => return None,
    })
}

/// cleveref names subsections after sections.
fn cref_base(kind: &str) -> &str {
    match kind {
        "subsection" | "subsubsection" => "section",
        "listitem" => "enumi",
        _ => kind,
    }
}

/// hyperref's `\autoref` names.
fn autoref_name(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "equation" => "Equation",
        "figure" => "Figure",
        "table" => "Table",
        "section" => "section",
        "subsection" => "subsection",
        "subsubsection" => "subsubsection",
        "chapter" => "chapter",
        "part" => "Part",
        "appendix" => "Appendix",
        "algorithm" => "Algorithm",
        "listing" => "Listing",
        "enumi" => "item",
        "page" => "page",
        _ => return None,
    })
}

/// Python's `s[:1].upper() + s[1:]`.
fn upper_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => pystr::upper(&c.to_string()) + chars.as_str(),
        None => String::new(),
    }
}

/// What the reference runs of a document need to know about it.
pub(crate) struct Refs<'a> {
    /// every resolved `\label`
    pub labels: &'a Dict<LabelInfo>,
    /// the preamble's cleveref set-up (`Document::cref`)
    pub cref: &'a Value,
}

impl Refs<'_> {
    /// Append the runs of one `Ref` to paragraph `p`.
    pub fn write(&self, node: &Ref, p: &mut Element) {
        let Some(bookmark) = &node.bookmark else {
            p.append(plain("??"));
            return;
        };
        if matches!(node.style.as_str(), "abbrev" | "full" | "auto") || !node.more.is_empty() {
            self.named(node, p);
            return;
        }
        number(bookmark, &node.ref_kind, node.style == "eqref", p);
    }

    /// cleveref's `\cref`/`\Cref`/`\crefrange`/`\labelcref` and hyperref's
    /// `\autoref`: type names (singular or plural per group of consecutive
    /// same-type targets) and the numbers, equations in parentheses.
    fn named(&self, node: &Ref, p: &mut Element) {
        let named = matches!(node.style.as_str(), "abbrev" | "full" | "auto");
        let parens = node.style != "auto"; // cleveref formats equations as "(1)"
        let targets: Vec<Option<&LabelInfo>> = std::iter::once(&node.key)
            .chain(&node.more)
            .map(|k| self.labels.get(k))
            .collect();

        let target = |info: Option<&LabelInfo>, p: &mut Element| {
            let Some(info) = info else {
                p.append(plain("??"));
                return;
            };
            let kind = if node.ref_kind == "page" {
                "page"
            } else {
                info.kind.as_str()
            };
            number(&info.bookmark, kind, parens, p);
            if let Some(sub) = info.sub.as_deref().filter(|s| !s.is_empty()) {
                if matches!(kind, "figure" | "table") {
                    p.append(plain(sub));
                }
            }
        };

        if node.is_range && targets.len() == 2 {
            if named {
                p.append(plain(&(self.name(node, targets[0], true) + " ")));
            }
            target(targets[0], p);
            p.append(plain(" to "));
            target(targets[1], p);
            return;
        }
        let mut groups: Vec<(String, Vec<Option<&LabelInfo>>)> = Vec::new();
        for info in targets {
            let key = type_key(node, info);
            match groups.last_mut() {
                Some((last, group)) if *last == key => group.push(info),
                _ => groups.push((key, vec![info])),
            }
        }
        // ", " between the items of a list, " and " before its last one
        let joint = |i: usize, len: usize| if i == len - 1 { " and " } else { ", " };
        for (gi, (_, group)) in groups.iter().enumerate() {
            if gi > 0 {
                p.append(plain(joint(gi, groups.len())));
            }
            if named {
                p.append(plain(&(self.name(node, group[0], group.len() > 1) + " ")));
            }
            for (i, info) in group.iter().enumerate() {
                if i > 0 {
                    p.append(plain(joint(i, group.len())));
                }
                target(*info, p);
            }
        }
    }

    /// `\crefname{type}{..}{..}` (or `\Crefname`): the names a type was given.
    fn declared(&self, table: &str, kind: &str, plural: bool) -> Option<&str> {
        self.cref
            .get(table)?
            .get(kind)?
            .as_array()?
            .get(usize::from(plural))?
            .as_str()
    }

    fn option(&self, name: &str) -> bool {
        self.cref
            .get("options")
            .and_then(Value::as_array)
            .is_some_and(|o| o.iter().any(|v| v.as_str() == Some(name)))
    }

    /// The type name cleveref (or hyperref's `\autoref`) prints.
    fn name(&self, node: &Ref, info: Option<&LabelInfo>, plural: bool) -> String {
        let t = type_key(node, info);
        let theorem = t.strip_prefix("theorem:");
        if node.style == "auto" {
            return match theorem {
                Some("") => "Theorem".into(),
                Some(tname) => tname.into(),
                None => autoref_name(&t).map_or_else(|| pystr::capitalize(&t), str::to_string),
            };
        }
        let full = node.style == "full";
        // overrides: the exact type first, then the type it is named after (a
        // subsection is a "section")
        let lookup: Vec<String> = match theorem {
            Some(tname) => vec![pystr::lower(tname)],
            None => vec![t.clone(), cref_base(&t).to_string()],
        };
        let table = if full { "Crefname" } else { "crefname" };
        if let Some(name) = lookup.iter().find_map(|k| self.declared(table, k, plural)) {
            return name.into();
        }
        if full {
            if let Some(name) = lookup
                .iter()
                .find_map(|k| self.declared("crefname", k, plural))
            {
                return upper_first(name);
            }
        }
        let names: [String; 4] = match theorem {
            Some(tname) => {
                let base = if tname.is_empty() { "Theorem" } else { tname };
                let low = pystr::lower(base);
                let plural = format!("{low}s");
                [low, plural, base.into(), format!("{base}s")]
            }
            None => {
                let spelled = unabbreviated(&t).filter(|_| self.option("noabbrev"));
                match spelled.or_else(|| cref_names(cref_base(&t))) {
                    Some(n) => n.map(str::to_string),
                    None => {
                        let cap = pystr::capitalize(&t);
                        [t.clone(), format!("{t}s"), cap.clone(), format!("{cap}s")]
                    }
                }
            }
        };
        let name = &names[if full { 2 } else { 0 } + usize::from(plural)];
        if !full && (self.option("capitalise") || self.option("capitalize")) {
            return upper_first(name);
        }
        name.clone()
    }
}

/// The counter type a target is named by.
fn type_key(node: &Ref, info: Option<&LabelInfo>) -> String {
    if node.ref_kind == "page" {
        return "page".into();
    }
    let Some(info) = info else {
        return "?".into();
    };
    match info.ref_type.as_deref() {
        Some("theorem") => format!("theorem:{}", info.type_name.as_deref().unwrap_or("")),
        Some(t) if !t.is_empty() => t.into(),
        _ => info.kind.clone(),
    }
}

fn plain(text: &str) -> Element {
    crate::document::plain_run(text)
}

/// The number of one target as a field ("(3)" for an equation in parens).
fn number(bookmark: &str, kind: &str, parens: bool, p: &mut Element) {
    let runs = match kind {
        "page" => fields::pageref_field(bookmark, "0"),
        // \r inserts the paragraph's (list) number -- section numbers and the
        // auto-numbered list item that an \item\label{} sits on
        "section" | "listitem" => fields::ref_field(bookmark, "0", true),
        _ => fields::ref_field(bookmark, "0", false),
    };
    let parens = parens && kind == "equation";
    if parens {
        p.append(plain("("));
    }
    for r in runs {
        p.append(r);
    }
    if parens {
        p.append(plain(")"));
    }
}
