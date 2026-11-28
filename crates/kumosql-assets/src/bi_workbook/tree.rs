//! A read-only element tree with the semantics of Python's `xml.etree.ElementTree`, built from
//! `roxmltree` (pure Rust).
//!
//! Elements are numbered in document order (the order of `ElementTree.iter()`), so element `i` of
//! the tree is node `i` of the span scanner in [`super::xml_edit`]. Tags and attribute names carry
//! their namespace as `{uri}local`, as ElementTree names them; `text` is the character data before
//! the first child element and `tail` the character data after the element's end tag (comments and
//! processing instructions are skipped, CDATA is data), each `None` when there is none.

use std::collections::HashMap;
use std::ops::Range;

/// One element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Element {
    /// The tag, `{uri}local` when the element is in a namespace.
    pub tag: String,
    /// Attributes in document order, names expanded like the tag; `xmlns` declarations are left out.
    pub attrs: Vec<(String, String)>,
    pub children: Vec<usize>,
    pub parent: Option<usize>,
    pub text: Option<String>,
    pub tail: Option<String>,
    /// One past the last element of this element's subtree.
    pub subtree_end: usize,
}

/// A parsed XML document as a list of elements in document order; element 0 is the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XmlTree {
    pub elements: Vec<Element>,
}

fn expanded(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(ns) if !ns.is_empty() => format!("{{{ns}}}{name}"),
        _ => name.to_string(),
    }
}

impl XmlTree {
    /// Parse `text`; the error is the parser's message.
    pub fn parse(text: &str) -> Result<XmlTree, String> {
        let options = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..roxmltree::ParsingOptions::default()
        };
        let doc =
            roxmltree::Document::parse_with_options(text, options).map_err(|e| e.to_string())?;
        let mut elements: Vec<Element> = Vec::new();
        let mut ids: HashMap<roxmltree::NodeId, usize> = HashMap::new();
        let mut order: Vec<roxmltree::Node> = Vec::new();
        for node in doc.root().descendants() {
            if !node.is_element() {
                continue;
            }
            let index = elements.len();
            ids.insert(node.id(), index);
            let parent = node
                .parent_element()
                .and_then(|p| ids.get(&p.id()).copied());
            if let Some(p) = parent {
                elements[p].children.push(index);
            }
            let attrs = node
                .attributes()
                .map(|a| (expanded(a.namespace(), a.name()), a.value().to_string()))
                .collect();
            elements.push(Element {
                tag: expanded(node.tag_name().namespace(), node.tag_name().name()),
                attrs,
                children: Vec::new(),
                parent,
                text: None,
                tail: None,
                subtree_end: index + 1,
            });
            order.push(node);
        }
        // text and tails: character data between the tags
        for (index, node) in order.iter().enumerate() {
            let mut text = String::new();
            let mut current_child: Option<usize> = None;
            let mut tails: Vec<(usize, String)> = Vec::new();
            let mut pending = String::new();
            for child in node.children() {
                if child.is_text() {
                    let data = child.text().unwrap_or("");
                    if current_child.is_none() {
                        text.push_str(data);
                    } else {
                        pending.push_str(data);
                    }
                } else if child.is_element() {
                    if let Some(previous) = current_child.take() {
                        tails.push((previous, std::mem::take(&mut pending)));
                    }
                    current_child = ids.get(&child.id()).copied();
                }
            }
            if let Some(previous) = current_child {
                tails.push((previous, pending));
            }
            if !text.is_empty() {
                elements[index].text = Some(text);
            }
            for (child, tail) in tails {
                if !tail.is_empty() {
                    elements[child].tail = Some(tail);
                }
            }
        }
        for index in (0..elements.len()).rev() {
            if let Some(&last) = elements[index].children.last() {
                elements[index].subtree_end = elements[last].subtree_end;
            }
        }
        if elements.is_empty() {
            return Err("the document has no root element".into());
        }
        Ok(XmlTree { elements })
    }

    pub fn len(&self) -> usize {
        self.elements.len()
    }

    pub fn is_empty(&self) -> bool {
        self.elements.is_empty()
    }

    pub fn tag(&self, i: usize) -> &str {
        &self.elements[i].tag
    }

    /// The tag without Tableau's feature-flag prefix (`_.fcp.ObjectModelEncapsulateLegacy.false...relation`).
    pub fn local(&self, i: usize) -> &str {
        local(&self.elements[i].tag)
    }

    /// The value of attribute `name` (expanded, `{uri}local` for a namespaced one).
    pub fn get(&self, i: usize, name: &str) -> Option<&str> {
        self.elements[i]
            .attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// `get(...)` with `""` for a missing attribute (Python's `element.get(name, "")`).
    pub fn get_or<'a>(&'a self, i: usize, name: &str, default: &'a str) -> &'a str {
        self.get(i, name).unwrap_or(default)
    }

    /// A present, non-empty attribute (Python's truthiness of `element.get(name)`).
    pub fn get_nonempty(&self, i: usize, name: &str) -> Option<&str> {
        self.get(i, name).filter(|v| !v.is_empty())
    }

    pub fn children(&self, i: usize) -> &[usize] {
        &self.elements[i].children
    }

    pub fn parent(&self, i: usize) -> Option<usize> {
        self.elements[i].parent
    }

    pub fn text(&self, i: usize) -> Option<&str> {
        self.elements[i].text.as_deref()
    }

    pub fn tail(&self, i: usize) -> Option<&str> {
        self.elements[i].tail.as_deref()
    }

    /// The element and every element below it, in document order (`element.iter()`).
    pub fn iter(&self, i: usize) -> Range<usize> {
        i..self.elements[i].subtree_end
    }

    /// The children whose local tag is `name`.
    pub fn children_named(&self, i: usize, name: &str) -> Vec<usize> {
        self.elements[i]
            .children
            .iter()
            .copied()
            .filter(|&c| self.local(c) == name)
            .collect()
    }

    /// The first child whose local tag is `name`.
    pub fn child_named(&self, i: usize, name: &str) -> Option<usize> {
        self.elements[i]
            .children
            .iter()
            .copied()
            .find(|&c| self.local(c) == name)
    }

    /// Every element of the subtree (itself included) whose local tag is `name`.
    pub fn descendants_named(&self, i: usize, name: &str) -> Vec<usize> {
        self.iter(i).filter(|&n| self.local(n) == name).collect()
    }

    /// The text of the first child named `name`.
    pub fn child_text(&self, i: usize, name: &str) -> Option<&str> {
        self.child_named(i, name).and_then(|c| self.text(c))
    }
}

/// Tableau prefixes some tags with feature flags (`_.fcp.ObjectModelEncapsulateLegacy.false...relation`).
pub fn local(tag: &str) -> &str {
    match tag.rfind("...") {
        Some(at) => &tag[at + 3..],
        None => tag,
    }
}
