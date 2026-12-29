// SPDX-License-Identifier: MPL-2.0

//! Structural diff of two rendered HTML fragments.
//!
//! The diff is meant for rendered Markdown (and similar markup): instead of
//! showing a source diff, it compares the rendered DOM and marks added,
//! removed and changed blocks and words. The inputs must already be sanitized.

use std::collections::HashMap;
use std::fmt;
use std::sync::{LazyLock, OnceLock};
use std::time::{Duration, Instant};

use html5ever::interface::ExpandedName;
use html5ever::interface::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{Attribute, LocalName, Namespace, ParseOpts, QualName, parse_fragment};
use regex::Regex;
use similar::{Algorithm, DiffOp, capture_diff_slices_deadline};

use crate::markdown::markdown_to_sanitized_html_with_path;

const MAX_DIFF_TIME: Duration = Duration::from_secs(2);

const CLASS_ADDED: &str = "rich-diff-added";
const CLASS_REMOVED: &str = "rich-diff-removed";
const CLASS_CHANGED: &str = "rich-diff-changed";

const HTML_NS: &str = "http://www.w3.org/1999/xhtml";
const HTML_SPACE: &str = " \t\n\x0c\r";

/// Error returned when a rendered diff exceeds its compute budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmlDiffError {
    /// The diff took longer than the configured deadline.
    ContentTooLarge,
}

impl fmt::Display for HtmlDiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContentTooLarge => f.write_str("rendered diff is too large to compute"),
        }
    }
}

impl std::error::Error for HtmlDiffError {}

/// Diff two HTML fragments and return HTML with rich-diff markers.
///
/// Both inputs must already be sanitized.
///
/// # Errors
///
/// Returns [`HtmlDiffError::ContentTooLarge`] when the diff exceeds its time
/// budget.
pub fn html_diff_to_html(old_html: &str, new_html: &str) -> Result<String, HtmlDiffError> {
    render_html_diff(old_html, new_html, None)
}

/// Render two versions of a Markdown document to sanitized HTML and diff them.
///
/// # Errors
///
/// Returns [`HtmlDiffError::ContentTooLarge`] when the diff exceeds its time
/// budget.
pub fn markdown_diff_to_html(
    old_markdown: &str,
    new_markdown: &str,
    path_hint: Option<&str>,
) -> Result<String, HtmlDiffError> {
    let old_html = markdown_to_sanitized_html_with_path(old_markdown, path_hint);
    let new_html = markdown_to_sanitized_html_with_path(new_markdown, path_hint);
    html_diff_to_html(&old_html, &new_html)
}

fn render_html_diff(
    old_html: &str,
    new_html: &str,
    normalize_link: Option<&dyn Fn(&str) -> String>,
) -> Result<String, HtmlDiffError> {
    let mut dom = Dom::new();
    let old_nodes = parse_fragment_into(&mut dom, old_html);
    let new_nodes = parse_fragment_into(&mut dom, new_html);
    let deadline = Instant::now() + MAX_DIFF_TIME;
    let mut differ = Differ {
        dom,
        normalize_link,
        keys: HashMap::new(),
        deadline,
    };
    let blocks = differ.diff_blocks(&old_nodes, &new_nodes, false)?;
    let mut out = String::new();
    for block in blocks {
        let nodes = if let Some(class) = block.class {
            let suffix = match class {
                CLASS_ADDED => "added",
                CLASS_REMOVED => "removed",
                _ => "changed",
            };
            let wrapper = differ.new_element("div", &format!("rich-diff-block rich-diff-block-{suffix}"));
            differ.append_children(wrapper, &block.nodes);
            vec![wrapper]
        } else {
            block.nodes
        };
        differ.render_nodes(&nodes, &mut out);
    }
    if Instant::now() >= differ.deadline {
        return Err(HtmlDiffError::ContentTooLarge);
    }
    Ok(out)
}

type NodeId = usize;

#[derive(Clone)]
enum NodeKind {
    Document,
    Element {
        name: QualName,
        attrs: Vec<(QualName, String)>,
        template: Option<NodeId>,
    },
    Text(String),
    Comment(String),
    Doctype(String),
    ProcessingInstruction {
        target: String,
        data: String,
    },
}

#[derive(Clone)]
struct DomNode {
    kind: NodeKind,
    children: Vec<NodeId>,
    parent: Option<NodeId>,
}

struct Dom {
    nodes: Vec<DomNode>,
}

impl Dom {
    fn new() -> Self {
        Self {
            nodes: vec![DomNode {
                kind: NodeKind::Document,
                children: Vec::new(),
                parent: None,
            }],
        }
    }

    fn alloc(&mut self, kind: NodeKind) -> NodeId {
        let id = self.nodes.len();
        self.nodes.push(DomNode {
            kind,
            children: Vec::new(),
            parent: None,
        });
        id
    }

    fn detach(&mut self, node: NodeId) {
        if let Some(parent) = self.nodes[node].parent.take()
            && let Some(pos) = self.nodes[parent].children.iter().position(|&c| c == node)
        {
            self.nodes[parent].children.remove(pos);
        }
    }

    fn append_child(&mut self, parent: NodeId, child: NodeId) {
        if self.nodes[child].parent.is_some() {
            self.detach(child);
        }
        self.nodes[child].parent = Some(parent);
        self.nodes[parent].children.push(child);
    }

    fn collapse_text(&mut self, node: NodeId, text: &str) {
        if let NodeKind::Text(existing) = &mut self.nodes[node].kind {
            existing.push_str(text);
        }
    }

    fn tag(&self, node: NodeId) -> Option<&str> {
        match &self.nodes[node].kind {
            NodeKind::Element { name, .. } => Some(name.local.as_ref()),
            _ => None,
        }
    }

    fn is_same_tag(&self, node: NodeId, tag: &str) -> bool {
        self.tag(node) == Some(tag)
    }

    fn children_of(&self, node: NodeId) -> Vec<NodeId> {
        self.nodes[node].children.clone()
    }

    fn new_element(&mut self, tag: &str, class: &str) -> NodeId {
        self.alloc(NodeKind::Element {
            name: html_qual_name(tag),
            attrs: vec![(
                QualName::new(None, Namespace::from(""), LocalName::from("class")),
                class.to_string(),
            )],
            template: None,
        })
    }

    fn new_mark(&mut self, class: &str) -> NodeId {
        let tag = if class == CLASS_ADDED {
            "ins"
        } else if class == CLASS_REMOVED {
            "del"
        } else {
            "span"
        };
        self.new_element(tag, class)
    }

    fn attr_value(&self, node: NodeId, key: &str) -> String {
        if let NodeKind::Element { attrs, .. } = &self.nodes[node].kind {
            for (name, value) in attrs {
                if name.local.as_ref() == key {
                    return value.clone();
                }
            }
        }
        String::new()
    }

    fn clone_node(&mut self, node: NodeId, keep_ids: bool) -> NodeId {
        match self.nodes[node].kind.clone() {
            NodeKind::Text(text) => self.alloc(NodeKind::Text(text)),
            NodeKind::Element { name, mut attrs, .. } => {
                if !keep_ids {
                    attrs.retain(|(name, _)| name.local.as_ref() != "id");
                }
                self.alloc(NodeKind::Element {
                    name,
                    attrs,
                    template: None,
                })
            }
            NodeKind::Comment(text) => self.alloc(NodeKind::Comment(text)),
            NodeKind::Doctype(text) => self.alloc(NodeKind::Doctype(text)),
            NodeKind::ProcessingInstruction { target, data } => {
                self.alloc(NodeKind::ProcessingInstruction { target, data })
            }
            NodeKind::Document => self.alloc(NodeKind::Document),
        }
    }

    fn clone_tree(&mut self, node: NodeId, keep_ids: bool) -> NodeId {
        let cloned = self.clone_node(node, keep_ids);
        let children = self.nodes[node].children.clone();
        for child in children {
            let cloned_child = self.clone_tree(child, keep_ids);
            self.append_child(cloned, cloned_child);
        }
        cloned
    }
}

struct ArenaSink<'a> {
    dom: &'a mut Dom,
    document: NodeId,
}

impl TreeSink for ArenaSink<'_> {
    type Handle = NodeId;
    type Output = NodeId;

    fn finish(self) -> Self::Output {
        self.document
    }

    fn parse_error(&mut self, _msg: std::borrow::Cow<'static, str>) {}

    fn get_document(&mut self) -> Self::Handle {
        self.document
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> ExpandedName<'a> {
        static FALLBACK_NAME: LazyLock<QualName> = LazyLock::new(|| html_qual_name("div"));
        match &self.dom.nodes[*target].kind {
            NodeKind::Element { name, .. } => name.expanded(),
            _ => FALLBACK_NAME.expanded(),
        }
    }

    fn create_element(&mut self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> Self::Handle {
        let template = flags.template.then(|| self.dom.alloc(NodeKind::Document));
        let attrs = attrs
            .into_iter()
            .map(|attr| (attr.name, attr.value.to_string()))
            .collect();
        self.dom.alloc(NodeKind::Element { name, attrs, template })
    }

    fn create_comment(&mut self, text: StrTendril) -> Self::Handle {
        self.dom.alloc(NodeKind::Comment(text.to_string()))
    }

    fn create_pi(&mut self, target: StrTendril, data: StrTendril) -> Self::Handle {
        self.dom.alloc(NodeKind::ProcessingInstruction {
            target: target.to_string(),
            data: data.to_string(),
        })
    }

    fn append(&mut self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        match child {
            NodeOrText::AppendText(text) => {
                if let Some(&last) = self.dom.nodes[*parent].children.last()
                    && matches!(self.dom.nodes[last].kind, NodeKind::Text(_))
                {
                    self.dom.collapse_text(last, &text);
                    return;
                }
                let node = self.dom.alloc(NodeKind::Text(text.to_string()));
                self.dom.append_child(*parent, node);
            }
            NodeOrText::AppendNode(node) => self.dom.append_child(*parent, node),
        }
    }

    fn append_based_on_parent_node(
        &mut self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        if self.dom.nodes[*element].parent.is_some() {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(&mut self, name: StrTendril, public_id: StrTendril, system_id: StrTendril) {
        let doctype = format!("{name} {public_id} {system_id}");
        let node = self.dom.alloc(NodeKind::Doctype(doctype));
        let document = self.document;
        self.dom.append_child(document, node);
    }

    fn get_template_contents(&mut self, target: &Self::Handle) -> Self::Handle {
        if let NodeKind::Element {
            template: Some(node), ..
        } = &self.dom.nodes[*target].kind
        {
            return *node;
        }
        let node = self.dom.alloc(NodeKind::Document);
        if let NodeKind::Element { template, .. } = &mut self.dom.nodes[*target].kind {
            *template = Some(node);
        }
        node
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&mut self, _mode: QuirksMode) {}

    fn append_before_sibling(&mut self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        let Some(parent) = self.dom.nodes[*sibling].parent else {
            return;
        };
        let index = self.dom.nodes[parent]
            .children
            .iter()
            .position(|&child| child == *sibling)
            .unwrap_or(self.dom.nodes[parent].children.len());
        match new_node {
            NodeOrText::AppendText(text) => {
                let previous = index
                    .checked_sub(1)
                    .and_then(|pos| self.dom.nodes[parent].children.get(pos).copied());
                if let Some(previous_node) = previous
                    && matches!(self.dom.nodes[previous_node].kind, NodeKind::Text(_))
                {
                    self.dom.collapse_text(previous_node, &text);
                    return;
                }
                let node = self.dom.alloc(NodeKind::Text(text.to_string()));
                self.dom.nodes[node].parent = Some(parent);
                self.dom.nodes[parent].children.insert(index, node);
            }
            NodeOrText::AppendNode(node) => {
                self.dom.detach(node);
                self.dom.nodes[node].parent = Some(parent);
                self.dom.nodes[parent].children.insert(index, node);
            }
        }
    }

    fn add_attrs_if_missing(&mut self, target: &Self::Handle, attrs: Vec<Attribute>) {
        if let NodeKind::Element { attrs: existing, .. } = &mut self.dom.nodes[*target].kind {
            for attr in attrs {
                if !existing.iter().any(|(name, _)| name == &attr.name) {
                    existing.push((attr.name, attr.value.to_string()));
                }
            }
        }
    }

    fn remove_from_parent(&mut self, target: &Self::Handle) {
        self.dom.detach(*target);
    }

    fn reparent_children(&mut self, node: &Self::Handle, new_parent: &Self::Handle) {
        let children = std::mem::take(&mut self.dom.nodes[*node].children);
        for &child in &children {
            self.dom.nodes[child].parent = Some(*new_parent);
        }
        self.dom.nodes[*new_parent].children.extend(children);
    }
}

fn html_qual_name(tag: &str) -> QualName {
    QualName::new(None, Namespace::from(HTML_NS), LocalName::from(tag))
}

fn parse_fragment_into(dom: &mut Dom, input: &str) -> Vec<NodeId> {
    let document = dom.alloc(NodeKind::Document);
    let sink = ArenaSink { dom, document };
    let context = html_qual_name("body");
    let parsed = parse_fragment(sink, ParseOpts::default(), context, Vec::new()).one(input);
    let top = dom.children_of(parsed);
    if let [html] = top.as_slice()
        && dom.is_same_tag(*html, "html")
    {
        return dom.children_of(*html);
    }
    top
}

struct Differ<'a> {
    dom: Dom,
    normalize_link: Option<&'a dyn Fn(&str) -> String>,
    keys: HashMap<NodeId, String>,
    deadline: Instant,
}

#[derive(Clone)]
struct Unit {
    nodes: Vec<NodeId>,
    key: String,
}

struct BlockResult {
    nodes: Vec<NodeId>,
    class: Option<&'static str>,
}

#[derive(Clone)]
struct Token {
    text: String,
    atomic: Option<NodeId>,
    chain: Vec<NodeId>,
    sigs: Vec<String>,
    identity: String,
    full: String,
}

impl Token {
    fn key(&self) -> String {
        let mut key = self.sigs.concat();
        key.push_str(&self.full);
        key
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunKind {
    Equal,
    Delete,
    Insert,
}

#[derive(Clone, Copy)]
struct AlignOp {
    kind: RunKind,
    old: usize,
    new: usize,
}

#[derive(Clone, Copy)]
enum AlignRun {
    Equal {
        old_start: usize,
        new_start: usize,
        len: usize,
    },
    Change {
        old_start: usize,
        old_len: usize,
        new_start: usize,
        new_len: usize,
    },
}

fn tag_is_block(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "caption"
            | "colgroup"
            | "dd"
            | "details"
            | "div"
            | "dl"
            | "dt"
            | "figcaption"
            | "figure"
            | "footer"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

fn tag_is_atomic(tag: &str) -> bool {
    matches!(
        tag,
        "audio"
            | "br"
            | "canvas"
            | "details"
            | "embed"
            | "hr"
            | "iframe"
            | "img"
            | "input"
            | "kbd"
            | "math"
            | "object"
            | "picture"
            | "svg"
            | "video"
    )
}

fn tag_is_heading(tag: &str) -> bool {
    matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

fn tag_is_cell(tag: &str) -> bool {
    matches!(tag, "td" | "th")
}

fn is_space(text: &str) -> bool {
    text.trim_matches(|ch| HTML_SPACE.contains(ch)).is_empty()
}

fn is_word(text: &str) -> bool {
    text.chars()
        .next()
        .is_some_and(|ch| ch.is_alphabetic() || ch.is_numeric())
}

fn is_content(token: &Token) -> bool {
    token.atomic.is_some() || is_word(&token.text)
}

fn word_regexp() -> Option<&'static Regex> {
    static WORD_RE: OnceLock<Option<Regex>> = OnceLock::new();
    WORD_RE
        .get_or_init(|| {
            Regex::new(
                r"(?s)[\p{L}\p{N}\p{M}_]*\p{N}(?:[.,]\p{N}+)+|[\p{Han}\p{Hiragana}\p{Katakana}]|[\p{L}\p{N}\p{M}_]+|\s+|.",
            )
            .ok()
        })
        .as_ref()
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn align_keys(
    old_keys: &[String],
    new_keys: &[String],
    cleanup: bool,
    deadline: Instant,
) -> Result<Vec<AlignOp>, HtmlDiffError> {
    check_deadline(deadline)?;
    let mut runs: Vec<AlignRun> = Vec::new();
    if old_keys.is_empty() || new_keys.is_empty() {
        if !old_keys.is_empty() || !new_keys.is_empty() {
            runs.push(AlignRun::Change {
                old_start: 0,
                old_len: old_keys.len(),
                new_start: 0,
                new_len: new_keys.len(),
            });
        }
    } else {
        let ops = capture_diff_slices_deadline(Algorithm::Myers, old_keys, new_keys, Some(deadline));
        check_deadline(deadline)?;
        let mut pending: Option<(usize, usize, usize, usize)> = None;
        for op in ops {
            match op {
                DiffOp::Equal {
                    old_index,
                    new_index,
                    len,
                } => {
                    if let Some((old_start, new_start, old_len, new_len)) = pending.take() {
                        runs.push(AlignRun::Change {
                            old_start,
                            old_len,
                            new_start,
                            new_len,
                        });
                    }
                    if let Some(AlignRun::Equal {
                        old_start,
                        new_start,
                        len: prev_len,
                    }) = runs.last_mut()
                        && *old_start + *prev_len == old_index
                        && *new_start + *prev_len == new_index
                    {
                        *prev_len += len;
                        continue;
                    }
                    runs.push(AlignRun::Equal {
                        old_start: old_index,
                        new_start: new_index,
                        len,
                    });
                }
                DiffOp::Delete {
                    old_index,
                    old_len,
                    new_index,
                } => {
                    extend_change(&mut pending, old_index, new_index, old_len, 0);
                }
                DiffOp::Insert {
                    old_index,
                    new_index,
                    new_len,
                } => {
                    extend_change(&mut pending, old_index, new_index, 0, new_len);
                }
                DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    new_len,
                } => {
                    extend_change(&mut pending, old_index, new_index, old_len, new_len);
                }
            }
        }
        if let Some((old_start, new_start, old_len, new_len)) = pending {
            runs.push(AlignRun::Change {
                old_start,
                old_len,
                new_start,
                new_len,
            });
        }
    }
    if cleanup {
        cleanup_semantic(&mut runs, old_keys, new_keys);
    }
    check_deadline(deadline)?;
    Ok(expand_runs(&runs))
}

fn check_deadline(deadline: Instant) -> Result<(), HtmlDiffError> {
    if Instant::now() >= deadline {
        Err(HtmlDiffError::ContentTooLarge)
    } else {
        Ok(())
    }
}

impl Differ<'_> {
    fn new_element(&mut self, tag: &str, class: &str) -> NodeId {
        self.dom.alloc(NodeKind::Element {
            name: html_qual_name(tag),
            attrs: vec![(
                QualName::new(None, Namespace::from(""), LocalName::from("class")),
                class.to_string(),
            )],
            template: None,
        })
    }

    fn new_mark(&mut self, class: &str) -> NodeId {
        let tag = if class == CLASS_ADDED {
            "ins"
        } else if class == CLASS_REMOVED {
            "del"
        } else {
            "span"
        };
        self.new_element(tag, class)
    }

    fn append_child(&mut self, parent: NodeId, child: NodeId) {
        if self.dom.nodes[child].parent.is_some() {
            self.dom.detach(child);
        }
        self.dom.nodes[child].parent = Some(parent);
        self.dom.nodes[parent].children.push(child);
    }

    fn append_children(&mut self, parent: NodeId, children: &[NodeId]) {
        for &child in children {
            self.append_child(parent, child);
        }
    }

    fn child_nodes(&self, node: NodeId) -> Vec<NodeId> {
        self.dom.nodes[node].children.clone()
    }

    fn is_block(&self, node: NodeId) -> bool {
        self.dom.tag(node).is_some_and(tag_is_block)
    }

    fn is_cell(&self, node: NodeId) -> bool {
        self.dom.tag(node).is_some_and(tag_is_cell)
    }

    fn is_atomic(&self, node: NodeId) -> bool {
        let Some(tag) = self.dom.tag(node) else {
            return false;
        };
        let inline_code =
            tag == "code" && self.dom.nodes[node].parent.and_then(|parent| self.dom.tag(parent)) != Some("pre");
        let emoji = tag == "span" && self.attr_value(node, "class") == "emoji";
        tag_is_atomic(tag) || inline_code || emoji || self.is_client_rendered_code(node)
    }

    fn is_client_rendered_code(&self, node: NodeId) -> bool {
        let Some(tag) = self.dom.tag(node) else {
            return false;
        };
        match tag {
            "code" => {
                let classes = self.attr_value(node, "class");
                classes
                    .split_whitespace()
                    .any(|class| class == "language-math" || class == "language-mermaid")
            }
            "pre" | "div" => self.dom.nodes[node]
                .children
                .iter()
                .any(|&child| self.is_client_rendered_code(child)),
            _ => false,
        }
    }

    fn attr_value(&self, node: NodeId, key: &str) -> String {
        if let NodeKind::Element { attrs, .. } = &self.dom.nodes[node].kind {
            for (name, value) in attrs {
                if name.local.as_ref() == key {
                    return value.clone();
                }
            }
        }
        String::new()
    }

    fn add_class(&mut self, node: NodeId, class: &str) {
        if let NodeKind::Element { attrs, .. } = &mut self.dom.nodes[node].kind {
            for (name, value) in attrs.iter_mut() {
                if name.local.as_ref() == "class" {
                    let trimmed = value.trim();
                    if trimmed.is_empty() {
                        *value = class.to_string();
                    } else {
                        *value = format!("{trimmed} {class}");
                    }
                    return;
                }
            }
            attrs.push((
                QualName::new(None, Namespace::from(""), LocalName::from("class")),
                class.to_string(),
            ));
        }
    }

    fn same_kind(&self, old_node: NodeId, new_node: NodeId) -> bool {
        let Some(old_tag) = self.dom.tag(old_node) else {
            return false;
        };
        let Some(new_tag) = self.dom.tag(new_node) else {
            return false;
        };
        old_tag == new_tag
            || (tag_is_heading(old_tag) && tag_is_heading(new_tag))
            || (tag_is_cell(old_tag) && tag_is_cell(new_tag))
    }

    fn columns(&self, node: NodeId) -> usize {
        if self.dom.is_same_tag(node, "table")
            && let Some(row) = self.descendant_with_tag(node, "tr")
        {
            return self.columns(row);
        }
        self.dom.nodes[node]
            .children
            .iter()
            .filter(|&&child| self.is_cell(child))
            .count()
    }

    fn descendant_with_tag(&self, node: NodeId, tag: &str) -> Option<NodeId> {
        for &child in &self.dom.nodes[node].children {
            if self.dom.is_same_tag(child, tag) {
                return Some(child);
            }
            if let Some(found) = self.descendant_with_tag(child, tag) {
                return Some(found);
            }
        }
        None
    }

    fn is_blank(&self, nodes: &[NodeId]) -> bool {
        nodes
            .iter()
            .all(|&node| matches!(&self.dom.nodes[node].kind, NodeKind::Text(text) if is_space(text)))
    }

    fn normalize_space(&self, node: NodeId, text: &str) -> String {
        let mut parent = self.dom.nodes[node].parent;
        while let Some(current) = parent {
            if self.dom.is_same_tag(current, "pre") {
                return text.to_string();
            }
            parent = self.dom.nodes[current].parent;
        }
        let mut out = String::with_capacity(text.len());
        let mut in_whitespace = false;
        for ch in text.chars() {
            if ch.is_whitespace() {
                if !in_whitespace {
                    out.push(' ');
                    in_whitespace = true;
                }
            } else {
                out.push(ch);
                in_whitespace = false;
            }
        }
        out
    }

    fn attr_key(&self, key: &str, value: &str) -> String {
        if matches!(key, "href" | "src" | "srcset")
            && let Some(normalize) = self.normalize_link
        {
            return normalize(value);
        }
        value.to_string()
    }

    fn start_tag_key(&self, node: NodeId) -> String {
        let NodeKind::Element { name, attrs, .. } = &self.dom.nodes[node].kind else {
            return String::new();
        };
        let mut out = format!("<{}", name.local);
        for (attr_name, attr_value) in attrs {
            let key = attr_name.local.as_ref();
            if key == "id" || key == "data-source-position" {
                continue;
            }
            out.push(' ');
            out.push_str(key);
            out.push_str("=\"");
            out.push_str(&escape_html(&self.attr_key(key, attr_value)));
            out.push('"');
        }
        out.push('>');
        out
    }

    fn node_key(&mut self, node: NodeId) -> String {
        if let Some(key) = self.keys.get(&node) {
            return key.clone();
        }
        let kind = self.dom.nodes[node].kind.clone();
        let key = match kind {
            NodeKind::Text(text) => {
                let normalized = self.normalize_space(node, &text);
                escape_html(&normalized)
            }
            NodeKind::Element { name, .. } => {
                let mut out = self.start_tag_key(node);
                let children = self.dom.nodes[node].children.clone();
                for child in children {
                    out.push_str(&self.node_key(child));
                }
                out.push_str("</");
                out.push_str(name.local.as_ref());
                out.push('>');
                out
            }
            _ => String::new(),
        };
        self.keys.insert(node, key.clone());
        key
    }

    fn units(&mut self, nodes: &[NodeId]) -> Vec<Unit> {
        let mut units = Vec::new();
        let mut run: Vec<NodeId> = Vec::new();
        for &node in nodes {
            if matches!(self.dom.nodes[node].kind, NodeKind::Comment(_)) {
                continue;
            }
            if self.is_block(node) {
                if !run.is_empty() {
                    if !self.is_blank(&run) {
                        let mut key = String::new();
                        for &item in &run {
                            key.push_str(&self.node_key(item));
                        }
                        let key = key.trim_matches(|ch| HTML_SPACE.contains(ch)).to_string();
                        units.push(Unit {
                            nodes: std::mem::take(&mut run),
                            key,
                        });
                    } else {
                        run.clear();
                    }
                }
                units.push(Unit {
                    nodes: vec![node],
                    key: self.node_key(node),
                });
            } else {
                run.push(node);
            }
        }
        if !run.is_empty() && !self.is_blank(&run) {
            let mut key = String::new();
            for &item in &run {
                key.push_str(&self.node_key(item));
            }
            let key = key.trim_matches(|ch| HTML_SPACE.contains(ch)).to_string();
            units.push(Unit { nodes: run, key });
        }
        units
    }

    fn copy_block(&mut self, unit: &Unit, class: Option<&'static str>) -> BlockResult {
        let keep_ids = class != Some(CLASS_REMOVED);
        let nodes = unit.nodes.iter().map(|&node| self.clone_tree(node, keep_ids)).collect();
        BlockResult { nodes, class }
    }

    fn clone_node(&mut self, node: NodeId, keep_ids: bool) -> NodeId {
        match self.dom.nodes[node].kind.clone() {
            NodeKind::Text(text) => self.dom.alloc(NodeKind::Text(text)),
            NodeKind::Element { name, mut attrs, .. } => {
                if !keep_ids {
                    attrs.retain(|(name, _)| name.local.as_ref() != "id");
                }
                self.dom.alloc(NodeKind::Element {
                    name,
                    attrs,
                    template: None,
                })
            }
            NodeKind::Comment(text) => self.dom.alloc(NodeKind::Comment(text)),
            NodeKind::Doctype(text) => self.dom.alloc(NodeKind::Doctype(text)),
            NodeKind::ProcessingInstruction { target, data } => {
                self.dom.alloc(NodeKind::ProcessingInstruction { target, data })
            }
            NodeKind::Document => self.dom.alloc(NodeKind::Document),
        }
    }

    fn clone_tree(&mut self, node: NodeId, keep_ids: bool) -> NodeId {
        let cloned = self.clone_node(node, keep_ids);
        let children = self.dom.nodes[node].children.clone();
        for child in children {
            let cloned_child = self.clone_tree(child, keep_ids);
            self.append_child(cloned, cloned_child);
        }
        cloned
    }

    fn mark_block(&mut self, result: BlockResult) -> Vec<NodeId> {
        let Some(class) = result.class else {
            return result.nodes;
        };
        if class == CLASS_CHANGED {
            return result.nodes;
        }
        let Some(&first) = result.nodes.first() else {
            return result.nodes;
        };
        if !self.is_block(first) {
            let mark = self.new_mark(class);
            self.append_children(mark, &result.nodes);
            return vec![mark];
        }
        if self.is_atomic(first) {
            let wrapper = self.new_element("div", class);
            self.append_children(wrapper, &result.nodes);
            return vec![wrapper];
        }
        self.add_class(first, class);
        result.nodes
    }

    fn diff_blocks(
        &mut self,
        old_nodes: &[NodeId],
        new_nodes: &[NodeId],
        by_kind: bool,
    ) -> Result<Vec<BlockResult>, HtmlDiffError> {
        check_deadline(self.deadline)?;
        let old_units = self.units(old_nodes);
        let new_units = self.units(new_nodes);
        let mut out = Vec::new();
        let mut removed: Vec<Unit> = Vec::new();
        let mut added: Vec<Unit> = Vec::new();
        if by_kind {
            removed.clone_from(&old_units);
            added.clone_from(&new_units);
            self.flush_units(&mut removed, &mut added, true, &mut out)?;
        } else {
            let old_keys: Vec<String> = old_units.iter().map(|unit| unit.key.clone()).collect();
            let new_keys: Vec<String> = new_units.iter().map(|unit| unit.key.clone()).collect();
            for op in align_keys(&old_keys, &new_keys, false, self.deadline)? {
                match op.kind {
                    RunKind::Equal => {
                        self.flush_units(&mut removed, &mut added, false, &mut out)?;
                        out.push(self.copy_block(&new_units[op.new], None));
                    }
                    RunKind::Delete => removed.push(old_units[op.old].clone()),
                    RunKind::Insert => added.push(new_units[op.new].clone()),
                }
            }
            self.flush_units(&mut removed, &mut added, false, &mut out)?;
        }
        Ok(out)
    }

    fn flush_units(
        &mut self,
        removed: &mut Vec<Unit>,
        added: &mut Vec<Unit>,
        by_kind: bool,
        out: &mut Vec<BlockResult>,
    ) -> Result<(), HtmlDiffError> {
        let pairs = self.pair_units(removed, added, by_kind)?;
        let mut r = 0;
        let mut a = 0;
        let emit_until = |differ: &mut Self,
                          removed: &[Unit],
                          added: &[Unit],
                          out: &mut Vec<BlockResult>,
                          r: &mut usize,
                          a: &mut usize,
                          removed_end: usize,
                          added_end: usize| {
            while *r < removed_end {
                out.push(differ.copy_block(&removed[*r], Some(CLASS_REMOVED)));
                *r += 1;
            }
            while *a < added_end {
                out.push(differ.copy_block(&added[*a], Some(CLASS_ADDED)));
                *a += 1;
            }
        };
        for (pair_r, pair_a) in pairs {
            emit_until(self, removed, added, out, &mut r, &mut a, pair_r, pair_a);
            let blocks = self.diff_unit(&removed[r], &added[a])?;
            out.extend(blocks);
            r += 1;
            a += 1;
        }
        emit_until(self, removed, added, out, &mut r, &mut a, removed.len(), added.len());
        removed.clear();
        added.clear();
        Ok(())
    }

    fn pair_units(
        &mut self,
        removed: &[Unit],
        added: &[Unit],
        by_kind: bool,
    ) -> Result<Vec<(usize, usize)>, HtmlDiffError> {
        if removed.is_empty() || added.is_empty() {
            return Ok(Vec::new());
        }
        if removed.len() == 1 && added.len() == 1 {
            return Ok(vec![(0, 0)]);
        }
        if by_kind {
            let mut pairs = Vec::new();
            let mut next = 0;
            for (i, removed_unit) in removed.iter().enumerate() {
                if let Some(offset) = added[next..]
                    .iter()
                    .position(|added_unit| self.same_kind(removed_unit.nodes[0], added_unit.nodes[0]))
                {
                    pairs.push((i, next + offset));
                    next += offset + 1;
                }
            }
            return Ok(pairs);
        }
        let (old_contents, old_owners) = self.contents(removed);
        let (new_contents, new_owners) = self.contents(added);
        let mut shared: Vec<((usize, usize), usize)> = Vec::new();
        for op in align_keys(&old_contents, &new_contents, false, self.deadline)? {
            if op.kind != RunKind::Equal {
                continue;
            }
            let pair = (old_owners[op.old], new_owners[op.new]);
            if let Some(last) = shared.last_mut()
                && last.0 == pair
            {
                last.1 += 1;
                continue;
            }
            shared.push((pair, 1));
        }
        let mut pairs: Vec<(usize, usize)> = Vec::new();
        let mut best_count = 0usize;
        for (pair, count) in shared {
            if let Some(last) = pairs.last_mut() {
                if last.0 == pair.0 && count > best_count {
                    last.1 = pair.1;
                    best_count = count;
                } else if last.0 != pair.0 && pair.1 > last.1 {
                    pairs.push(pair);
                    best_count = count;
                }
            } else {
                pairs.push(pair);
                best_count = count;
            }
        }
        Ok(pairs)
    }

    fn contents(&mut self, units: &[Unit]) -> (Vec<String>, Vec<usize>) {
        let mut keys = Vec::new();
        let mut owners = Vec::new();
        for (owner, unit) in units.iter().enumerate() {
            for token in self.tokenize(&unit.nodes, false) {
                if is_content(&token) {
                    keys.push(token.identity);
                    owners.push(owner);
                }
            }
        }
        (keys, owners)
    }

    fn diff_unit(&mut self, old_unit: &Unit, new_unit: &Unit) -> Result<Vec<BlockResult>, HtmlDiffError> {
        let replace = |differ: &mut Self| {
            Ok(vec![
                differ.copy_block(old_unit, Some(CLASS_REMOVED)),
                differ.copy_block(new_unit, Some(CLASS_ADDED)),
            ])
        };
        if old_unit.key == new_unit.key {
            return Ok(vec![self.copy_block(new_unit, None)]);
        }
        let old_node = old_unit.nodes[0];
        let new_node = new_unit.nodes[0];
        if !self.is_block(old_node) || !self.is_block(new_node) {
            let old_content = self.paragraph_content(old_unit);
            let new_content = self.paragraph_content(new_unit);
            let (Some(old_content), Some(new_content)) = (old_content, new_content) else {
                return replace(self);
            };
            let (mut nodes, common, changed) = self.diff_inline(&old_content, &new_content)?;
            if !common {
                return replace(self);
            }
            if self.is_block(new_node) {
                let wrapper = self.clone_node(new_node, true);
                self.append_children(wrapper, &nodes);
                nodes = vec![wrapper];
            }
            return Ok(vec![BlockResult {
                nodes,
                class: changed.then_some(CLASS_CHANGED),
            }]);
        }

        let is_grid = self.dom.is_same_tag(new_node, "table") || self.dom.is_same_tag(new_node, "tr");
        if !self.same_kind(old_node, new_node)
            || self.is_atomic(old_node)
            || self.is_atomic(new_node)
            || (is_grid && self.columns(old_node) != self.columns(new_node))
        {
            return replace(self);
        }
        let ret = self.clone_node(new_node, true);
        let mut changed = self.start_tag_key(old_node) != self.start_tag_key(new_node);
        if changed {
            self.add_class(ret, CLASS_CHANGED);
        }
        let old_children = self.child_nodes(old_node);
        let new_children = self.child_nodes(new_node);
        let any_block = old_children
            .iter()
            .chain(new_children.iter())
            .any(|&child| self.is_block(child));
        if any_block {
            let results = self.diff_blocks(&old_children, &new_children, is_grid)?;
            for result in results {
                changed = changed || result.class.is_some();
                let marked = self.mark_block(result);
                self.append_children(ret, &marked);
            }
        } else if self.dom.is_same_tag(new_node, "pre") {
            let (nodes, lines_changed) = self.diff_lines(&old_children, &new_children)?;
            changed = changed || lines_changed;
            self.append_children(ret, &nodes);
        } else {
            let (nodes, common, inline_changed) = self.diff_inline(&old_children, &new_children)?;
            if !common && !self.is_cell(new_node) {
                return replace(self);
            }
            changed = changed || inline_changed;
            self.append_children(ret, &nodes);
        }
        Ok(vec![BlockResult {
            nodes: vec![ret],
            class: changed.then_some(CLASS_CHANGED),
        }])
    }

    fn paragraph_content(&self, unit: &Unit) -> Option<Vec<NodeId>> {
        let first = *unit.nodes.first()?;
        if !self.is_block(first) {
            return Some(unit.nodes.clone());
        }
        if self.dom.is_same_tag(first, "p") {
            return Some(self.child_nodes(first));
        }
        None
    }

    fn walk_token(
        &mut self,
        node: NodeId,
        lines: bool,
        chain: &mut Vec<NodeId>,
        sigs: &mut Vec<String>,
        out: &mut Vec<Token>,
    ) {
        match self.dom.nodes[node].kind.clone() {
            NodeKind::Text(text) => {
                let parts: Vec<String> = if lines {
                    text.split_inclusive('\n').map(ToString::to_string).collect()
                } else if let Some(regexp) = word_regexp() {
                    regexp.find_iter(&text).map(|part| part.as_str().to_string()).collect()
                } else {
                    text.chars().map(|ch| ch.to_string()).collect()
                };
                for part in parts {
                    let normalized = if !lines && is_space(&part) { " " } else { part.as_str() };
                    let identity = format!("\0{normalized}");
                    out.push(Token {
                        text: part,
                        atomic: None,
                        chain: chain.clone(),
                        sigs: sigs.clone(),
                        identity: identity.clone(),
                        full: identity,
                    });
                }
            }
            NodeKind::Element { .. } => {
                let children = self.dom.nodes[node].children.clone();
                if self.is_atomic(node) || children.is_empty() {
                    let full = format!("\u{1}{}", self.node_key(node));
                    let identity = match self.dom.tag(node) {
                        Some("img") => format!("\u{1}img {}", self.attr_key("src", &self.attr_value(node, "src"))),
                        Some("input") => {
                            format!("\u{1}input {}", self.attr_key("type", &self.attr_value(node, "type")))
                        }
                        _ => full.clone(),
                    };
                    out.push(Token {
                        text: String::new(),
                        atomic: Some(node),
                        chain: chain.clone(),
                        sigs: sigs.clone(),
                        identity,
                        full,
                    });
                } else {
                    let sig = self.start_tag_key(node);
                    chain.push(node);
                    sigs.push(sig);
                    for child in children {
                        self.walk_token(child, lines, chain, sigs, out);
                    }
                    chain.pop();
                    sigs.pop();
                }
            }
            _ => {}
        }
    }

    fn tokenize(&mut self, nodes: &[NodeId], lines: bool) -> Vec<Token> {
        let mut out = Vec::new();
        let mut chain = Vec::new();
        let mut sigs = Vec::new();
        for &node in nodes {
            self.walk_token(node, lines, &mut chain, &mut sigs, &mut out);
        }
        out
    }

    fn trim_space(mut tokens: Vec<Token>) -> Vec<Token> {
        let is_space_token = |token: &Token| token.atomic.is_none() && is_space(&token.text);
        while tokens.first().is_some_and(is_space_token) {
            tokens.remove(0);
        }
        while tokens.last().is_some_and(is_space_token) {
            tokens.pop();
        }
        tokens
    }

    fn diff_inline(
        &mut self,
        old_nodes: &[NodeId],
        new_nodes: &[NodeId],
    ) -> Result<(Vec<NodeId>, bool, bool), HtmlDiffError> {
        let old_tokens = Self::trim_space(self.tokenize(old_nodes, false));
        let new_tokens = Self::trim_space(self.tokenize(new_nodes, false));
        let old_keys: Vec<String> = old_tokens.iter().map(Token::key).collect();
        let new_keys: Vec<String> = new_tokens.iter().map(Token::key).collect();
        let deadline = self.deadline;
        let old_ops = align_keys(&old_keys, &new_keys, true, deadline)?;
        let mut builder = InlineBuilder::new(&mut self.dom);
        let mut common = false;
        let mut changed = false;
        let mut removed: Vec<&Token> = Vec::new();
        let mut added: Vec<&Token> = Vec::new();

        for op in old_ops {
            match op.kind {
                RunKind::Equal => {
                    builder.flush_changed(&mut removed, &mut added, &mut common, &mut changed, deadline)?;
                    let new_token = &new_tokens[op.new];
                    common = common || is_content(new_token);
                    builder.add(Some(&old_tokens[op.old]), Some(new_token), None);
                }
                RunKind::Delete => removed.push(&old_tokens[op.old]),
                RunKind::Insert => added.push(&new_tokens[op.new]),
            }
        }
        builder.flush_changed(&mut removed, &mut added, &mut common, &mut changed, deadline)?;
        Ok((builder.finish(), common, changed))
    }

    fn diff_lines(&mut self, old_nodes: &[NodeId], new_nodes: &[NodeId]) -> Result<(Vec<NodeId>, bool), HtmlDiffError> {
        let (old_lines, old_keys) = self.lines(old_nodes);
        let (new_lines, new_keys) = self.lines(new_nodes);
        let ops = align_keys(&old_keys, &new_keys, false, self.deadline)?;
        let mut builder = InlineBuilder::new(&mut self.dom);
        let mut changed = false;
        for op in ops {
            changed = changed || op.kind != RunKind::Equal;
            if op.kind == RunKind::Delete {
                for token in &old_lines[op.old] {
                    builder.add(Some(token), None, Some(CLASS_REMOVED));
                }
            } else {
                let class = if op.kind == RunKind::Insert {
                    Some(CLASS_ADDED)
                } else {
                    None
                };
                for token in &new_lines[op.new] {
                    builder.add(None, Some(token), class);
                }
            }
        }
        Ok((builder.finish(), changed))
    }

    fn lines(&mut self, nodes: &[NodeId]) -> (Vec<Vec<Token>>, Vec<String>) {
        let tokens = self.tokenize(nodes, true);
        let mut lines = Vec::new();
        let mut keys = Vec::new();
        let mut key = String::new();
        let mut start = 0;
        for (i, token) in tokens.iter().enumerate() {
            if token.atomic.is_none() {
                key.push_str(&token.text);
            } else {
                key.push_str(&token.identity);
            }
            if token.text.ends_with('\n') || i + 1 == tokens.len() {
                lines.push(tokens[start..=i].to_vec());
                keys.push(std::mem::take(&mut key));
                start = i + 1;
            }
        }
        (lines, keys)
    }

    fn render_nodes(&self, nodes: &[NodeId], out: &mut String) {
        for &node in nodes {
            self.render_node(node, out);
        }
    }

    fn render_node(&self, node: NodeId, out: &mut String) {
        match &self.dom.nodes[node].kind {
            NodeKind::Document => {
                let children = self.dom.nodes[node].children.clone();
                self.render_nodes(&children, out);
            }
            NodeKind::Text(text) => out.push_str(&escape_text(text)),
            NodeKind::Comment(text) => {
                out.push_str("<!--");
                out.push_str(text);
                out.push_str("-->");
            }
            NodeKind::Doctype(text) => {
                out.push_str("<!DOCTYPE ");
                out.push_str(text);
                out.push('>');
            }
            NodeKind::ProcessingInstruction { target, data } => {
                out.push_str("<?");
                out.push_str(target);
                if !data.is_empty() {
                    out.push(' ');
                    out.push_str(data);
                }
                out.push('>');
            }
            NodeKind::Element { name, attrs, .. } => {
                let tag = name.local.as_ref();
                out.push('<');
                out.push_str(tag);
                for (attr_name, value) in attrs {
                    out.push(' ');
                    out.push_str(attr_name.local.as_ref());
                    out.push_str("=\"");
                    out.push_str(&escape_html(value));
                    out.push('"');
                }
                if is_void_tag(tag) {
                    out.push_str("/>");
                    return;
                }
                out.push('>');
                let children = self.dom.nodes[node].children.clone();
                self.render_nodes(&children, out);
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
            }
        }
    }
}

fn extend_change(
    pending: &mut Option<(usize, usize, usize, usize)>,
    old_start: usize,
    new_start: usize,
    old_len: usize,
    new_len: usize,
) {
    if let Some((_, _, current_old, current_new)) = pending {
        *current_old += old_len;
        *current_new += new_len;
    } else {
        *pending = Some((old_start, new_start, old_len, new_len));
    }
}

fn cleanup_semantic(runs: &mut Vec<AlignRun>, old_keys: &[String], new_keys: &[String]) {
    let mut i = 0;
    while i < runs.len() {
        if let AlignRun::Equal { len, .. } = runs[i]
            && i > 0
            && i + 1 < runs.len()
            && let (
                AlignRun::Change {
                    old_start: before_old,
                    old_len: before_old_len,
                    new_start: before_new,
                    new_len: before_new_len,
                },
                AlignRun::Change {
                    old_len: after_old_len,
                    new_len: after_new_len,
                    ..
                },
            ) = (runs[i - 1], runs[i + 1])
            && len <= before_old_len.max(before_new_len)
            && len <= after_old_len.max(after_new_len)
        {
            runs[i - 1] = AlignRun::Change {
                old_start: before_old,
                old_len: before_old_len + len + after_old_len,
                new_start: before_new,
                new_len: before_new_len + len + after_new_len,
            };
            runs.drain(i..=i + 1);
            i = i.saturating_sub(2);
            continue;
        }
        i += 1;
    }
    let mut i = 0;
    while i < runs.len() {
        if let AlignRun::Change {
            old_start,
            old_len,
            new_start,
            new_len,
        } = runs[i]
            && old_len > 0
            && new_len > 0
        {
            let old_slice = &old_keys[old_start..old_start + old_len];
            let new_slice = &new_keys[new_start..new_start + new_len];
            let overlap1 = common_overlap(old_slice, new_slice);
            let overlap2 = common_overlap(new_slice, old_slice);
            let overlap = if overlap1 >= overlap2 {
                if overlap1 > 0 && (overlap1 * 2 >= old_len || overlap1 * 2 >= new_len) {
                    Some((true, overlap1))
                } else {
                    None
                }
            } else if overlap2 > 0 && (overlap2 * 2 >= old_len || overlap2 * 2 >= new_len) {
                Some((false, overlap2))
            } else {
                None
            };
            if let Some((from_old, overlap_len)) = overlap {
                let mut replacement = Vec::new();
                if from_old {
                    let old_rem = old_len - overlap_len;
                    if old_rem > 0 {
                        replacement.push(AlignRun::Change {
                            old_start,
                            old_len: old_rem,
                            new_start,
                            new_len: 0,
                        });
                    }
                    replacement.push(AlignRun::Equal {
                        old_start: old_start + old_rem,
                        new_start,
                        len: overlap_len,
                    });
                    let new_rem = new_len - overlap_len;
                    if new_rem > 0 {
                        replacement.push(AlignRun::Change {
                            old_start: old_start + old_len,
                            old_len: 0,
                            new_start: new_start + overlap_len,
                            new_len: new_rem,
                        });
                    }
                } else {
                    let new_rem = new_len - overlap_len;
                    if new_rem > 0 {
                        replacement.push(AlignRun::Change {
                            old_start,
                            old_len: 0,
                            new_start,
                            new_len: new_rem,
                        });
                    }
                    replacement.push(AlignRun::Equal {
                        old_start,
                        new_start: new_start + new_rem,
                        len: overlap_len,
                    });
                    let old_rem = old_len - overlap_len;
                    if old_rem > 0 {
                        replacement.push(AlignRun::Change {
                            old_start: old_start + overlap_len,
                            old_len: old_rem,
                            new_start: new_start + new_len,
                            new_len: 0,
                        });
                    }
                }
                let replacement_len = replacement.len();
                runs.splice(i..=i, replacement);
                i += replacement_len;
                continue;
            }
        }
        i += 1;
    }
}

fn common_overlap(a: &[String], b: &[String]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let max_len = a.len().min(b.len());
    let pattern = &b[..max_len];
    let mut lps = vec![0usize; pattern.len()];
    let mut len = 0;
    for i in 1..pattern.len() {
        while len > 0 && pattern[i] != pattern[len] {
            len = lps[len - 1];
        }
        if pattern[i] == pattern[len] {
            len += 1;
            lps[i] = len;
        }
    }
    let mut matched = 0;
    for token in a {
        while matched > 0 && (matched == pattern.len() || &pattern[matched] != token) {
            matched = lps[matched - 1];
        }
        if matched < pattern.len() && &pattern[matched] == token {
            matched += 1;
        }
    }
    matched
}

fn expand_runs(runs: &[AlignRun]) -> Vec<AlignOp> {
    let mut ops = Vec::new();
    for run in runs {
        match *run {
            AlignRun::Equal {
                old_start,
                new_start,
                len,
            } => {
                for offset in 0..len {
                    ops.push(AlignOp {
                        kind: RunKind::Equal,
                        old: old_start + offset,
                        new: new_start + offset,
                    });
                }
            }
            AlignRun::Change {
                old_start,
                old_len,
                new_start,
                new_len,
            } => {
                for offset in 0..old_len {
                    ops.push(AlignOp {
                        kind: RunKind::Delete,
                        old: old_start + offset,
                        new: 0,
                    });
                }
                for offset in 0..new_len {
                    ops.push(AlignOp {
                        kind: RunKind::Insert,
                        old: 0,
                        new: new_start + offset,
                    });
                }
            }
        }
    }
    ops
}

struct OpenElement {
    node: NodeId,
    sig: String,
    sources: [Option<NodeId>; 2],
}

struct InlineBuilder<'a> {
    dom: &'a mut Dom,
    root: NodeId,
    stack: Vec<OpenElement>,
    mark: Option<NodeId>,
    text: Option<NodeId>,
    text_buf: String,
}

impl<'a> InlineBuilder<'a> {
    fn new(dom: &'a mut Dom) -> Self {
        let root = dom.alloc(NodeKind::Document);
        Self {
            dom,
            root,
            stack: Vec::new(),
            mark: None,
            text: None,
            text_buf: String::new(),
        }
    }

    fn flush_changed(
        &mut self,
        removed: &mut Vec<&Token>,
        added: &mut Vec<&Token>,
        common: &mut bool,
        changed: &mut bool,
        deadline: Instant,
    ) -> Result<(), HtmlDiffError> {
        if removed.is_empty() && added.is_empty() {
            return Ok(());
        }
        let old_ids: Vec<String> = removed.iter().map(|token| token.identity.clone()).collect();
        let new_ids: Vec<String> = added.iter().map(|token| token.identity.clone()).collect();
        let ops = align_keys(&old_ids, &new_ids, true, deadline)?;
        for op in ops {
            match op.kind {
                RunKind::Equal => {
                    let token = added[op.new];
                    *common = *common || is_content(token);
                    self.add(None, Some(token), Some(CLASS_CHANGED));
                }
                RunKind::Delete => {
                    self.add(Some(removed[op.old]), None, Some(CLASS_REMOVED));
                }
                RunKind::Insert => {
                    self.add(None, Some(added[op.new]), Some(CLASS_ADDED));
                }
            }
        }
        *changed = *changed || !removed.is_empty() || !added.is_empty();
        removed.clear();
        added.clear();
        Ok(())
    }

    fn parent(&self) -> NodeId {
        self.stack.last().map_or(self.root, |element| element.node)
    }

    fn flush_text(&mut self) {
        if let Some(text_node) = self.text.take() {
            if let NodeKind::Text(text) = &mut self.dom.nodes[text_node].kind {
                text.push_str(&self.text_buf);
            }
            self.text_buf.clear();
        }
    }

    fn add(&mut self, old_token: Option<&Token>, new_token: Option<&Token>, class: Option<&str>) {
        let sides = [old_token, new_token];
        let Some(token) = new_token.or(old_token) else {
            return;
        };
        let is_open = |stack: &[OpenElement], index: usize| {
            let element = &stack[index];
            for (side, side_token) in sides.iter().enumerate() {
                if let Some(side_token) = side_token
                    && let Some(source) = element.sources[side]
                    && side_token.chain.get(index) != Some(&source)
                {
                    return false;
                }
            }
            element.sig == token.sigs[index]
        };
        let mut common = 0;
        while common < self.stack.len() && common < token.sigs.len() && is_open(&self.stack, common) {
            common += 1;
        }
        self.stack.truncate(common);
        for i in common..token.chain.len() {
            let element = self.dom.clone_node(token.chain[i], new_token.is_some());
            let parent = self.parent();
            self.dom.append_child(parent, element);
            self.stack.push(OpenElement {
                node: element,
                sig: token.sigs[i].clone(),
                sources: [None, None],
            });
        }
        for i in 0..self.stack.len() {
            if i < common
                && new_token.is_some()
                && self.stack[i].sources[1].is_none()
                && let Some(new_token) = new_token
                && let Some(&source) = new_token.chain.get(i)
            {
                let attrs = match &self.dom.nodes[source].kind {
                    NodeKind::Element { attrs, .. } => attrs.clone(),
                    _ => Vec::new(),
                };
                if let NodeKind::Element { attrs: target, .. } = &mut self.dom.nodes[self.stack[i].node].kind {
                    *target = attrs;
                }
            }
            for (side, side_token) in sides.iter().enumerate() {
                if let Some(side_token) = side_token
                    && let Some(&source) = side_token.chain.get(i)
                {
                    self.stack[i].sources[side] = Some(source);
                }
            }
        }

        let mut target = self.parent();
        if let Some(class) = class {
            let need_new_mark = match self.mark {
                None => true,
                Some(mark) => {
                    let last = self.dom.nodes[target].children.last().copied();
                    last != Some(mark) || self.dom.attr_value(mark, "class") != class
                }
            };
            if need_new_mark {
                let mark = self.dom.new_mark(class);
                self.dom.append_child(target, mark);
                self.mark = Some(mark);
            }
            if let Some(mark) = self.mark {
                target = mark;
            }
        }
        if let Some(atomic) = token.atomic {
            let copied = self.dom.clone_tree(atomic, new_token.is_some());
            self.dom.append_child(target, copied);
            return;
        }
        let need_text = match self.text {
            None => true,
            Some(text_node) => self.dom.nodes[target].children.last().copied() != Some(text_node),
        };
        if need_text {
            self.flush_text();
            let text_node = self.dom.alloc(NodeKind::Text(String::new()));
            self.dom.append_child(target, text_node);
            self.text = Some(text_node);
        }
        self.text_buf.push_str(&token.text);
    }

    fn finish(mut self) -> Vec<NodeId> {
        self.flush_text();
        let children = self.dom.children_of(self.root);
        for &child in &children {
            self.dom.nodes[child].parent = None;
        }
        self.dom.nodes[self.root].children.clear();
        children
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADD: &str = "class=\"rich-diff-added\"";
    const DEL: &str = "class=\"rich-diff-removed\"";
    const CHANGED: &str = "class=\"rich-diff-changed\"";
    const BLOCK_ADDED: &str = "<div class=\"rich-diff-block rich-diff-block-added\">";
    const BLOCK_REMOVED: &str = "<div class=\"rich-diff-block rich-diff-block-removed\">";
    const BLOCK_CHANGED: &str = "<div class=\"rich-diff-block rich-diff-block-changed\">";

    fn diff(old: &str, new: &str) -> String {
        match html_diff_to_html(old, new) {
            Ok(html) => html,
            Err(err) => panic!("unexpected diff error: {err}"),
        }
    }

    fn diff_normalized(old: &str, new: &str) -> String {
        let normalize = |link: &str| link.replace("old-sha", "").replace("new-sha", "");
        match render_html_diff(old, new, Some(&normalize)) {
            Ok(html) => html,
            Err(err) => panic!("unexpected diff error: {err}"),
        }
    }

    #[test]
    fn words_and_version_numbers() {
        let old = "<p>The quick brown fox needs Go 1.24 or newer.</p>";
        let new = "<p>The quick red fox needs Go 1.25 or newer.</p>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_CHANGED}<p>The quick <del {DEL}>brown</del><ins {ADD}>red</ins> fox needs Go <del {DEL}>1.24</del><ins {ADD}>1.25</ins> or newer.</p></div>"
            )
        );
    }

    #[test]
    fn reflowed_text_is_unchanged() {
        let old = "<p>one two\nthree</p>";
        let new = "<p>one\ntwo three</p>";
        assert_eq!(diff(old, new), "<p>one\ntwo three</p>");
    }

    #[test]
    fn formatting_and_link_target_change() {
        let old = "<p>Some bold text, see <a href=\"/old\">the docs</a>.</p>";
        let new = "<p>Some <strong>bold</strong> text, see <a href=\"/new\">the docs</a>.</p>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_CHANGED}<p>Some <strong><span {CHANGED}>bold</span></strong> text, see <a href=\"/new\"><span {CHANGED}>the docs</span></a>.</p></div>"
            )
        );
    }

    #[test]
    fn equal_siblings_are_not_merged() {
        let old = "<p><em>A</em><em>B</em><em>C</em> x</p>";
        let new = "<p><em>A</em><em>C</em><em>D</em> x</p>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_CHANGED}<p><em>A</em><em><del {DEL}>B</del></em><em>C</em><em><ins {ADD}>D</ins></em> x</p></div>"
            )
        );
    }

    #[test]
    fn atomic_inline_code_and_emoji() {
        let old = "<p>Call <code>foo(1)</code> <span class=\"emoji\">\u{1F1FA}\u{1F1F8}</span></p>";
        let new = "<p>Call <code>bar(1)</code> <span class=\"emoji\">\u{1F1FA}\u{1F1E6}</span></p>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_CHANGED}<p>Call <del {DEL}><code>foo(1)</code> <span class=\"emoji\">\u{1F1FA}\u{1F1F8}</span></del><ins {ADD}><code>bar(1)</code> <span class=\"emoji\">\u{1F1FA}\u{1F1E6}</span></ins></p></div>"
            )
        );
    }

    #[test]
    fn checkbox_and_image_alt_change_in_place() {
        let old =
            "<ul><li><input type=\"checkbox\"/>task <img src=\"/media/commit/old-sha/x.png\" alt=\"x\"></li></ul>";
        let new = "<ul><li><input type=\"checkbox\" checked=\"\"/>task <img src=\"/media/commit/new-sha/x.png\" alt=\"y\"></li></ul>";
        assert_eq!(
            diff_normalized(old, new),
            format!(
                "{BLOCK_CHANGED}<ul><li><span {CHANGED}><input type=\"checkbox\" checked=\"\"/></span>task <span {CHANGED}><img src=\"/media/commit/new-sha/x.png\" alt=\"y\"/></span></li></ul></div>"
            )
        );
    }

    #[test]
    fn no_common_words_replace_paragraph() {
        let old = "<p>alpha beta.</p>";
        let new = "<p>gamma delta.</p>";
        assert_eq!(
            diff(old, new),
            format!("{BLOCK_REMOVED}<p>alpha beta.</p></div>{BLOCK_ADDED}<p>gamma delta.</p></div>")
        );
    }

    #[test]
    fn inserted_paragraph_before_edited() {
        let old = "<p>Install npm.</p><p>Build it.</p>";
        let new = "<p>Requires Node.</p><p>Install pnpm.</p><p>Build it.</p>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_ADDED}<p>Requires Node.</p></div>{BLOCK_CHANGED}<p>Install <del {DEL}>npm</del><ins {ADD}>pnpm</ins>.</p></div><p>Build it.</p>"
            )
        );
    }

    #[test]
    fn heading_level_changed() {
        let old = "<h2 id=\"install\">Install</h2>";
        let new = "<h3 id=\"install\">Install</h3>";
        assert_eq!(
            diff(old, new),
            format!("{BLOCK_CHANGED}<h3 id=\"install\" {CHANGED}>Install</h3></div>")
        );
    }

    #[test]
    fn block_tag_changed_and_removed_copy_has_no_id() {
        let old = "<h2 id=\"intro\">Intro <a id=\"anchor\" href=\"#x\">x</a></h2>";
        let new = "<p>Intro <a id=\"anchor\" href=\"#x\">x</a></p>";
        let output = diff(old, new);
        assert!(output.starts_with(BLOCK_REMOVED));
        assert!(output.contains(&format!(
            "{BLOCK_ADDED}<p>Intro <a id=\"anchor\" href=\"#x\">x</a></p></div>"
        )));
        assert!(!output.contains("<h2 id=\"intro\""));
        assert!(!output.contains("<a id=\"anchor\" href=\"#x\">x</a></h2>"));
    }

    #[test]
    fn reordered_paragraphs() {
        let old = "<p>one</p><p>two</p><p>three</p>";
        let new = "<p>three</p><p>one</p><p>two</p>";
        assert_eq!(
            diff(old, new),
            format!("{BLOCK_ADDED}<p>three</p></div><p>one</p><p>two</p>{BLOCK_REMOVED}<p>three</p></div>")
        );
    }

    #[test]
    fn list_item_added_and_loose() {
        let old = "<ul>\n<li>one</li>\n<li>two</li>\n</ul>";
        let new = "<ul>\n<li>\n<p>one</p>\n</li>\n<li>\n<p>two</p>\n<p>more</p>\n</li>\n<li>three</li>\n</ul>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_CHANGED}<ul><li><p>one</p></li><li><p>two</p><p {ADD}>more</p></li><li {ADD}>three</li></ul></div>"
            )
        );
    }

    #[test]
    fn list_start_changed() {
        let old = "<ol start=\"1\"><li>a</li></ol>";
        let new = "<ol start=\"5\"><li>a</li></ol>";
        assert_eq!(
            diff(old, new),
            format!("{BLOCK_CHANGED}<ol start=\"5\" {CHANGED}><li>a</li></ol></div>")
        );
    }

    #[test]
    fn table_cells_by_position() {
        let old = "<table><tbody>\n<tr>\n<td align=\"left\">1</td>\n<td>beta</td>\n</tr>\n</tbody></table>";
        let new = "<table><tbody>\n<tr>\n<td align=\"center\">1</td>\n<td>stable</td>\n</tr>\n</tbody></table>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_CHANGED}<table><tbody><tr><td align=\"center\" {CHANGED}>1</td><td><del {DEL}>beta</del><ins {ADD}>stable</ins></td></tr></tbody></table></div>"
            )
        );
    }

    #[test]
    fn table_columns_changed() {
        let old = "<table><tbody><tr><td>1</td></tr></tbody></table><table><tbody><tr><td>a</td></tr><tr><td>b</td><td>c</td></tr></tbody></table>";
        let new = "<table><tbody><tr><td>1</td><td>2</td></tr></tbody></table><table><tbody><tr><td>a</td></tr><tr><td>c</td></tr></tbody></table>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_REMOVED}<table><tbody><tr><td>1</td></tr></tbody></table></div>{BLOCK_ADDED}<table><tbody><tr><td>1</td><td>2</td></tr></tbody></table></div>{BLOCK_CHANGED}<table><tbody><tr><td>a</td></tr><tr {DEL}><td>b</td><td>c</td></tr><tr {ADD}><td>c</td></tr></tbody></table></div>"
            )
        );
    }

    #[test]
    fn code_block_lines() {
        let old = "<pre><code><span>a</span>\n<span>b</span>\n</code></pre>";
        let new = "<pre><code><span>a</span>\n<span>c</span>\n</code></pre>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_CHANGED}<pre><code><span>a</span>\n<span><del {DEL}>b</del></span><del {DEL}>\n</del><span><ins {ADD}>c</ins></span><ins {ADD}>\n</ins></code></pre></div>"
            )
        );
    }

    #[test]
    fn code_block_highlighting_change_only() {
        let old = "<pre><code class=\"language-js\"><span class=\"kd\">const</span> a\n</code></pre>";
        let new = "<pre><code class=\"language-ts\"><span class=\"kr\">const</span> a\n</code></pre>";
        assert_eq!(
            diff(old, new),
            "<pre><code class=\"language-ts\"><span class=\"kr\">const</span> a\n</code></pre>"
        );
    }

    #[test]
    fn mermaid_block_is_atomic() {
        let old = "<pre><code class=\"language-mermaid\">A--&gt;B</code></pre>";
        let new = "<pre><code class=\"language-mermaid\">A--&gt;C</code></pre>";
        assert_eq!(
            diff(old, new),
            format!(
                "{BLOCK_REMOVED}<pre><code class=\"language-mermaid\">A--&gt;B</code></pre></div>{BLOCK_ADDED}<pre><code class=\"language-mermaid\">A--&gt;C</code></pre></div>"
            )
        );
    }

    #[test]
    fn markdown_diff_sanitizes_and_marks() {
        let old = "# Title\n\nHello **world**.\n\n<script>alert(1)</script>\n";
        let new = "# Title\n\nHello **there**.\n\n<script>alert(2)</script>\n";
        let output = match markdown_diff_to_html(old, new, Some("README.md")) {
            Ok(html) => html,
            Err(err) => panic!("unexpected diff error: {err}"),
        };
        assert!(output.contains("rich-diff-block-changed"));
        assert!(output.contains("world"));
        assert!(output.contains("there"));
        assert!(!output.contains("<script"));
    }

    #[test]
    fn added_and_removed_documents() {
        let added = diff("", "<p>hello</p>");
        assert_eq!(added, format!("{BLOCK_ADDED}<p>hello</p></div>"));
        let removed = diff("<p>hello</p>", "");
        assert_eq!(removed, format!("{BLOCK_REMOVED}<p>hello</p></div>"));
    }
}
