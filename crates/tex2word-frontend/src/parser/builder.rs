//! The LaTeX node -> IR builder (port of `_Builder` in `frontend/parser.py`).
//!
//! Python mutates some IR nodes after they were appended: a later `\label`
//! sets the label of the current target (`_labelable`), and `\footnotetext`
//! fills the content of an earlier `\footnotemark`. Rust values can't be
//! aliased that way, so those nodes carry a placeholder (a *slot*) that
//! [`Builder::resolve_slots`] replaces once parsing is done -- before anything
//! downstream reads the document, as in Python.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tex2word_bib::render::CitePunct;
use tex2word_ir::pystr;
use tex2word_ir::{
    AlgLine, Algorithm, Bibliography, Block, CSLItem, Cite, CodeBlock, Colored, Comment,
    ConversionReport, Dict, DocumentMeta, Emphasis, Endnote, Figure, FontSize, Footnote, Heading,
    Image, Index, IndexEntry, Inline, ItemList, LineBreak, Link, ListItem, Math, MathBlock,
    Paragraph, Quote, RawInline, RawPassthrough, Ref, SubFigure, Table, TableCell, TableOfContents,
    TableRow, Theorem, Value,
};
use tex2word_latexwalker::{ContextDb, LatexWalker, Node, NodeKind, ParsingState, Stop};

use super::frontmatter::is_front_matter;
use super::helpers::*;
use crate::colors::ColorTable;
use crate::siunitx;

super::helpers::lazy_re!(LINE_MARK_RE, r"\\(?:label|tag|nonumber|notag)\b");

static BUILDER_IDS: AtomicUsize = AtomicUsize::new(0);
const LABEL_SLOT: &str = "\u{0}t2w-label:";
const FOOT_SLOT: &str = "\u{0}t2w-foot:";

/// A block-level declaration scope (`\color{c}` / `{\bfseries}` unbraced).
enum Mark {
    Color(Option<String>),
    Emph(&'static str),
}

/// One `\includegraphics` panel of a figure: image, caption, label, numbered.
struct Panel {
    image: Option<Image>,
    caption: Option<Vec<Inline>>,
    label: Option<String>,
    numbered: bool,
}

/// The panels of the figure being collected.
struct Panels {
    list: Vec<Panel>,
    /// the panel the last `\caption` went to (a following `\label` is its)
    current: Option<usize>,
    /// `\caption`s of this figure, and how often the rest was counted
    captions: usize,
    seen: usize,
}

impl Panels {
    /// The caption's panel: the image right above it, or -- images in one
    /// table row, captions in the next -- the first image of that run still
    /// without a caption.
    fn caption(&mut self, cap: Vec<Inline>, numbered: bool) {
        let mut k = self.list.len();
        while k > 0 && self.list[k - 1].caption.is_none() && self.list[k - 1].image.is_some() {
            k -= 1;
        }
        let run = self.list.len() - k;
        let captions_after = run >= 2 && {
            // captions of the figure from this one on (this one included)
            self.seen += 1;
            (self.captions + 1).saturating_sub(self.seen) >= 2
        };
        let target = if captions_after {
            k
        } else if run > 0 {
            self.list.len() - 1
        } else {
            self.list.push(Panel {
                image: None,
                caption: None,
                label: None,
                numbered,
            });
            self.list.len() - 1
        };
        self.list[target].caption = Some(cap);
        self.list[target].numbered = numbered;
        self.current = Some(target);
    }
}

pub(crate) struct Builder {
    pub report: ConversionReport,
    pub meta: DocumentMeta,
    pub bib_files: Vec<String>,
    pub bib_style: String,
    /// an explicit \bibliographystyle was seen
    pub bibstyle_set: bool,
    pub thebib_items: Dict<CSLItem>,
    pub colors: ColorTable,
    /// glossaries/acronyms: label -> (short, long)
    pub acronyms: Dict<(String, String)>,
    /// plain glossary terms (\newglossaryentry): label -> name
    pub glossary: Dict<String>,
    acr_seen: HashSet<String>,
    /// \nocite{key} / \nocite{*}
    pub nocite_keys: Vec<String>,
    /// book/report class: \chapter is the top level
    pub book_mode: bool,
    /// amsart `\subjclass[X]` labels declared via `\@namedef{subjclassname@X}`
    pub subjclass_names: HashMap<String, String>,
    /// seen \appendix -> later sections use letters
    pub in_appendix: bool,
    /// \footnotemark slots awaiting their \footnotetext{...} content
    pending_footmarks: VecDeque<usize>,
    /// theorem-like environment name -> display title
    pub theorem_envs: HashMap<String, String>,
    /// \newtheorem*-defined names
    pub unnumbered_theorems: HashSet<String>,
    /// env name -> counter display title (shared counters resolve here)
    pub theorem_counters: HashMap<String, String>,
    /// user \newtcolorbox / \newmdenv callout environments -> Quote blocks
    pub box_envs: HashSet<String>,
    pub tcb_envs: Dict<TcbEnv>,
    pub tcb_styles: HashMap<String, String>,
    /// the walker context (for parsing option fragments such as a title)
    pub ctx: Option<Arc<ContextDb>>,
    /// True while parsing a graphic-less figure body (its \caption is the
    /// figure's, already collected -> suppress it there).
    in_figure_body: bool,
    /// env name -> (backgroundcolor, linecolor) names for coloured callouts
    pub box_styles: HashMap<String, (Option<String>, Option<String>)>,
    /// the current `\label` target (a label slot)
    labelable: Option<usize>,
    id: usize,
    labels: Vec<Option<String>>,
    /// extra \label -> the label its target already carries
    pub label_aliases: Dict<String>,
    footmarks: Vec<Option<Vec<Inline>>>,
    /// the document class (`article`, `letter`, `moderncv`, …)
    pub doc_class: String,
    /// (label, caption, numbered) of an lstlisting, for the next code block
    pending_listing: Option<(Option<String>, Option<Vec<Inline>>, bool)>,
    /// past \maketitle: a \thanks is a plain footnote
    title_done: bool,
    /// env -> division its counter resets in
    pub theorem_within: HashMap<String, String>,
    /// natbib punctuation and options (set from the preamble before the
    /// bibliography is resolved)
    pub cite_punct: CitePunct,
    /// subtable panel labels -> [overall table label, panel letter]
    pub sub_labels: Dict<Vec<String>>,
    /// numbered heading counters by level (index = level - 1)
    heading_counts: [i64; 6],
    /// a value `\setcounter{section}{n}` gave a level for the next heading
    heading_set: HashMap<i64, i64>,
    /// levels the current heading numbering instance overrides
    heading_override_depth: i64,
    /// algpseudocode/algorithmic `[noend]`: no "end if" lines
    pub alg_noend: bool,
    /// algorithm2e numbers its lines (`[linesnumbered]`, `\LinesNumbered`)
    pub alg2e_numbered: bool,
    /// the document's siunitx number format (`\sisetup`)
    pub si: siunitx::Options,
    /// front matter: elsarticle \fnref labels -> marks
    pub(crate) fn_marks: Dict<String>,
    /// front matter: ICML affiliation keys, in author order
    pub(crate) icml_keys: Vec<String>,
    pub(crate) letter_from: Option<Vec<Inline>>,
    pub(crate) letter_signature: Option<Vec<Inline>>,
}

impl Builder {
    pub fn new(report: ConversionReport) -> Self {
        Builder {
            report,
            meta: DocumentMeta::default(),
            bib_files: Vec::new(),
            bib_style: "plain".into(),
            bibstyle_set: false,
            thebib_items: Dict::new(),
            colors: ColorTable::new(),
            acronyms: Dict::new(),
            glossary: Dict::new(),
            acr_seen: HashSet::new(),
            nocite_keys: Vec::new(),
            book_mode: false,
            in_appendix: false,
            pending_footmarks: VecDeque::new(),
            theorem_envs: THEOREM_ENVS
                .iter()
                .map(|&(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            unnumbered_theorems: HashSet::new(),
            theorem_counters: HashMap::new(),
            box_envs: HashSet::new(),
            tcb_envs: Dict::new(),
            tcb_styles: HashMap::new(),
            ctx: None,
            in_figure_body: false,
            box_styles: HashMap::new(),
            labelable: None,
            id: BUILDER_IDS.fetch_add(1, Ordering::Relaxed),
            labels: Vec::new(),
            label_aliases: Dict::new(),
            subjclass_names: HashMap::new(),
            footmarks: Vec::new(),
            doc_class: "article".into(),
            pending_listing: None,
            title_done: false,
            theorem_within: HashMap::new(),
            cite_punct: CitePunct::default(),
            sub_labels: Dict::new(),
            heading_counts: [0; 6],
            heading_set: HashMap::new(),
            heading_override_depth: 0,
            alg_noend: false,
            alg2e_numbered: false,
            si: siunitx::Options::new(),
            fn_marks: Dict::new(),
            icml_keys: Vec::new(),
            letter_from: None,
            letter_signature: None,
        }
    }

    // -- slots ------------------------------------------------------------ //

    /// Make a new label target (Python's `self._labelable = node`); returns
    /// the placeholder to store in the node's `label` field.
    fn label_target(&mut self, initial: Option<String>) -> Option<String> {
        let n = self.labels.len();
        self.labels.push(initial);
        self.labelable = Some(n);
        Some(format!("{LABEL_SLOT}{}:{n}", self.id))
    }

    /// Attach `\label{label}` to the current target (`_set_label`).
    ///
    /// A target keeps its first label; any further one (`\label{a}\label{b}`,
    /// or a stray `\label` after `\end{figure}`) becomes an alias, so `\ref`
    /// to either resolves to the same number, as in LaTeX.
    pub(crate) fn set_label(&mut self, label: &str) {
        let Some(n) = self.labelable else {
            return;
        };
        if label.is_empty() {
            return;
        }
        match self.labels[n].clone() {
            None => self.labels[n] = Some(label.to_string()),
            Some(cur) if cur != label => {
                self.label_aliases.set_default(label, cur);
            }
            Some(_) => {}
        }
    }

    /// A footnote; lists, quotes, tables or paragraph breaks inside it make it
    /// a block note (inline parsing would drop the environments) (`_note`).
    pub(crate) fn note(&mut self, nodes: &[Node]) -> Footnote {
        if !has_block_content(nodes) {
            return Footnote {
                inlines: self.inlines(nodes),
                blocks: Vec::new(),
            };
        }
        let saved = self.labelable;
        let blocks = self.blocks(nodes);
        self.labelable = saved;
        Footnote {
            inlines: Vec::new(),
            blocks,
        }
    }

    /// amsart `\subjclass[scheme]{codes}` -> "<label>: codes" (`_subjclass`).
    ///
    /// The label comes from `\@namedef{subjclassname@scheme}{...}` when the
    /// document declares one, else amsart's default for a year scheme.
    pub(crate) fn subjclass(&mut self, node: &Node) -> Paragraph {
        let mut scheme = String::new();
        for a in argnlist(node).iter().flatten() {
            if is_bracket_group(a) {
                scheme = pystr::strip(&chars_of(a.nodelist().unwrap_or(&[]))).to_string();
            }
        }
        let label = match self.subjclass_names.get(&scheme) {
            Some(l) => l.clone(),
            None if scheme == "JEL" => "JEL classification".to_string(),
            None if !scheme.is_empty() && scheme.chars().all(pystr::is_digit) => {
                format!("{scheme} Mathematics Subject Classification")
            }
            None => "Mathematics Subject Classification".to_string(),
        };
        let groups = brace_groups(node);
        let codes = match groups.last() {
            Some(g) => self.inlines(g),
            None => Vec::new(),
        };
        let mut inlines = vec![Inline::Emphasis(Emphasis {
            inlines: vec![Inline::text(format!("{label}: "))],
            kind: "bold".into(),
        })];
        inlines.extend(codes);
        Paragraph {
            inlines,
            ..Default::default()
        }
    }

    fn slot_index(&self, s: &str, prefix: &str) -> Option<usize> {
        let rest = s.strip_prefix(prefix)?;
        let (id, n) = rest.split_once(':')?;
        (id.parse::<usize>().ok()? == self.id).then(|| n.parse().ok())?
    }

    fn footmark_slot(&self, f: &Footnote) -> Option<usize> {
        match f.inlines.as_slice() {
            [Inline::RawInline(r)] => self.slot_index(&r.latex, FOOT_SLOT),
            _ => None,
        }
    }

    /// The content a `\footnotemark` slot holds so far.
    fn footmark_content(&self, first: &Inline) -> Option<Vec<Inline>> {
        let Inline::RawInline(r) = first else {
            return None;
        };
        let n = self.slot_index(&r.latex, FOOT_SLOT)?;
        Some(self.footmarks[n].clone().unwrap_or_default())
    }

    fn resolve_label(&self, label: &mut Option<String>) {
        if let Some(n) = label
            .as_deref()
            .and_then(|l| self.slot_index(l, LABEL_SLOT))
        {
            *label = self.labels[n].clone();
        }
    }

    /// Replace this builder's slots in a document's blocks and metadata.
    pub fn resolve_slots(&self, blocks: &mut [Block], meta: &mut DocumentMeta) {
        self.resolve_blocks(blocks);
        let opt = |b: &Self, x: &mut Option<Vec<Inline>>| {
            if let Some(v) = x {
                b.resolve_inlines(v);
            }
        };
        opt(self, &mut meta.title);
        opt(self, &mut meta.date);
        opt(self, &mut meta.keywords);
        opt(self, &mut meta.subtitle);
        for a in meta
            .authors
            .iter_mut()
            .chain(meta.affiliations.iter_mut())
            .chain(meta.front_notes.iter_mut())
        {
            self.resolve_inlines(a);
        }
        if let Some(a) = &mut meta.abstract_ {
            self.resolve_blocks(a);
        }
    }

    pub fn resolve_inlines(&self, inlines: &mut [Inline]) {
        for node in inlines.iter_mut() {
            if let Inline::Footnote(f) = node {
                if let Some(n) = self.footmark_slot(f) {
                    f.inlines = self.footmarks[n].clone().unwrap_or_default();
                }
            }
            if let Inline::Footnote(f) = node {
                self.resolve_blocks(&mut f.blocks);
            }
            if let Some(children) = node.inlines_mut() {
                self.resolve_inlines(children);
            }
        }
    }

    fn resolve_opt_inlines(&self, x: &mut Option<Vec<Inline>>) {
        if let Some(v) = x {
            self.resolve_inlines(v);
        }
    }

    pub fn resolve_blocks(&self, blocks: &mut [Block]) {
        for b in blocks.iter_mut() {
            match b {
                Block::Heading(h) => {
                    self.resolve_label(&mut h.label);
                    self.resolve_inlines(&mut h.inlines);
                }
                Block::Paragraph(p) => self.resolve_inlines(&mut p.inlines),
                Block::MathBlock(m) => self.resolve_label(&mut m.label),
                Block::ItemList(l) => {
                    for item in l.items.iter_mut() {
                        self.resolve_label(&mut item.label);
                        self.resolve_opt_inlines(&mut item.term);
                        self.resolve_blocks(&mut item.blocks);
                    }
                }
                Block::Table(t) => {
                    self.resolve_label(&mut t.label);
                    self.resolve_opt_inlines(&mut t.caption);
                    self.resolve_opt_inlines(&mut t.subcaption);
                    for row in t.rows.iter_mut() {
                        for cell in row.cells.iter_mut() {
                            self.resolve_blocks(&mut cell.blocks);
                        }
                    }
                }
                Block::Figure(f) => {
                    self.resolve_label(&mut f.label);
                    self.resolve_opt_inlines(&mut f.caption);
                    for s in f.subfigures.iter_mut() {
                        self.resolve_label(&mut s.label);
                        self.resolve_opt_inlines(&mut s.caption);
                    }
                    self.resolve_blocks(&mut f.blocks);
                }
                Block::Quote(q) => {
                    self.resolve_opt_inlines(&mut q.title);
                    self.resolve_blocks(&mut q.blocks);
                }
                Block::Theorem(t) => {
                    self.resolve_label(&mut t.label);
                    self.resolve_opt_inlines(&mut t.title);
                    self.resolve_blocks(&mut t.blocks);
                }
                Block::CodeBlock(c) => {
                    self.resolve_label(&mut c.label);
                    self.resolve_opt_inlines(&mut c.caption);
                }
                Block::Algorithm(a) => {
                    self.resolve_label(&mut a.label);
                    self.resolve_opt_inlines(&mut a.caption);
                    for line in a.lines.iter_mut() {
                        self.resolve_inlines(&mut line.inlines);
                    }
                }
                _ => {}
            }
        }
    }

    // -- inline ----------------------------------------------------------- //

    pub fn inlines(&mut self, nodes: &[Node]) -> Vec<Inline> {
        let out = self.scoped_inlines(nodes);
        clean_inlines(out, false)
    }

    /// Build inlines, honouring `\color` (and font-size/emphasis
    /// declarations) as a scope switch over the following siblings.
    fn scoped_inlines(&mut self, nodes: &[Node]) -> Vec<Inline> {
        let mut out = Vec::new();
        for (i, node) in nodes.iter().enumerate() {
            if let Some(name) = node.macroname() {
                if name == "color" || name == "normalcolor" {
                    let rest = self.scoped_inlines(&nodes[i + 1..]);
                    let fg = if name == "color" {
                        self.color_of(node)
                    } else {
                        None
                    };
                    match fg.filter(|f| !f.is_empty()) {
                        Some(fg) => out.push(Inline::Colored(Colored {
                            inlines: rest,
                            fg: Some(fg),
                            bg: None,
                        })),
                        // unresolved colour or \normalcolor reset -- untinted
                        None => out.extend(rest),
                    }
                    return out;
                }
                if let Some(hp) = font_size_hp(name) {
                    let rest = self.scoped_inlines(&nodes[i + 1..]);
                    if hp == 20 {
                        out.extend(rest); // \normalsize -- no span needed
                    } else {
                        out.push(Inline::FontSize(FontSize {
                            inlines: rest,
                            half_points: hp,
                        }));
                    }
                    return out;
                }
                if let Some(kind) = emphasis_decl(name) {
                    let rest = self.scoped_inlines(&nodes[i + 1..]); // {\bfseries ...}
                    out.push(Inline::Emphasis(Emphasis {
                        inlines: rest,
                        kind: kind.into(),
                    }));
                    return out;
                }
            }
            self.inline_node(node, &mut out);
        }
        out
    }

    /// Resolve the colour of a `\color`/`\textcolor`-style macro argument.
    fn color_of(&self, node: &Node) -> Option<String> {
        let mut model: Option<String> = None;
        let mut color: Option<String> = None;
        for a in argnlist(node).iter().flatten() {
            if is_bracket_group(a) {
                model = Some(chars_of(a.nodelist().unwrap_or(&[])));
            } else if color.is_none() {
                color = Some(match a.nodelist() {
                    Some(list) if a.is_group() => chars_of(list),
                    _ => chars_of(std::slice::from_ref(a)),
                });
            }
        }
        let color = color.filter(|c| !c.is_empty())?;
        self.colors
            .resolve(&color, model.as_deref().filter(|m| !m.is_empty()))
    }

    fn inline_node(&mut self, node: &Node, out: &mut Vec<Inline>) {
        match &node.kind {
            NodeKind::Chars { chars } => {
                let text = normalize_ws(chars);
                if !text.is_empty() {
                    out.push(Inline::text(text));
                }
            }
            NodeKind::Comment { .. } => {}
            NodeKind::Math { displaytype, .. } => {
                let latex = strip_math_delims(node.latex_verbatim(), "math");
                let marker = if displaytype == "inline" {
                    script_marker(&latex)
                } else {
                    None
                };
                if let Some((kind, text)) = marker {
                    // $^{*1}$ / $^\dagger$ / 1$^{st}$: a base-less script is a
                    // text marker, not math
                    if kind == "plain" {
                        out.push(Inline::text(text));
                    } else {
                        out.push(Inline::Emphasis(Emphasis {
                            inlines: vec![Inline::text(text)],
                            kind: kind.into(),
                        }));
                    }
                    return;
                }
                out.push(Inline::Math(Math { latex }));
            }
            NodeKind::Group { nodelist, .. } => {
                let inner = self.scoped_inlines(nodelist); // contain \color scope
                out.extend(inner);
            }
            NodeKind::Specials { specials_chars, .. } => inline_special(specials_chars, out),
            NodeKind::Macro { .. } => self.inline_macro(node, out),
            NodeKind::Environment { .. } => self.inline_env(node, out),
        }
    }

    /// An environment inside a macro argument (a caption, a heading, \fbox,
    /// \textbf, ...). Word cannot put a table inside a run, so a tabular keeps
    /// its text: rows on separate lines, cells separated by spaces. Any other
    /// environment contributes its content.
    fn inline_env(&mut self, node: &Node, out: &mut Vec<Inline>) {
        let name = node.environmentname().unwrap_or("");
        let base = name.trim_end_matches('*');
        if is_tabular_env(base) {
            let Block::Table(table) = self.tabular(node) else {
                return;
            };
            for (ri, row) in table.rows.iter().enumerate() {
                if ri > 0 {
                    out.push(Inline::LineBreak(LineBreak {}));
                }
                for (ci, cell) in row.cells.iter().enumerate() {
                    if ci > 0 {
                        out.push(Inline::text("  "));
                    }
                    for b in &cell.blocks {
                        if let Block::Paragraph(p) = b {
                            out.extend(p.inlines.iter().cloned());
                        }
                    }
                }
            }
            return;
        }
        if OPAQUE_ENVS.contains(&base) || is_dropped_env(base) {
            return;
        }
        let inner = self.scoped_inlines(node.nodelist().unwrap_or(&[]));
        out.extend(inner);
    }

    fn inline_macro(&mut self, node: &Node, out: &mut Vec<Inline>) {
        let name = node.macroname().unwrap_or("");
        if self.front_inline(node, out) {
            return;
        }
        if is_font_reset(name) {
            // \textrm/\textnormal/... -> upright passthrough
            let inner = self.inlines(&group_nodes(node));
            out.extend(inner);
            return;
        }
        if let Some(kind) = emphasis_kind(name) {
            let inner = self.inlines(&group_nodes(node));
            out.push(Inline::Emphasis(Emphasis {
                inlines: inner,
                kind: kind.into(),
            }));
            return;
        }
        if matches!(name, "textcolor" | "colorbox" | "fcolorbox") {
            self.inline_color(node, name, out);
            return;
        }
        if name == "\\" || name == "newline" {
            out.push(Inline::LineBreak(LineBreak {}));
            return;
        }
        if name == "verb" {
            if let Some(text) = node.nodeargd().and_then(|a| a.verbatim_text.clone()) {
                out.push(typewriter(text));
                return;
            }
        }
        if name == "lstinline" || name == "mintinline" {
            // brace form -> typewriter text (\mintinline{lang}{code}: last group)
            let groups = brace_groups(node);
            if let Some(last) = groups.last() {
                out.push(typewriter(chars_of(last)));
            }
            return;
        }
        if name == "crefrange" || name == "Crefrange" {
            // \crefrange{a}{b} -> "secs. 1 to 3"
            let groups = brace_groups(node);
            let kind = ref_kind(name).unwrap();
            let style = ref_style(name);
            if groups.len() >= 2 {
                out.push(Inline::Ref(Ref {
                    key: pystr::strip(&chars_of(groups[0])).into(),
                    ref_kind: kind.into(),
                    style: style.into(),
                    more: vec![pystr::strip(&chars_of(groups[1])).into()],
                    is_range: true,
                    ..Default::default()
                }));
            } else if let Some(last) = groups.last() {
                out.push(make_ref(pystr::strip(&chars_of(last)), kind, style));
            }
            return;
        }
        if let Some(kind) = ref_kind(name) {
            let style = ref_style(name);
            let chars = chars_of(&group_nodes(node));
            let keys: Vec<&str> = chars
                .split(',')
                .map(pystr::strip)
                .filter(|k| !k.is_empty())
                .collect();
            if is_ref_list(name) && !keys.is_empty() {
                // one reference to several labels: the back-end writes
                // cleveref's grouped form ("sections 1 and 2 and fig. 3")
                out.push(Inline::Ref(Ref {
                    key: keys[0].into(),
                    ref_kind: kind.into(),
                    style: style.into(),
                    more: keys[1..].iter().map(|k| k.to_string()).collect(),
                    ..Default::default()
                }));
                return;
            }
            for (idx, key) in keys.iter().enumerate() {
                if idx > 0 {
                    // cleveref joins multi-labels with ", " / " and "
                    out.push(Inline::text(if idx == keys.len() - 1 {
                        " and "
                    } else {
                        ", "
                    }));
                }
                // only the first reference carries the cleveref type prefix
                out.push(make_ref(key, kind, if idx == 0 { style } else { "plain" }));
            }
            if keys.is_empty() {
                out.push(make_ref("", kind, style));
            }
            return;
        }
        if let Some(mode) = cite_mode(name) {
            let key = chars_of(&group_nodes(node));
            let keys: Vec<String> = key
                .split(',')
                .map(pystr::strip)
                .filter(|k| !k.is_empty())
                .map(str::to_string)
                .collect();
            let (prefix, suffix) = self.cite_locators(node);
            // natbib: \cite is textual only when it has no optional argument
            let noted = argnlist(node)
                .iter()
                .flatten()
                .any(|a| matches!(group_parts(a), Some((_, d)) if d.0 == "[" && d.1 == "]"));
            out.push(Inline::Cite(Cite {
                keys,
                mode: mode.into(),
                prefix,
                suffix,
                rendered: None,
                bare: name == "cite" && !noted,
                full: has_star(node),
            }));
            return;
        }
        if name == "label" {
            self.set_label(&chars_of(&group_nodes(node)));
            return;
        }
        if self.in_figure_body && (name == "caption" || name == "captionof") {
            return; // the enclosing figure's caption, collected separately
        }
        if name == "href" || name == "url" {
            self.inline_link(node, out);
            return;
        }
        if name == "path" || name == "nolinkurl" {
            // url-style path, not a link: monospace
            let text: String = brace_groups(node)
                .last()
                .map(|g| g.iter().map(Node::latex_verbatim).collect())
                .unwrap_or_default();
            if !text.is_empty() {
                out.push(Inline::Emphasis(Emphasis {
                    inlines: vec![Inline::text(text)],
                    kind: "typewriter".into(),
                }));
            }
            return;
        }
        if name == "hyperref" {
            // \hyperref[label]{text} -> internal link to label
            let opt = optional_group(node);
            let groups = brace_groups(node);
            let text = match groups.last() {
                Some(g) => self.inlines(g),
                None => Vec::new(),
            };
            match opt {
                Some(opt) => {
                    let anchor = pystr::strip(&chars_of(opt)).to_string();
                    let inlines = if text.is_empty() {
                        vec![Inline::text(anchor.clone())]
                    } else {
                        text
                    };
                    out.push(Inline::Link(Link {
                        inlines,
                        url: String::new(),
                        anchor: Some(anchor),
                    }));
                }
                None => out.extend(text), // \hyperref{url}{cat}{name}{text}
            }
            return;
        }
        if matches!(
            name,
            "footnote" | "thanks" | "marginpar" | "sidenote" | "marginnote"
        ) {
            // \thanks (title/author note), \marginpar/\sidenote (margin asides)
            // all degrade to a Word footnote -- the closest aside Word offers.
            let note = self.note(&group_nodes(node));
            out.push(Inline::Footnote(note));
            return;
        }
        if name == "footnotemark" {
            // split footnote: a mark here, its text supplied by \footnotetext
            let n = self.footmarks.len();
            self.footmarks.push(None);
            self.pending_footmarks.push_back(n);
            out.push(Inline::Footnote(Footnote {
                inlines: vec![Inline::RawInline(RawInline {
                    latex: format!("{FOOT_SLOT}{}:{n}", self.id),
                    reason: String::new(),
                })],
                ..Default::default()
            }));
            return;
        }
        if name == "footnotetext" {
            // fill the oldest pending \footnotemark; if none, emit inline
            let content = self.inlines(&group_nodes(node));
            match self.pending_footmarks.pop_front() {
                Some(n) => self.footmarks[n] = Some(content),
                None => out.push(Inline::Footnote(Footnote {
                    inlines: content,
                    ..Default::default()
                })),
            }
            return;
        }
        if matches!(
            name,
            "enquote" | "textquote" | "foreignquote" | "hyphenquote"
        ) {
            // csquotes inline quotes -> curly quotes around the quoted group
            let inner = self.inlines(&group_nodes(node));
            let (lq, rq) = if has_star(node) {
                ("‘", "’")
            } else {
                ("“", "”")
            };
            out.push(Inline::text(lq));
            out.extend(inner);
            out.push(Inline::text(rq));
            return;
        }
        if name == "endnote" {
            let inner = self.inlines(&group_nodes(node));
            out.push(Inline::Endnote(Endnote { inlines: inner }));
            return;
        }
        if name == "theendnotes" {
            return; // endnotes render natively at the doc end
        }
        if name == "index" {
            // -> a hidden Word XE index-entry field
            let term = pystr::strip(&chars_of(&group_nodes(node))).replace('"', "'");
            if !term.is_empty() {
                out.push(Inline::IndexEntry(IndexEntry { term }));
            }
            return;
        }
        if matches!(name, "todo" | "comment" | "note") {
            // review annotations -> Word comment
            let text = pystr::strip(&chars_of(&group_nodes(node))).to_string();
            if !text.is_empty() {
                out.push(Inline::Comment(Comment {
                    text,
                    author: String::new(),
                }));
            }
            return;
        }
        if name == "nicefrac" || name == "sfrac" {
            let groups = brace_groups(node);
            if groups.len() >= 2 {
                out.push(Inline::text(chars_of(groups[0])));
                out.push(Inline::text("/"));
                out.push(Inline::text(chars_of(groups[1])));
            }
            return;
        }
        if name == "si" || name == "unit" {
            out.push(Inline::text(siunitx::units_to_text(&group_nodes(node))));
            return;
        }
        if name == "SI" || name == "qty" {
            let groups = brace_groups(node);
            let num = groups
                .first()
                .map_or(String::new(), |g| self.num_text(&chars_of(g), node));
            let unit = groups
                .get(1)
                .map_or(String::new(), |g| siunitx::units_to_text(g));
            let text = format!("{num}{}{unit}", siunitx::THIN);
            out.push(Inline::text(pystr::strip(&text)));
            return;
        }
        if name == "num" {
            let text = self.num_text(&chars_of(&group_nodes(node)), node);
            out.push(Inline::text(text));
            return;
        }
        if name == "ang" {
            out.push(Inline::text(siunitx::ang_to_text(&chars_of(&group_nodes(
                node,
            )))));
            return;
        }
        if matches!(name, "numrange" | "SIrange" | "qtyrange") {
            // a to b [unit]
            let groups = brace_groups(node);
            if groups.len() >= 2 {
                let a = self.num_text(&chars_of(groups[0]), node);
                let b = self.num_text(&chars_of(groups[1]), node);
                let unit = groups
                    .get(2)
                    .map_or(String::new(), |g| siunitx::units_to_text(g));
                let tail = if unit.is_empty() {
                    String::new()
                } else {
                    format!("{}{unit}", siunitx::THIN)
                };
                out.push(Inline::text(format!("{a} to {b}{tail}")));
            }
            return;
        }
        if matches!(name, "numlist" | "SIlist" | "qtylist") {
            // a, b and c [unit]
            let groups = brace_groups(node);
            if let Some(first) = groups.first() {
                let items: Vec<String> = chars_of(first)
                    .split(';')
                    .filter(|x| !pystr::strip(x).is_empty())
                    .map(|x| self.num_text(pystr::strip(x), node))
                    .collect();
                let unit = groups
                    .get(1)
                    .map_or(String::new(), |g| siunitx::units_to_text(g));
                let tail = if unit.is_empty() {
                    String::new()
                } else {
                    format!("{}{unit}", siunitx::THIN)
                };
                out.push(Inline::text(format!("{}{tail}", join_and(&items))));
            }
            return;
        }
        if name == "includegraphics" {
            out.push(Inline::Image(make_image(node))); // an inline image (icon/logo)
            return;
        }
        if is_drop_macro(name) {
            return; // phantom/rule: reserve space, print nothing
        }
        if name == "IEEEPARstart" {
            // \IEEEPARstart{T}{he} -> "The" (IEEE drop cap)
            for g in brace_groups(node) {
                let inner = self.inlines(g);
                out.extend(inner);
            }
            return;
        }
        if matches!(
            name,
            "section" | "subsection" | "subsubsection" | "paragraph" | "subparagraph"
        ) {
            // a heading where only inline content can go (a \parbox, a box
            // title, a note): LaTeX prints its title there, in bold
            let title = self.inlines(&group_nodes(node));
            if !title.is_empty() {
                out.push(Inline::Emphasis(Emphasis {
                    inlines: title,
                    kind: "bold".into(),
                }));
                out.push(Inline::text(" "));
            }
            return;
        }
        if name == "ensuremath" {
            out.push(Inline::Math(Math {
                latex: latex_of(&group_nodes(node)),
            }));
            return;
        }
        if name == "texorpdfstring" {
            // \texorpdfstring{TeX}{PDF} -> the TeX form
            if let Some(first) = brace_groups(node).first() {
                let inner = self.inlines(first);
                out.extend(inner);
            }
            return;
        }
        if is_transparent_box(name) || is_author_block(name) {
            if let Some(last) = brace_groups(node).last() {
                let inner = self.inlines(last);
                out.extend(inner);
            }
            return;
        }
        if matches!(name, "inst" | "IEEEauthorrefmark" | "tnote") {
            // markers -> superscript
            let inner = self.inlines(&group_nodes(node));
            out.push(Inline::Emphasis(Emphasis {
                inlines: inner,
                kind: "superscript".into(),
            }));
            return;
        }
        if matches!(name, "newacronym" | "newglossaryentry" | "acro" | "acrodef") {
            return; // definitions are collected separately
        }
        let lower = pystr::lower(name);
        if let Some(tname) = ac_to_gls(&lower) {
            // acronym package: \ac/\acs/\acl/\acf/...
            let label = pystr::strip(&chars_of(&group_nodes(node))).to_string();
            let tname = if starts_upper(name) {
                upper_first(tname)
            } else {
                tname.to_string()
            };
            let text = self.acronym_text(&tname, &label);
            out.push(Inline::text(text));
            return;
        }
        if is_gls_macro(&lower) {
            let label = pystr::strip(&chars_of(&group_nodes(node))).to_string();
            let text = self.acronym_text(name, &label);
            out.push(Inline::text(text));
            return;
        }
        if name == "ding" {
            out.push(Inline::text(ding_char(&chars_of(&group_nodes(node)))));
            return;
        }
        if matches!(name, "shortstack" | "stackanchor" | "Shortstack") {
            // stacked lines -> the content with \\ kept as line breaks
            let inner = self.inlines(&group_nodes(node));
            out.extend(inner);
            return;
        }
        if name == "today" {
            out.push(Inline::text(today_text()));
            return;
        }
        if let Some(sym) = TEXT_SYMBOLS.get(name) {
            out.push(Inline::text(*sym));
            return;
        }
        if is_ignore_macro(name) {
            return;
        }
        if accent_char(name).is_some() {
            // render the base: \"{\i} has a macro (dotless i) as its base
            let rendered = self.inlines(&group_nodes(node));
            let base = flat_text(&rendered);
            out.push(Inline::text(apply_text_accent(name, &base)));
            return;
        }
        if matches!(
            name,
            "MakeUppercase"
                | "MakeLowercase"
                | "uppercase"
                | "lowercase"
                | "MakeTextUppercase"
                | "MakeTextLowercase"
        ) {
            let mut inner = self.inlines(&group_nodes(node));
            change_case(&mut inner, name.contains("pper"));
            out.extend(inner);
            return;
        }
        // graceful degradation
        self.report.warn(
            &format!("\\{name}"),
            format!("unsupported inline macro \\{name}"),
        );
        out.push(Inline::RawInline(RawInline {
            latex: node.latex_verbatim().to_string(),
            reason: format!("unsupported macro \\{name}"),
        }));
    }

    /// A number as siunitx prints it, honouring the command's own options.
    fn num_text(&self, s: &str, node: &Node) -> String {
        let options = optional_group(node)
            .filter(|o| !o.is_empty())
            .map(|o| siunitx::parse_keyvals(&chars_of(o)));
        siunitx::num_to_text(s, &self.si, options.as_ref())
    }

    /// Expand a glossaries/acronym reference (\gls/\acrshort/…) to text.
    fn acronym_text(&mut self, name: &str, label: &str) -> String {
        let Some((short, long)) = self.acronyms.get(label).cloned() else {
            // a plain \newglossaryentry term: \gls/\glspl print its name
            if let Some(term) = self.glossary.get(label) {
                let low = pystr::lower(name);
                let mut text = format!("{term}{}", if low.ends_with("pl") { "s" } else { "" });
                if starts_upper(name) && !text.is_empty() {
                    text = upper_first(&text);
                }
                return text;
            }
            return label.to_string(); // undefined acronym -> emit the key
        };
        let low = pystr::lower(name);
        let plural = low.ends_with("pl");
        let key = if plural {
            &low[..low.len() - 2]
        } else {
            low.as_str()
        };
        let s = format!("{short}{}", if plural { "s" } else { "" });
        let lg = format!("{long}{}", if plural { "s" } else { "" });
        let full = format!("{lg} ({s})");
        let mut text = match key {
            "gls" => {
                let t = if self.acr_seen.contains(label) {
                    s
                } else {
                    full
                };
                self.acr_seen.insert(label.to_string());
                t
            }
            "acrshort" | "glsentryshort" => s,
            "acrlong" | "glsentrylong" => lg,
            "acrfull" => full,
            _ => s,
        };
        if starts_upper(name) && !text.is_empty() {
            // \Gls/\Acrlong/... capitalise
            text = upper_first(&text);
        }
        text
    }

    /// \printglossaries/\printacronyms -> a description list of the entries.
    fn glossary_list(&self) -> Option<Block> {
        let mut items = Vec::new();
        let item = |term: &str, body: &str| ListItem {
            blocks: vec![Block::Paragraph(Paragraph {
                inlines: vec![Inline::text(body)],
                align: None,
            })],
            term: Some(vec![Inline::text(term)]),
            label: None,
        };
        for (short, long) in self.acronyms.values() {
            items.push(item(short, long));
        }
        for (key, name) in self.glossary.iter() {
            items.push(item(key, name));
        }
        if items.is_empty() {
            return None;
        }
        Some(Block::ItemList(ItemList {
            ordered: false,
            items,
            description: true,
            ..Default::default()
        }))
    }

    fn inline_color(&mut self, node: &Node, name: &str, out: &mut Vec<Inline>) {
        let mut model: Option<String> = None;
        let mut groups: Vec<&[Node]> = Vec::new();
        for a in argnlist(node).iter().flatten() {
            if is_bracket_group(a) {
                model = Some(chars_of(a.nodelist().unwrap_or(&[])));
            } else if let Some((list, _)) = group_parts(a) {
                groups.push(list);
            }
        }
        let Some(last) = groups.last() else {
            return;
        };
        let inner = self.inlines(last); // last mandatory group is the content
                                        // \textcolor{C}{t} / \colorbox{C}{t} -> groups[0]; \fcolorbox{frame}{C}{t}
                                        // -> groups[-2] (the background colour)
        let color_group = if groups.len() >= 2 {
            Some(groups[groups.len() - 2])
        } else {
            None
        };
        let hexval = match color_group {
            Some(g) if !g.is_empty() => self
                .colors
                .resolve(&chars_of(g), model.as_deref().filter(|m| !m.is_empty())),
            _ => None,
        };
        match hexval {
            None => out.extend(inner),
            Some(h) if name == "textcolor" => out.push(Inline::Colored(Colored {
                inlines: inner,
                fg: Some(h),
                bg: None,
            })),
            Some(h) => out.push(Inline::Colored(Colored {
                inlines: inner,
                fg: None,
                bg: Some(h),
            })),
        }
    }

    fn inline_link(&mut self, node: &Node, out: &mut Vec<Inline>) {
        let groups: Vec<&[Node]> = argnlist(node)
            .iter()
            .flatten()
            .filter_map(group_parts)
            .map(|(n, _)| n)
            .collect();
        if node.macroname() == Some("url") && !groups.is_empty() {
            let url = url_text(groups[0]);
            out.push(Inline::Link(Link {
                inlines: vec![Inline::text(url.clone())],
                url,
                anchor: None,
            }));
        } else if groups.len() >= 2 {
            let url = url_text(groups[0]);
            let inner = self.inlines(groups[1]);
            out.push(Inline::Link(Link {
                inlines: inner,
                url,
                anchor: None,
            }));
        } else if let Some(g) = groups.first() {
            let url = url_text(g);
            out.push(Inline::Link(Link {
                inlines: vec![Inline::text(url.clone())],
                url,
                anchor: None,
            }));
        }
    }

    // -- blocks ----------------------------------------------------------- //

    pub fn blocks(&mut self, nodes: &[Node]) -> Vec<Block> {
        let mut out: Vec<Block> = Vec::new();
        let mut inline_buf: Vec<Inline> = Vec::new();
        // block-level declaration scopes: (index into inline_buf, scope)
        let mut scope_marks: Vec<(usize, Mark)> = Vec::new();

        for node in nodes {
            let macroname = node.macroname();
            match &node.kind {
                NodeKind::Chars { chars } => {
                    // split on blank lines (paragraph breaks)
                    for (idx, part) in chars.split("\n\n").enumerate() {
                        if idx > 0 {
                            flush(&mut inline_buf, &mut scope_marks, &mut out);
                        }
                        let text = normalize_ws(part);
                        if !text.is_empty() {
                            inline_buf.push(Inline::text(text));
                        }
                    }
                    continue;
                }
                NodeKind::Comment { .. } => continue,
                NodeKind::Math { .. } if is_display(node) => {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    let b = self.math_block(node.latex_verbatim(), "displaymath", false);
                    out.push(b);
                    continue;
                }
                NodeKind::Environment { .. } => {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    self.environment(node, &mut out);
                    continue;
                }
                // a bare {...} group wrapping a block environment -> descend
                NodeKind::Group { nodelist, .. }
                    if nodelist
                        .iter()
                        .any(|n| n.is_environment() || is_bib_block_macro(n)) =>
                {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    let inner = self.blocks(nodelist);
                    out.extend(inner);
                    continue;
                }
                _ => {}
            }
            if let Some(name) = macroname {
                if name == "label" {
                    self.set_label(&chars_of(&group_nodes(node)));
                    continue;
                }
                if name == "appendix" || name == "beginappendix" {
                    self.in_appendix = true;
                    continue;
                }
                if matches!(name, "setcounter" | "addtocounter") && self.heading_counter(node) {
                    continue;
                }
                if section_level(name.trim_end_matches('*'), false).is_some() {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    self.heading(node, &mut out);
                    continue;
                }
                if let Some(kind) = toc_kind(name) {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    out.push(Block::TableOfContents(TableOfContents {
                        kind: kind.into(),
                    }));
                    continue;
                }
                if is_front_matter(name) {
                    if let Some(fm) = self.front_matter(node) {
                        if !fm.is_empty() {
                            flush(&mut inline_buf, &mut scope_marks, &mut out);
                            out.extend(fm);
                        }
                        continue;
                    }
                }
                if matches!(
                    name,
                    "title"
                        | "date"
                        | "IEEEkeywords"
                        | "markboth"
                        | "markright"
                        | "runninghead"
                        | "shorttitle"
                ) {
                    self.meta_macro(node);
                    continue;
                }
                if name == "thanks"
                    && self.meta.title.as_ref().is_some_and(|t| !t.is_empty())
                    && !self.title_done
                {
                    // amsart-style \thanks between \author and \maketitle: a
                    // first-page note on the title, not a mark on a line of its own
                    let inner = self.inlines(&group_nodes(node));
                    if let Some(title) = self.meta.title.as_mut() {
                        title.push(Inline::Footnote(Footnote {
                            inlines: inner,
                            ..Default::default()
                        }));
                    }
                    continue;
                }
                if name == "maketitle" {
                    self.title_done = true;
                    continue;
                }
                if name == "twlistingcaption" {
                    // lstlisting caption=/label= (see preprocess): for the next code block
                    let g = brace_groups(node);
                    if g.len() == 3 {
                        let label = pystr::strip(&chars_of(g[0])).to_string();
                        let caption = self.inlines(g[1]);
                        self.pending_listing = Some((
                            Some(label).filter(|l| !l.is_empty()),
                            Some(caption).filter(|c| !c.is_empty()),
                            pystr::strip(&chars_of(g[2])) != "0",
                        ));
                    }
                    continue;
                }
                if name == "twocolumn" {
                    // \twocolumn[full-width header]: the optional argument is content
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    for arg in argnlist(node).iter().flatten() {
                        if let NodeKind::Group { nodelist, .. } = &arg.kind {
                            let inner = self.blocks(nodelist);
                            out.extend(inner);
                        }
                    }
                    continue;
                }
                if name == "subjclass" {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    let p = self.subjclass(node);
                    out.push(Block::Paragraph(p));
                    continue;
                }
                if name == "parbox" {
                    let groups = brace_groups(node);
                    if let Some(last) = groups.last().filter(|g| has_block_content(g)) {
                        flush(&mut inline_buf, &mut scope_marks, &mut out);
                        let inner = self.blocks(last);
                        out.extend(inner);
                        continue;
                    }
                }
                if is_box_wrapper(name) {
                    // box-scaling wrappers are transparent: process their content as
                    // blocks so nested tabulars/minipages survive (\resizebox{w}{h}{X}).
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    if let Some(last) = brace_groups(node).last() {
                        let inner = self.blocks(last);
                        out.extend(inner);
                    }
                    continue;
                }
                if name == "includegraphics" {
                    // mid-paragraph -> inline image; otherwise a bare Figure
                    if has_visible(&inline_buf) {
                        self.inline_node(node, &mut inline_buf);
                    } else {
                        flush(&mut inline_buf, &mut scope_marks, &mut out);
                        out.push(Block::Figure(Figure {
                            image: Some(make_image(node)),
                            source: node.latex_verbatim().to_string(),
                            ..Figure::default()
                        }));
                    }
                    continue;
                }
                if name == "bibliographystyle" {
                    let style = chars_of(&group_nodes(node));
                    if !style.is_empty() {
                        self.bib_style = style;
                    }
                    self.bibstyle_set = true;
                    continue;
                }
                if name == "nocite" {
                    for key in chars_of(&group_nodes(node)).split(',') {
                        if !pystr::strip(key).is_empty() {
                            self.nocite_keys.push(pystr::strip(key).to_string());
                        }
                    }
                    continue;
                }
                if name == "bibliography" {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    for n in chars_of(&group_nodes(node)).split(',') {
                        if !pystr::strip(n).is_empty() {
                            self.bib_files.push(pystr::strip(n).to_string());
                        }
                    }
                    out.push(numeric_bibliography());
                    continue;
                }
                if name == "addbibresource" {
                    for n in chars_of(&group_nodes(node)).split(',') {
                        if !pystr::strip(n).is_empty() {
                            self.bib_files.push(pystr::strip(n).to_string());
                        }
                    }
                    continue;
                }
                if name == "printbibliography" {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    out.push(numeric_bibliography());
                    continue;
                }
                if name == "printindex" {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    out.push(Block::Index(Index {}));
                    continue;
                }
                if PRINTGLOSSARY_MACROS.contains(&name) {
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    if let Some(g) = self.glossary_list() {
                        out.push(g);
                    }
                    continue;
                }
                if matches!(name, "blockquote" | "blockcquote" | "foreignblockquote") {
                    // csquotes block quote -> a Quote block (last {} group)
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    let body = match brace_groups(node).last() {
                        Some(g) => self.blocks(g),
                        None => Vec::new(),
                    };
                    let body = if body.is_empty() {
                        vec![Block::Paragraph(Paragraph::default())]
                    } else {
                        body
                    };
                    out.push(Block::Quote(Quote {
                        blocks: body,
                        ..Quote::default()
                    }));
                    continue;
                }
                if name == "epigraph" {
                    // \epigraph{quote}{source} -> a Quote with a right-aligned
                    // italic attribution line underneath
                    flush(&mut inline_buf, &mut scope_marks, &mut out);
                    let groups = brace_groups(node);
                    let quote = match groups.first() {
                        Some(g) => self.inlines(g),
                        None => Vec::new(),
                    };
                    let mut blocks = vec![Block::Paragraph(Paragraph {
                        inlines: quote,
                        align: None,
                    })];
                    if groups.len() > 1 {
                        let src = self.inlines(groups[1]);
                        let src = clean_inlines(src, true);
                        if !src.is_empty() {
                            blocks.push(Block::Paragraph(Paragraph {
                                inlines: vec![Inline::Emphasis(Emphasis {
                                    inlines: src,
                                    kind: "italic".into(),
                                })],
                                align: Some("right".into()),
                            }));
                        }
                    }
                    out.push(Block::Quote(Quote {
                        blocks,
                        ..Quote::default()
                    }));
                    continue;
                }
                // block-level declaration scopes used unbraced
                if name == "color" || name == "normalcolor" {
                    let fg = if name == "color" {
                        self.color_of(node)
                    } else {
                        None
                    };
                    scope_marks.push((inline_buf.len(), Mark::Color(fg)));
                    continue;
                }
                if let Some(kind) = emphasis_decl(name) {
                    scope_marks.push((inline_buf.len(), Mark::Emph(kind)));
                    continue;
                }
            }
            // otherwise inline content
            self.inline_node(node, &mut inline_buf);
        }
        flush(&mut inline_buf, &mut scope_marks, &mut out);
        out
    }

    pub(crate) fn meta_macro(&mut self, node: &Node) {
        let name = node.macroname().unwrap_or("");
        if name == "author" {
            // one \author may list several authors separated by \and
            for seg in split_on_and(&group_nodes(node)) {
                let inner = self.inlines(&seg);
                let inner = clean_inlines(inner, true);
                if !inner.is_empty() {
                    self.meta.authors.push(inner);
                }
            }
            return;
        }
        if matches!(name, "institute" | "affiliation" | "affil" | "address") {
            for seg in split_on_and(&group_nodes(node)) {
                let inner = self.inlines(&seg);
                let inner = clean_inlines(inner, true);
                if !inner.is_empty() {
                    self.meta.affiliations.push(inner);
                }
            }
            return;
        }
        if matches!(
            name,
            "markboth" | "markright" | "runninghead" | "shorttitle"
        ) {
            // \markboth{even}{odd} -> the odd (recto) head
            let groups = brace_groups(node);
            let head_nodes: std::borrow::Cow<[Node]> = match groups.last() {
                Some(g) => std::borrow::Cow::Borrowed(*g),
                None => group_nodes(node),
            };
            let head = pystr::strip(&normalize_ws(&chars_of(&head_nodes))).to_string();
            if !head.is_empty() && self.meta.running_head.as_deref().unwrap_or("").is_empty() {
                self.meta.running_head = Some(head);
            }
            return;
        }
        let inner = self.inlines(&group_nodes(node));
        let inner = clean_inlines(inner, true);
        match name {
            "title" => {
                self.meta.title = Some(inner);
                // \title[running head]{full title}
                if let Some(opt) = optional_group(node) {
                    if self.meta.running_head.as_deref().unwrap_or("").is_empty() {
                        let head = pystr::strip(&normalize_ws(&chars_of(opt))).to_string();
                        if !head.is_empty() {
                            self.meta.running_head = Some(head);
                        }
                    }
                }
            }
            "date" => self.meta.date = Some(inner),
            "keywords" | "IEEEkeywords" => self.meta.keywords = Some(inner),
            "email" if !inner.is_empty() => {
                let mut v = vec![Inline::text("Email: ")];
                v.extend(inner);
                self.meta.affiliations.push(v);
            }
            "orcid" => {
                let oid = pystr::strip(&chars_of(&group_nodes(node))).to_string();
                if !oid.is_empty() {
                    let url = if oid.starts_with("http") {
                        oid.clone()
                    } else {
                        format!("https://orcid.org/{oid}")
                    };
                    self.meta.affiliations.push(vec![Inline::Link(Link {
                        inlines: vec![Inline::text(format!("ORCID: {oid}"))],
                        url,
                        anchor: None,
                    })]);
                }
            }
            _ => {}
        }
    }

    fn heading(&mut self, node: &Node, out: &mut Vec<Block>) {
        let name = node.macroname().unwrap_or("").trim_end_matches('*');
        let level = section_level(name, self.book_mode).unwrap_or(1);
        let inner = self.inlines(&group_nodes(node));
        let inner = clean_inlines(inner, true);
        // \chapter..\subsubsection are numbered by default; starred forms and
        // the run-in \paragraph/\subparagraph are not; \part has its own flag
        let is_part = name == "part";
        let numbered = !has_star(node) && (is_numbered_section(name) || is_part);
        let label = self.label_target(None);
        let mut heading = Heading {
            level,
            inlines: inner,
            label,
            numbered,
            appendix: self.in_appendix && numbered && !is_part,
            part: is_part,
            number_start: None,
        };
        if numbered && !is_part && !heading.appendix && (1..=6).contains(&level) {
            let at = level as usize - 1;
            let counts = &mut self.heading_counts;
            if let Some(value) = self.heading_set.remove(&level) {
                // \setcounter before this heading
                counts[at] = value.saturating_add(1);
                heading.number_start = Some(counts[..=at].to_vec());
                self.heading_override_depth = level;
            } else {
                counts[at] = counts[at].saturating_add(1);
                if level < self.heading_override_depth {
                    // leave an instance whose deeper start override would make
                    // every later sub-level restart at it ("2.4" for "2.1")
                    heading.number_start = Some(counts[..=at].to_vec());
                    self.heading_override_depth = level;
                }
            }
            counts[at + 1..].fill(0);
            // a higher heading resets the deeper counters
            self.heading_set.retain(|&k, _| k <= level);
        }
        out.push(Block::Heading(heading));
    }

    /// `\setcounter`/`\addtocounter` on a sectioning counter: the next heading
    /// of that level is numbered from the new value. True if handled.
    fn heading_counter(&mut self, node: &Node) -> bool {
        let groups = brace_groups(node);
        if groups.len() < 2 {
            return false;
        }
        let name = chars_of(groups[0]);
        let name = pystr::strip(&name);
        let Some(level) = section_level(name, self.book_mode) else {
            return false;
        };
        if name == "part" || (name == "chapter" && !self.book_mode) || !(1..=6).contains(&level) {
            return false;
        }
        let Some(value) = pystr::parse_int(pystr::strip(&chars_of(groups[1]))) else {
            return false;
        };
        let current = self
            .heading_set
            .get(&level)
            .copied()
            .unwrap_or(self.heading_counts[level as usize - 1]);
        let new = if node.macroname() == Some("setcounter") {
            value
        } else {
            current.saturating_add(value)
        };
        self.heading_set.insert(level, new);
        true
    }

    fn math_block(&mut self, verbatim: &str, env: &str, numbered: bool) -> Block {
        let latex = strip_math_delims(verbatim, env);
        // Per-line labels and tags, aligned with the lines the math engine renders
        let mut line_labels: Vec<Option<String>> = Vec::new();
        let mut line_tags: Vec<Option<String>> = Vec::new();
        if LINE_MARK_RE.is_match(&latex) {
            for seg in tex2word_math::omml::split_top_level(&latex, "\\\\") {
                if !pystr::strip(&LABEL_TAG_RE.sub("", &seg)).is_empty() {
                    line_labels.push(if seg.contains("\\label") {
                        extract_label(&seg)
                    } else {
                        None
                    });
                    line_tags.push(line_tag(&seg));
                }
            }
        }
        if !latex.contains("\\label") {
            line_labels.clear();
        }
        if line_tags.iter().all(Option::is_none) {
            line_tags.clear();
        }
        let label = line_labels
            .iter()
            .flatten()
            .find(|l| !l.is_empty())
            .cloned();
        let latex = pystr::strip(&LABEL_TAG_RE.sub("", &latex)).to_string();
        let label = self.label_target(label);
        Block::MathBlock(MathBlock {
            latex,
            numbered,
            label,
            env: env.into(),
            line_labels,
            line_tags,
        })
    }

    fn environment(&mut self, node: &Node, out: &mut Vec<Block>) {
        if self.front_env(node, out) {
            return;
        }
        let name = node.environmentname().unwrap_or("");
        let base = name.trim_end_matches('*');
        let starred = name.ends_with('*');
        let nodelist = node.nodelist().unwrap_or(&[]);
        if is_math_env(base) {
            let numbered = !is_unnumbered_math_env(base) && !starred;
            let b = self.math_block(&verbatim_inner(node), base, numbered);
            out.push(b);
            return;
        }
        if matches!(base, "itemize" | "enumerate" | "description") {
            let l = self.list(node, base == "enumerate", base == "description");
            out.push(l);
            return;
        }
        if matches!(base, "figure" | "wrapfigure" | "sidewaysfigure") {
            self.figure(node, out, starred);
            return;
        }
        if matches!(
            base,
            "table" | "wraptable" | "sidewaystable" | "threeparttable"
        ) {
            self.table_float(node, out, starred || base == "sidewaystable");
            return;
        }
        if is_tabular_env(base) {
            let t = self.tabular(node);
            out.push(t);
            return;
        }
        if base == "tcolorbox" || self.tcb_envs.contains_key(base) {
            let q = self.tcolorbox_quote(node, base);
            out.push(q);
            return;
        }
        if matches!(
            base,
            "quote"
                | "quotation"
                | "verse"
                | "displayquote"
                | "displaycquote"
                | "framed"
                | "shaded"
                | "mdframed"
                | "tcolorbox"
                | "boxedminipage"
                | "leftbar"
        ) || self.box_envs.contains(base)
        {
            let (bg, line) = self.box_styles.get(base).cloned().unwrap_or((None, None));
            let shade = bg
                .filter(|s| !s.is_empty())
                .and_then(|b| self.colors.resolve(&b, None));
            let border = line
                .filter(|s| !s.is_empty())
                .and_then(|l| self.colors.resolve(&l, None));
            let blocks = self.blocks(nodelist);
            out.push(Block::Quote(Quote {
                blocks,
                shade,
                border,
                title: None,
                title_shade: None,
            }));
            return;
        }
        if matches!(base, "verbatim" | "lstlisting" | "minted") {
            let mut block = CodeBlock {
                text: verbatim_inner(node),
                lang: None,
                ..Default::default()
            };
            if let Some((label, caption, numbered)) = self.pending_listing.take() {
                block.label = label;
                block.caption = caption;
                block.caption_numbered = numbered;
            }
            out.push(Block::CodeBlock(block));
            return;
        }
        if base == "listing" {
            // minted's float: code + \caption + \label
            self.listing_float(node, out);
            return;
        }
        if base == "abstract" {
            let blocks = self.blocks(nodelist);
            self.meta.abstract_ = Some(blocks);
            return;
        }
        if matches!(base, "center" | "flushleft" | "flushright" | "minipage")
            && has_captionof(nodelist, "figure")
        {
            // a non-floating figure: \includegraphics + \captionof{figure}{…}
            self.figure(node, out, false);
            return;
        }
        if matches!(base, "center" | "flushleft" | "flushright") {
            let align = match base {
                "center" => "center",
                "flushleft" => "left",
                _ => "right",
            };
            for mut blk in self.blocks(nodelist) {
                if let Block::Paragraph(p) = &mut blk {
                    if p.align.is_none() {
                        p.align = Some(align.into());
                    }
                }
                out.push(blk);
            }
            return;
        }
        if base == "document" || base == "minipage" {
            let blocks = self.blocks(nodelist);
            out.extend(blocks);
            return;
        }
        if base == "thebibliography" {
            let b = self.thebibliography(node);
            out.push(b);
            return;
        }
        if self.theorem_envs.contains_key(base) || base == "proof" {
            let t = self.theorem(node, base, starred);
            out.push(t);
            return;
        }
        if base == "algorithm" || base == "algorithm2e" {
            let a = self.algorithm(node);
            out.push(a);
            return;
        }
        if OPAQUE_ENVS.contains(&base) {
            // graphics we cannot translate -> placeholder + warning
            self.report
                .warn(name, format!("{name} kept as a graphics placeholder"));
            out.push(Block::Figure(Figure {
                image: None,
                source: node.latex_verbatim().to_string(),
                ..Figure::default()
            }));
            return;
        }
        // A custom wrapper that contains \item is a list
        if nodelist.iter().any(|c| c.macroname() == Some("item")) {
            let ordered =
                base.contains("enum") || base.contains("ordered") || base.contains("number");
            self.report.info(
                name,
                format!("custom list environment {name}: rendered as a list"),
            );
            let l = self.list(node, ordered, false);
            out.push(l);
            return;
        }
        if is_transparent_env(base) {
            let blocks = self.blocks(nodelist);
            out.extend(blocks);
            return;
        }
        if is_dropped_env(base) {
            return;
        }
        if matches!(base, "IEEEbiography" | "IEEEbiographynophoto") {
            // \begin{IEEEbiography}[photo]{Name} text -> a bold run-in name
            let name_group: Option<Vec<Node>> = argnlist(node)
                .iter()
                .flatten()
                .rfind(|a| matches!(group_parts(a), Some((_, d)) if d.0 == "{"))
                .map(|a| a.nodelist().unwrap_or(&[]).to_vec());
            let mut body = self.blocks(nodelist);
            if let Some(g) = name_group {
                let lead = vec![
                    Inline::Emphasis(Emphasis {
                        inlines: self.inlines(&g),
                        kind: "bold".into(),
                    }),
                    Inline::text(" "),
                ];
                match body.first_mut() {
                    Some(Block::Paragraph(p)) => {
                        p.inlines.splice(0..0, lead);
                    }
                    _ => body.insert(
                        0,
                        Block::Paragraph(Paragraph {
                            inlines: lead,
                            align: None,
                        }),
                    ),
                }
            }
            out.extend(body);
            return;
        }
        if let Some(title) = ack_heading(base) {
            out.push(Block::Heading(Heading {
                level: 1,
                inlines: vec![Inline::text(title)],
                numbered: false,
                ..Default::default()
            }));
            let blocks = self.blocks(nodelist);
            out.extend(blocks);
            return;
        }
        if matches!(base, "IEEEkeywords" | "keyword" | "keywords") {
            // IEEEtran / elsarticle keyword blocks (elsarticle separates with \sep)
            let mut parts: Vec<Vec<Node>> = vec![Vec::new()];
            for n in nodelist {
                if n.macroname() == Some("sep") {
                    parts.push(Vec::new());
                } else if let Some(last) = parts.last_mut() {
                    last.push(n.clone());
                }
            }
            let mut keywords = Vec::new();
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    keywords.push(Inline::text("; "));
                }
                let inl = self.inlines(part);
                keywords.extend(inl);
            }
            self.meta.keywords = Some(clean_inlines(keywords, true));
            return;
        }
        // Otherwise treat the unknown environment as a transparent wrapper
        self.report.warn(
            name,
            format!("unknown environment {name}: treated as transparent"),
        );
        let blocks = self.blocks(nodelist);
        out.extend(blocks);
    }

    fn theorem(&mut self, node: &Node, base: &str, starred: bool) -> Block {
        let is_proof = base == "proof";
        let display = if is_proof {
            "Proof".to_string()
        } else {
            self.theorem_envs
                .get(base)
                .cloned()
                .unwrap_or_else(|| pystr::capitalize(base))
        };
        let title = self.env_optional_title(node);
        // proof is unnumbered; so are starred uses and \newtheorem* envs
        let unnumbered = is_proof || starred || self.unnumbered_theorems.contains(base);
        // a shared-counter env numbers against the counter it shares
        let counter = if unnumbered {
            None
        } else {
            Some(
                self.theorem_counters
                    .get(base)
                    .cloned()
                    .unwrap_or_else(|| display.clone()),
            )
        };
        // become the label target *before* parsing the body
        let within = if counter.is_some() {
            self.theorem_within.get(base).cloned()
        } else {
            None
        };
        let label = self.label_target(None);
        let blocks = self.blocks(node.nodelist().unwrap_or(&[]));
        Block::Theorem(Theorem {
            kind: display,
            blocks,
            title,
            label,
            counter,
            within,
        })
    }

    fn algorithm(&mut self, node: &Node) -> Block {
        let nodelist = node.nodelist().unwrap_or(&[]);
        let mut caption: Option<Vec<Inline>> = None;
        let mut label: Option<String> = None;
        for child in walk_macros(nodelist) {
            match child.macroname() {
                Some("caption") => caption = Some(self.inlines(&group_nodes(child))),
                Some("label") => label = Some(chars_of(&group_nodes(child))),
                _ => {}
            }
        }
        let end_lines = !self.alg_noend;
        let lines: Vec<AlgLine> = crate::algorithms::parse_algorithm_body(
            nodelist,
            &mut |ns| self.inlines(ns),
            end_lines,
        );
        // algorithm2e is numbered with linesnumbered/\LinesNumbered
        let line_numbers = crate::algorithms::algorithmic_numbering(nodelist)
            .unwrap_or(i64::from(self.alg2e_numbered));
        let label = self.label_target(label);
        Block::Algorithm(Algorithm {
            lines,
            caption,
            label,
            numbered: true,
            line_numbers,
        })
    }

    /// `\citep[pre][post]{key}` locators (`_cite_locators`): one optional
    /// argument is the post-note, two are (pre, post).
    fn cite_locators(&mut self, node: &Node) -> (Option<String>, Option<String>) {
        let groups: Vec<Vec<Node>> = argnlist(node)
            .iter()
            .flatten()
            .filter_map(group_parts)
            .filter(|(_, d)| d.0 == "[" && d.1 == "]")
            .map(|(n, _)| n.to_vec())
            .collect();
        // rendered, not raw: p.~3 -> "p. 3", \S~2 -> "§ 2"
        let opts: Vec<String> = groups
            .iter()
            .map(|g| {
                let inl = self.inlines(g);
                flat_text(&inl)
            })
            .collect();
        let nonempty = |s: &String| (!s.is_empty()).then(|| s.clone());
        match opts.len() {
            0 => (None, None),
            1 => (None, nonempty(&opts[0])),
            _ => (nonempty(&opts[0]), nonempty(&opts[1])),
        }
    }

    fn env_optional_title(&mut self, node: &Node) -> Option<Vec<Inline>> {
        if let Some(Some(opt)) = argnlist(node).first() {
            if let Some((list, _)) = group_parts(opt) {
                if !list.is_empty() {
                    return Some(self.inlines(list));
                }
            }
        }
        None
    }

    /// Parse a `thebibliography` env's `\bibitem` entries into CSL items.
    fn thebibliography(&mut self, node: &Node) -> Block {
        let mut key: Option<String> = None;
        let mut buf: Vec<Node> = Vec::new();
        let mut order: i64 = 0;
        let flush_item =
            |b: &mut Self, key: &Option<String>, buf: &mut Vec<Node>, order: &mut i64| {
                if let Some(k) = key {
                    let inl = b.inlines(buf);
                    let text = inlines_to_text_with(&inl, &|i| b.footmark_content(i));
                    *order += 1;
                    let mut fields = Dict::new();
                    fields.insert("note", Value::Str(text));
                    fields.insert("_order", Value::Int(*order));
                    b.thebib_items.insert(
                        k.clone(),
                        CSLItem {
                            id: k.clone(),
                            item_type: "document".into(),
                            csl_fields: fields,
                        },
                    );
                }
                buf.clear();
            };
        for child in node.nodelist().unwrap_or(&[]) {
            if child.macroname() == Some("bibitem") {
                flush_item(self, &key, &mut buf, &mut order);
                key = Some(chars_of(&group_nodes(child)));
            } else if key.is_some() {
                buf.push(child.clone());
            }
        }
        flush_item(self, &key, &mut buf, &mut order);
        numeric_bibliography()
    }

    fn list(&mut self, node: &Node, ordered: bool, description: bool) -> Block {
        let mut items: Vec<ListItem> = Vec::new();
        let mut current: Vec<Node> = Vec::new();
        let mut term: Option<Vec<Inline>> = None;
        let mut started = false;
        let flush_item = |b: &mut Self,
                          items: &mut Vec<ListItem>,
                          current: &mut Vec<Node>,
                          term: &mut Option<Vec<Inline>>| {
            // become the label target before parsing the body
            let label = b.label_target(None);
            let blocks = b.blocks(current);
            items.push(ListItem {
                blocks,
                term: term.take(),
                label,
            });
            current.clear();
        };
        for child in node.nodelist().unwrap_or(&[]) {
            if child.macroname() == Some("item") {
                if started {
                    flush_item(self, &mut items, &mut current, &mut term);
                }
                started = true;
                term = self.item_term(child);
            } else if started {
                current.push(child.clone());
            }
            // content before the first \item is discarded
        }
        if started {
            flush_item(self, &mut items, &mut current, &mut term);
        }
        Block::ItemList(ItemList {
            ordered,
            items,
            description,
            start: if ordered { list_start(node) } else { 1 },
        })
    }

    /// Extract the optional `\item[term]` label (description lists).
    fn item_term(&mut self, node: &Node) -> Option<Vec<Inline>> {
        for arg in argnlist(node).iter().flatten() {
            if let Some((list, d)) = group_parts(arg) {
                if d.0 == "[" && d.1 == "]" {
                    let inl = self.inlines(list);
                    return Some(clean_inlines(inl, true));
                }
            }
        }
        None
    }

    fn figure(&mut self, node: &Node, out: &mut Vec<Block>, spanning: bool) {
        let nodelist = node.nodelist().unwrap_or(&[]);
        let mut fig = Figure {
            image: None,
            source: node.latex_verbatim().to_string(),
            spanning,
            ..Figure::default()
        };
        // panels: one entry per top-level \includegraphics (plus a possible
        // leading caption-only entry)
        let mut panels = Panels {
            list: Vec::new(),
            current: None,
            captions: walk_macros(nodelist)
                .iter()
                .filter(|m| matches!(m.macroname(), Some("caption" | "captionof")))
                .count(),
            seen: 0,
        };
        self.collect_figure_parts(nodelist, &mut fig, Some(&mut panels));
        let panels = panels.list;
        let img_panels = panels.iter().filter(|p| p.image.is_some()).count();
        if !fig.subfigures.is_empty() || img_panels <= 1 {
            if fig.image.is_none() && fig.subfigures.is_empty() && !has_opaque_env(&fig.source) {
                // no graphic and no drawing env: the figure *is* its body
                fig.blocks = self.figure_body_blocks(nodelist);
            } else if fig.image.is_some()
                && fig.subfigures.is_empty()
                && !has_opaque_env(&fig.source)
                && has_body_content(nodelist)
            {
                // a graphic *and* other content (equations or a table beside
                // the image): keep all of it, the image in its place
                let blocks = self.figure_body_blocks(nodelist);
                if !blocks.is_empty() {
                    fig.blocks = blocks;
                    fig.image = None;
                }
            }
            if fig.image.is_none() && fig.subfigures.is_empty() && fig.blocks.is_empty() {
                if has_opaque_env(&fig.source) {
                    // a drawing: the writer compiles it, and warns (with the
                    // reason) only when it cannot
                    self.report.info("figure", "figure drawn with TikZ/PGF");
                } else {
                    self.report
                        .warn("figure", "figure without convertible graphics");
                }
            }
            fig.label = self.label_target(fig.label.take());
            out.push(Block::Figure(fig));
            return;
        }
        // Several \includegraphics in one figure: one numbered figure per
        // image+caption panel (each with its own \label)
        for p in panels {
            if p.image.is_none() && p.caption.is_none() {
                continue;
            }
            out.push(Block::Figure(Figure {
                image: p.image,
                source: String::new(),
                spanning,
                caption: p.caption,
                label: p.label,
                caption_numbered: p.numbered,
                ..Figure::default()
            }));
        }
        self.labelable = None; // a trailing \label would be ambiguous across panels
    }

    /// Parse a graphic-less figure body into blocks (caption suppressed,
    /// label target detached, layout-only paragraphs dropped).
    fn figure_body_blocks(&mut self, nodes: &[Node]) -> Vec<Block> {
        let (prev_flag, prev_target) = (self.in_figure_body, self.labelable);
        self.in_figure_body = true;
        self.labelable = None;
        let mut blocks: Vec<Block> = Vec::new();
        let mut segment: Vec<Node> = Vec::new();
        let n = nodes.len();
        let mut i = 0;
        while i < n {
            if is_minipage(&nodes[i]) {
                // a run of sibling minipages (joined only by \hfill & co.)
                // sits side by side in LaTeX -> one borderless layout row
                let mut run = vec![&nodes[i]];
                let mut k = i + 1;
                let mut last = i;
                while k < n && (is_minipage(&nodes[k]) || is_layout_glue(&nodes[k])) {
                    if is_minipage(&nodes[k]) {
                        run.push(&nodes[k]);
                        last = k;
                    }
                    k += 1;
                }
                if run.len() >= 2 {
                    let seg_blocks = self.blocks(&segment);
                    blocks.extend(seg_blocks);
                    segment.clear();
                    let row = self.minipage_row(&run);
                    blocks.push(row);
                    i = last + 1;
                    continue;
                }
            }
            segment.push(nodes[i].clone());
            i += 1;
        }
        let seg_blocks = self.blocks(&segment);
        blocks.extend(seg_blocks);
        self.in_figure_body = prev_flag;
        self.labelable = prev_target;
        blocks.retain(|b| !is_blank_paragraph(b));
        blocks
    }

    /// Side-by-side minipages -> a one-row borderless layout table.
    fn minipage_row(&mut self, minipages: &[&Node]) -> Block {
        let mut cells = Vec::new();
        for mp in minipages {
            let mut blocks = self.blocks(mp.nodelist().unwrap_or(&[]));
            blocks.retain(|b| !is_blank_paragraph(b));
            cells.push(TableCell {
                blocks,
                ..TableCell::default()
            });
        }
        let n = cells.len();
        Block::Table(Table {
            rows: vec![TableRow {
                cells,
                ..TableRow::default()
            }],
            colspec: vec!["left".to_string(); n],
            layout: true,
            ..Table::default()
        })
    }

    /// A `tcolorbox` (or a `\newtcolorbox` env) -> a coloured callout.
    fn tcolorbox_quote(&mut self, node: &Node, base: &str) -> Block {
        let mut texts: Vec<String> = Vec::new();
        if let Some(env) = self.tcb_envs.get(base).cloned() {
            let mut opts = env.opts.clone();
            for (k, arg) in env_arg_texts(node, &env).iter().enumerate() {
                opts = opts.replace(&format!("#{}", k + 1), arg);
            }
            texts.push(opts);
        }
        if base == "tcolorbox" {
            texts.push(graphics_option_text(node));
        }
        let eff = self.tcb_resolve(&texts);
        let colour = |b: &Self, key: &str, default: &str| -> Option<String> {
            let spec = eff
                .get(key)
                .filter(|s| !s.is_empty())
                .map_or(default, String::as_str);
            b.colors.resolve(spec, None)
        };
        let shade = colour(self, "colback", "black!5!white");
        let mut border = colour(self, "colframe", "black!75!white");
        if length_to_emu(eff.get("boxrule").map_or("1pt", String::as_str)) == Some(0.0) {
            border = shade.clone(); // boxrule=0pt: no visible frame
        }
        let mut title = None;
        let mut title_shade = None;
        if let Some(t) = eff.get("title").filter(|t| !t.is_empty()).cloned() {
            let mut inl = self.fragment_inlines(&t);
            if eff
                .get("fonttitle")
                .is_some_and(|f| f.contains("\\bfseries"))
            {
                inl = vec![Inline::Emphasis(Emphasis {
                    inlines: inl,
                    kind: "bold".into(),
                })];
            }
            title = Some(vec![Inline::Colored(Colored {
                inlines: inl,
                fg: colour(self, "coltitle", "white"),
                bg: None,
            })]);
            let frame = eff
                .get("colframe")
                .filter(|s| !s.is_empty())
                .map_or("black!75!white", String::as_str);
            title_shade = colour(self, "colbacktitle", frame);
        }
        let blocks = self.blocks(node.nodelist().unwrap_or(&[]));
        Block::Quote(Quote {
            blocks,
            shade,
            border,
            title,
            title_shade,
        })
    }

    fn tcb_resolve(&self, texts: &[String]) -> HashMap<String, String> {
        let mut eff = HashMap::new();
        fn apply(b: &Builder, raw: &str, depth: usize, eff: &mut HashMap<String, String>) {
            if depth > 8 {
                return; // guard against self-referencing styles
            }
            for (key, val) in kv_list(raw) {
                match val {
                    None => {
                        if let Some(style) = b.tcb_styles.get(&key) {
                            apply(b, style, depth + 1, eff);
                        }
                    }
                    Some(v) if is_tcb_key(&key) => {
                        eff.insert(key, strip_braces(&v));
                    }
                    Some(_) => {}
                }
            }
        }
        for t in texts {
            if !t.is_empty() {
                apply(self, t, 0, &mut eff);
            }
        }
        eff
    }

    /// Parse a LaTeX fragment (e.g. a box title) into inlines.
    pub fn fragment_inlines(&mut self, latex: &str) -> Vec<Inline> {
        let ctx = self
            .ctx
            .clone()
            .unwrap_or_else(|| Arc::new(ContextDb::default_db()));
        let walker = LatexWalker::new(latex, ctx);
        match walker.get_latex_nodes(0, &Stop::default(), &ParsingState::default()) {
            Ok((nodes, _, _)) => {
                let inl = self.inlines(&nodes);
                clean_inlines(inl, true)
            }
            // never let a title abort the conversion
            Err(_) => vec![Inline::text(latex)],
        }
    }

    /// Walk a figure body, pulling out the parent image/caption/label and any
    /// subfigures; top-level parts are also recorded into `panels`.
    fn collect_figure_parts(
        &mut self,
        nodes: &[Node],
        fig: &mut Figure,
        mut panels: Option<&mut Panels>,
    ) {
        for child in nodes {
            match &child.kind {
                NodeKind::Environment {
                    environmentname,
                    nodelist,
                    ..
                } => {
                    if environmentname.trim_end_matches('*') == "subfigure" {
                        let s = self.subfigure_from_env(child);
                        fig.subfigures.push(s);
                    } else if OPAQUE_ENVS.contains(&environmentname.trim_end_matches('*')) {
                        // a drawing's own macros are not the figure's: TikZ's
                        // \foreach \label/\value in {...} must not become its label
                        continue;
                    } else {
                        self.collect_figure_parts(nodelist, fig, panels.as_deref_mut());
                    }
                }
                NodeKind::Group { nodelist, .. } => {
                    self.collect_figure_parts(nodelist, fig, panels.as_deref_mut());
                }
                NodeKind::Macro { macroname, .. } => match macroname.as_str() {
                    "subfloat" | "subfigure" => {
                        let s = self.subfigure_from_macro(child);
                        fig.subfigures.push(s);
                    }
                    "includegraphics" => {
                        let img = make_image(child);
                        fig.image = Some(img.clone());
                        if let Some(p) = panels.as_deref_mut() {
                            p.list.push(Panel {
                                image: Some(img),
                                caption: None,
                                label: None,
                                numbered: true,
                            });
                            p.current = None;
                        }
                    }
                    "caption" | "captionof" => {
                        let cap = self.inlines(&group_nodes(child));
                        let numbered = !has_star(child);
                        fig.caption = Some(cap.clone());
                        fig.caption_numbered = numbered;
                        if let Some(p) = panels.as_deref_mut() {
                            p.caption(cap, numbered);
                        }
                    }
                    "label" => {
                        let lab = chars_of(&group_nodes(child));
                        if fig.label.is_none() {
                            fig.label = Some(lab.clone());
                        }
                        if let Some(p) = panels.as_deref_mut() {
                            let last = p.list.len().checked_sub(1);
                            if let Some(i) = last.map(|last| p.current.unwrap_or(last)) {
                                p.list[i].label = Some(lab);
                            }
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    fn subfigure_from_env(&mut self, node: &Node) -> SubFigure {
        let mut sub = SubFigure::default();
        for child in walk_macros(node.nodelist().unwrap_or(&[])) {
            match child.macroname() {
                Some("includegraphics") => sub.image = Some(make_image(child)),
                Some("caption") => sub.caption = Some(self.inlines(&group_nodes(child))),
                Some("label") => sub.label = Some(chars_of(&group_nodes(child))),
                _ => {}
            }
        }
        sub
    }

    fn subfigure_from_macro(&mut self, node: &Node) -> SubFigure {
        // \subfloat[caption]{content}; content holds the \includegraphics
        let groups: Vec<&[Node]> = argnlist(node)
            .iter()
            .flatten()
            .filter_map(group_parts)
            .map(|(n, _)| n)
            .collect();
        let caption = self.env_optional_title(node);
        let mut sub = SubFigure {
            image: None,
            caption,
            label: None,
        };
        // \subfloat[Caption\label{fig:a}]{...}: the label sits in the caption
        for a in argnlist(node).iter().flatten() {
            if is_bracket_group(a) {
                for child in walk_macros(a.nodelist().unwrap_or(&[])) {
                    if child.macroname() == Some("label") {
                        sub.label = Some(chars_of(&group_nodes(child)));
                    }
                }
            }
        }
        if let Some(last) = groups.last() {
            for child in walk_macros(last) {
                match child.macroname() {
                    Some("includegraphics") => sub.image = Some(make_image(child)),
                    Some("label") => sub.label = Some(chars_of(&group_nodes(child))),
                    _ => {}
                }
            }
        }
        sub
    }

    fn table_float(&mut self, node: &Node, out: &mut Vec<Block>, spanning: bool) {
        // Pull the float's own caption/label, then process the rest as blocks --
        // which descends \resizebox/\scalebox and minipage so nested tabulars (a
        // grid of sub-tables) survive instead of being dumped as raw LaTeX.
        let panels: Vec<&Node> = node
            .nodelist()
            .unwrap_or(&[])
            .iter()
            .filter(|n| {
                matches!(n.environmentname(), Some("minipage" | "subtable"))
                    && has_caption(n.nodelist().unwrap_or(&[]))
            })
            .collect();
        if panels.len() >= 2 {
            self.table_panels(node, &panels, out, spanning);
            return;
        }
        let mut caption: Option<Vec<Inline>> = None;
        let mut caption_numbered = true;
        let mut caption_above = false;
        let mut label: Option<String> = None;
        let mut content: Vec<Node> = Vec::new();
        for child in &unwrap_table_layout(node.nodelist().unwrap_or(&[])) {
            match child.macroname() {
                Some("caption") => {
                    caption = Some(self.inlines(&group_nodes(child)));
                    caption_numbered = !has_star(child);
                    caption_above = !content.iter().any(is_table_body);
                }
                // \captionof{table}{...} inside the float (e.g. in a rotated
                // minipage) is the float's caption
                Some("captionof")
                    if caption.is_none() && has_captionof(std::slice::from_ref(child), "table") =>
                {
                    caption = Some(self.inlines(&group_nodes(child)));
                    caption_numbered = !has_star(child);
                }
                Some("label") => {
                    let lab = chars_of(&group_nodes(child));
                    match &label {
                        None => label = Some(lab),
                        Some(cur) if !lab.is_empty() && &lab != cur => {
                            let cur = cur.clone();
                            self.label_aliases.set_default(lab, cur);
                        }
                        Some(_) => {}
                    }
                }
                _ => content.push(child.clone()),
            }
        }
        let mut sub_blocks = self.blocks(&content);
        let Some(first) = sub_blocks.iter().position(|b| matches!(b, Block::Table(_))) else {
            self.report.warn("table", "table float without tabular");
            out.push(Block::RawPassthrough(RawPassthrough {
                latex: node.latex_verbatim().to_string(),
                reason: "table without tabular".into(),
            }));
            return;
        };
        // attach the float caption/label to the first table (for \ref)
        let slot = self.label_target(label);
        if let Block::Table(t) = &mut sub_blocks[first] {
            t.caption_above = caption.is_some() && caption_above;
            t.caption = caption;
            t.caption_numbered = caption_numbered;
            t.label = slot;
            t.spanning = spanning;
        }
        out.extend(sub_blocks);
    }

    /// minted's `listing` float: its caption and label go to the code.
    fn listing_float(&mut self, node: &Node, out: &mut Vec<Block>) {
        let mut caption: Option<Vec<Inline>> = None;
        let mut numbered = true;
        let mut label: Option<String> = None;
        let mut content: Vec<Node> = Vec::new();
        for child in node.nodelist().unwrap_or(&[]) {
            match child.macroname() {
                Some("caption") => {
                    caption = Some(self.inlines(&group_nodes(child)));
                    numbered = !has_star(child);
                }
                Some("label") => {
                    let lab = chars_of(&group_nodes(child));
                    if label.as_deref().is_none_or(str::is_empty) {
                        label = Some(lab);
                    }
                }
                _ => content.push(child.clone()),
            }
        }
        let mut blocks = self.blocks(&content);
        if let Some(Block::CodeBlock(code)) =
            blocks.iter_mut().find(|b| matches!(b, Block::CodeBlock(_)))
        {
            code.caption = caption;
            code.label = label;
            code.caption_numbered = numbered;
        }
        out.extend(blocks);
    }

    /// The label a (possibly slotted) label field holds right now.
    fn current_label(&self, label: &Option<String>) -> Option<String> {
        match label
            .as_deref()
            .and_then(|l| self.slot_index(l, LABEL_SLOT))
        {
            Some(n) => self.labels[n].clone(),
            None => label.clone(),
        }
    }

    /// Several captioned minipages/subtables in one `table`: each panel is a
    /// table with its own caption and label. With an overall caption too
    /// (subtables), that caption numbers the first panel and the panels' own
    /// captions become "(a) ..." lines (`_table_panels`).
    fn table_panels(
        &mut self,
        node: &Node,
        panels: &[&Node],
        out: &mut Vec<Block>,
        spanning: bool,
    ) {
        let mut outer_caption: Option<Vec<Inline>> = None;
        let mut outer_label: Option<String> = None;
        let mut outer_above = false;
        let nodelist = node.nodelist().unwrap_or(&[]);
        let first_panel = nodelist.iter().position(|n| std::ptr::eq(n, panels[0]));
        for (at, child) in nodelist.iter().enumerate() {
            match child.macroname() {
                Some("caption") => {
                    outer_caption = Some(self.inlines(&group_nodes(child)));
                    // written before the first panel -> printed above the panels
                    outer_above = first_panel.is_none_or(|p| p >= at);
                }
                Some("label") if outer_label.as_deref().is_none_or(str::is_empty) => {
                    outer_label = Some(chars_of(&group_nodes(child)));
                }
                _ => {}
            }
        }
        // (index into `out`) of the first panel's table
        let mut first_table: Option<usize> = None;
        for (i, panel) in panels.iter().enumerate() {
            let mut sub: Vec<Block> = Vec::new();
            self.table_float(panel, &mut sub, spanning);
            let first = sub.iter().position(|b| matches!(b, Block::Table(_)));
            if let (Some(_), Some(ti)) = (&outer_caption, first) {
                let Block::Table(t) = &mut sub[ti] else {
                    unreachable!()
                };
                let letter = char::from(b'a' + (i % 26) as u8);
                // the panel's caption becomes its "(a) ..." line
                if let Some(cap) = t.caption.take().filter(|c| !c.is_empty()) {
                    let mut inl = vec![Inline::text(format!("({letter}) "))];
                    inl.extend(cap);
                    t.subcaption = Some(inl);
                    t.subcaption_above = t.caption_above;
                }
                t.caption_above = false;
                let t_label = t.label.take();
                let t_label = self.current_label(&t_label).filter(|l| !l.is_empty());
                if let (Some(tl), Some(ol)) =
                    (t_label, outer_label.as_ref().filter(|l| !l.is_empty()))
                {
                    // \ref{sub-label} -> "1a"
                    self.sub_labels
                        .set_default(tl, vec![ol.clone(), letter.to_string()]);
                }
            }
            if first_table.is_none() {
                if let Some(ti) = sub.iter().position(|b| matches!(b, Block::Table(_))) {
                    first_table = Some(out.len() + ti);
                }
            }
            out.extend(sub);
        }
        if let (Some(cap), Some(fi)) = (outer_caption, first_table) {
            let slot = self.label_target(outer_label);
            if let Block::Table(t) = &mut out[fi] {
                t.caption = Some(cap);
                t.caption_above = outer_above;
                t.label = slot;
            }
        }
    }

    fn tabular(&mut self, node: &Node) -> Block {
        // column spec is the env's last mandatory group argument
        let (colspec, colwidths) = parse_colspec(&env_colspec(node));
        let verb = node.latex_verbatim();
        let booktabs = verb.contains("\\toprule") || verb.contains("\\midrule");
        let mut nodes: Vec<Node> = node.nodelist().unwrap_or(&[]).to_vec();
        let mut caption = None;
        let mut label = None;
        if node.environmentname() == Some("longtable") {
            let (n, c, l) = self.longtable_prep(&nodes);
            nodes = n;
            caption = c;
            label = l;
        }
        let mut rows = self.tabular_rows(&nodes, &colspec);
        self.format_numeric_cells(&mut rows, &numeric_columns(&env_colspec(node)));
        Block::Table(Table {
            rows,
            colspec,
            booktabs,
            caption,
            label,
            colwidths,
            ..Table::default()
        })
    }

    /// siunitx `S` columns print their numbers formatted (`12345` ->
    /// `12 345`); header text in braces stays as written.
    fn format_numeric_cells(&self, rows: &mut [TableRow], columns: &HashSet<usize>) {
        if columns.is_empty() {
            return;
        }
        for row in rows {
            let mut col = 0usize;
            for cell in &mut row.cells {
                if columns.contains(&col) {
                    if let [Block::Paragraph(p)] = cell.blocks.as_mut_slice() {
                        if let [Inline::Text(t)] = p.inlines.as_mut_slice() {
                            t.value = siunitx::num_to_text(&t.value, &self.si, None);
                        }
                    }
                }
                col = col.saturating_add(usize::try_from(cell.colspan).unwrap_or(0));
            }
        }
    }

    /// Prepare a `longtable` body for the generic row parser: pull out the
    /// caption/label and keep a single header block plus the body rows.
    fn longtable_prep(
        &mut self,
        nodes: &[Node],
    ) -> (Vec<Node>, Option<Vec<Inline>>, Option<String>) {
        let marker = |m: &str| -> Option<&'static str> {
            Some(match m {
                "endfirsthead" => "firsthead",
                "endhead" => "head",
                "endfoot" => "foot",
                "endlastfoot" => "lastfoot",
                _ => return None,
            })
        };
        let mut sections: HashMap<&'static str, Vec<Node>> = HashMap::new();
        let mut markers: HashMap<&'static str, Node> = HashMap::new();
        let mut caption: Option<Vec<Inline>> = None;
        let mut label: Option<String> = None;
        let mut buf: Vec<Node> = Vec::new();
        for child in nodes {
            if let Some(m) = child.macroname().and_then(marker) {
                sections.insert(m, std::mem::take(&mut buf));
                markers.insert(m, child.clone());
                continue;
            }
            match child.macroname() {
                Some("caption") => {
                    if caption.is_none() {
                        caption = Some(self.inlines(&group_nodes(child)));
                    }
                    continue; // never keep the caption node among the rows
                }
                Some("label") => {
                    if label.is_none() {
                        label = Some(pystr::strip(&chars_of(&group_nodes(child))).to_string());
                    }
                    continue;
                }
                _ => {}
            }
            buf.push(child.clone());
        }
        let src = if sections.contains_key("head") {
            "head"
        } else if sections.contains_key("firsthead") {
            "firsthead"
        } else {
            return (buf, caption, label);
        };
        // re-append the section's delimiter so the row parser marks the
        // header rows
        let mut out = sections.remove(src).unwrap();
        out.push(markers.remove(src).unwrap());
        out.extend(buf);
        (out, caption, label)
    }

    fn tabular_rows(&mut self, nodes: &[Node], colspec: &[String]) -> Vec<TableRow> {
        let mut rows: Vec<TableRow> = Vec::new();
        let mut cur_cells: Vec<Vec<Node>> = vec![Vec::new()];
        let mut row_started = false;
        let mut row_shade: Option<String> = None; // \rowcolor
                                                  // number of leading rows that form the (repeatable) header
        let mut header_end: Option<usize> = None;

        let end_row = |b: &mut Self,
                       rows: &mut Vec<TableRow>,
                       cur_cells: &mut Vec<Vec<Node>>,
                       row_started: &mut bool,
                       row_shade: &mut Option<String>| {
            if *row_started {
                let mut cells = Vec::new();
                for (ci, cell_nodes) in cur_cells.iter().enumerate() {
                    let align = colspec.get(ci).map_or("left", String::as_str);
                    let mut cell = b.make_cell(cell_nodes, align);
                    if cell.shade.is_none() {
                        // \cellcolor overrides the row colour
                        cell.shade = row_shade.clone();
                    }
                    cells.push(cell);
                }
                rows.push(TableRow {
                    cells,
                    ..TableRow::default()
                });
            }
            cur_cells.clear();
            cur_cells.push(Vec::new());
            *row_started = false;
            *row_shade = None;
        };

        for child in nodes {
            if matches!(&child.kind, NodeKind::Specials { specials_chars, .. } if specials_chars == "&")
            {
                cur_cells.push(Vec::new());
                row_started = true;
                continue;
            }
            if let Some(name) = child.macroname() {
                match name {
                    "rowcolor" => {
                        row_shade = self.color_of(child);
                        continue;
                    }
                    "\\" | "tabularnewline" => {
                        end_row(
                            self,
                            &mut rows,
                            &mut cur_cells,
                            &mut row_started,
                            &mut row_shade,
                        );
                        continue;
                    }
                    "midrule" | "endhead" | "endfirsthead" => {
                        end_row(
                            self,
                            &mut rows,
                            &mut cur_cells,
                            &mut row_started,
                            &mut row_shade,
                        );
                        if header_end.is_none() {
                            header_end = Some(rows.len());
                        }
                        continue;
                    }
                    "cline" | "cmidrule" => {
                        if let (Some(rng), Some(last)) = (cmidrule_range(child), rows.last_mut()) {
                            apply_partial_rule(last, rng);
                        }
                        continue;
                    }
                    "hline" | "toprule" | "bottomrule" | "endfoot" | "endlastfoot"
                    | "morecmidrules" | "addlinespace" => continue,
                    _ => {}
                }
            }
            if matches!(&child.kind, NodeKind::Chars { chars } if pystr::strip(chars).is_empty()) {
                cur_cells.last_mut().unwrap().push(child.clone());
                continue;
            }
            cur_cells.last_mut().unwrap().push(child.clone());
            row_started = true;
        }
        end_row(
            self,
            &mut rows,
            &mut cur_cells,
            &mut row_started,
            &mut row_shade,
        );

        if let Some(h) = header_end.filter(|&h| h > 0) {
            for row in rows.iter_mut().take(h) {
                row.is_header = true;
            }
        }
        rows
    }

    /// Pull any `\cellcolor[model]{c}` out of a node list; (shade, rest).
    fn strip_cellcolor(&self, nodes: &[Node]) -> (Option<String>, Vec<Node>) {
        let mut shade = None;
        let mut content = Vec::new();
        for n in nodes {
            if n.macroname() == Some("cellcolor") {
                shade = self.color_of(n).filter(|s| !s.is_empty()).or(shade);
            } else {
                content.push(n.clone());
            }
        }
        (shade, content)
    }

    fn make_cell(&mut self, cell_nodes: &[Node], align: &str) -> TableCell {
        let (mut shade, mut cell_nodes) = self.strip_cellcolor(cell_nodes);
        let mut align = align.to_string();
        let (mut colspan, mut rowspan) = (1, 1);
        // Peel \multicolumn / \multirow wrappers (they nest in either order)
        let mut peeled = true;
        while peeled {
            peeled = false;
            let mut next: Option<Vec<Node>> = None;
            for m in &cell_nodes {
                let Some(name) = m.macroname() else {
                    continue;
                };
                let groups: Vec<&[Node]> = argnlist(m)
                    .iter()
                    .flatten()
                    .filter_map(group_parts)
                    .map(|(n, _)| n)
                    .collect();
                if name == "multicolumn" && groups.len() >= 3 {
                    colspan = int_or_default(&chars_of(groups[0]), 1);
                    let (cspec, _) = parse_colspec(&chars_of(groups[1]));
                    align = cspec.first().cloned().unwrap_or_else(|| "center".into());
                    let (inner_shade, rest) = self.strip_cellcolor(groups[2]);
                    shade = shade.filter(|s| !s.is_empty()).or(inner_shade);
                    next = Some(rest);
                    break;
                }
                if name == "multirow" && groups.len() >= 2 {
                    // \multirow{n}{width}{content}: span from the first group,
                    // content from the last; a negative span can't merge
                    let span = int_or_default(&chars_of(groups[0]), 1);
                    if span > 1 {
                        rowspan = span;
                    }
                    let (inner_shade, rest) = self.strip_cellcolor(groups[groups.len() - 1]);
                    shade = shade.filter(|s| !s.is_empty()).or(inner_shade);
                    next = Some(rest);
                    break;
                }
            }
            if let Some(rest) = next {
                cell_nodes = rest;
                peeled = true;
            }
        }
        let blocks = self.blocks(&cell_nodes);
        TableCell {
            blocks: flatten_stacked_tables(blocks),
            colspan,
            rowspan,
            align,
            shade,
            border_bottom: false,
        }
    }
}

/// Flush the buffered inline run into a paragraph, applying any block-level
/// declaration scopes (`\color{c}` / `\bfseries` used unbraced).
fn flush(inline_buf: &mut Vec<Inline>, scope_marks: &mut Vec<(usize, Mark)>, out: &mut Vec<Block>) {
    for (idx, mark) in scope_marks.drain(..).rev() {
        if idx >= inline_buf.len() {
            continue;
        }
        match mark {
            Mark::Color(Some(fg)) if !fg.is_empty() => {
                let seg = inline_buf.split_off(idx);
                inline_buf.push(Inline::Colored(Colored {
                    inlines: seg,
                    fg: Some(fg),
                    bg: None,
                }));
            }
            Mark::Emph(kind) => {
                let seg = inline_buf.split_off(idx);
                inline_buf.push(Inline::Emphasis(Emphasis {
                    inlines: seg,
                    kind: kind.into(),
                }));
            }
            Mark::Color(_) => {}
        }
    }
    if has_visible(inline_buf) {
        let cleaned = clean_inlines(inline_buf.clone(), true);
        if !cleaned.is_empty() {
            out.push(Block::Paragraph(Paragraph {
                inlines: cleaned,
                align: None,
            }));
        }
    }
    inline_buf.clear();
}

/// Any inline that isn't whitespace-only text.
fn has_visible(inlines: &[Inline]) -> bool {
    inlines
        .iter()
        .any(|x| !matches!(x, Inline::Text(t) if pystr::strip(&t.value).is_empty()))
}

fn inline_special(spec: &str, out: &mut Vec<Inline>) {
    match spec {
        "~" => out.push(Inline::text("\u{a0}")),
        "``" | "''" => out.push(Inline::text("\"")),
        "`" | "'" => out.push(Inline::text("'")),
        "--" => out.push(Inline::text("–")),
        "---" => out.push(Inline::text("—")),
        _ => {} // otherwise ignore
    }
}

fn typewriter(text: String) -> Inline {
    Inline::Emphasis(Emphasis {
        inlines: vec![Inline::text(text)],
        kind: "typewriter".into(),
    })
}

/// A figure body holds content of its own besides graphics and the caption:
/// display math, a table, a list, a listing.
fn has_body_content(nodes: &[Node]) -> bool {
    const BODY_ENVS: &[&str] = &[
        "tabular",
        "tabularx",
        "tabulary",
        "array",
        "itemize",
        "enumerate",
        "description",
        "verbatim",
        "lstlisting",
        "minted",
        "algorithmic",
        "quote",
    ];
    nodes.iter().any(|n| match &n.kind {
        NodeKind::Environment {
            environmentname,
            nodelist,
            ..
        } => {
            let base = environmentname.trim_end_matches('*');
            is_math_env(base) || BODY_ENVS.contains(&base) || has_body_content(nodelist)
        }
        NodeKind::Math { .. } => is_display(n),
        NodeKind::Group { nodelist, .. } => has_body_content(nodelist),
        _ => false,
    })
}

fn make_ref(key: &str, kind: &str, style: &str) -> Inline {
    Inline::Ref(Ref {
        key: key.to_string(),
        ref_kind: kind.into(),
        bookmark: None,
        style: style.into(),
        ..Default::default()
    })
}

fn numeric_bibliography() -> Block {
    Block::Bibliography(Bibliography {
        entries: Vec::new(),
        style: "numeric".into(),
    })
}

/// Raw LaTeX of a user env's `\begin` arguments (an optional first argument
/// falls back to its declared default).
fn env_arg_texts(node: &Node, env: &TcbEnv) -> Vec<String> {
    let args = argnlist(node);
    // args[: env.nargs] (a negative count slices from the end, as in Python)
    let take = if env.nargs >= 0 {
        (env.nargs as usize).min(args.len())
    } else {
        args.len().saturating_sub(env.nargs.unsigned_abs() as usize)
    };
    let mut texts: Vec<String> = Vec::new();
    for a in &args[..take] {
        let Some(a) = a else {
            texts.push(String::new());
            continue;
        };
        let v = pystr::strip(a.latex_verbatim());
        let first_ok = v.chars().next().is_none_or(|c| c == '{' || c == '[');
        let last_ok = v.chars().last().is_none_or(|c| c == '}' || c == ']');
        if first_ok && last_ok {
            texts.push(
                v.get(1..v.len().saturating_sub(1))
                    .unwrap_or("")
                    .to_string(),
            );
        } else {
            texts.push(v.to_string());
        }
    }
    if let Some(d) = &env.default {
        if texts.first().is_none_or(String::is_empty) {
            if texts.is_empty() {
                texts.push(d.clone());
            } else {
                texts[0] = d.clone();
            }
        }
    }
    texts
}

fn starts_upper(s: &str) -> bool {
    s.chars().next().is_some_and(char::is_uppercase)
}

fn upper_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}
