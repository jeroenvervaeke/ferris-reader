//! Bounded EPUB navigation-document parsing.
//!
//! EPUB 3 stores its contents in an XHTML `<nav epub:type="toc">`; EPUB 2
//! uses an NCX `<navMap>`. Both are streamed so a large contents document
//! never has to fit in RAM.

use alloc::string::String;
use alloc::vec::Vec;

use crate::doc::Position;

use super::{attr, decode_meta_text, local_name, try_string};

/// Measured on X3 with a 151-entry textbook: this covers the full outline
/// while retaining heap headroom for image-heavy reader pages.
const MAX_ENTRIES: usize = 192;
const MAX_LABEL: usize = 160;
const MAX_HREF: usize = 512;
const MAX_TAG: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocEntry {
    label: String,
    section: usize,
    depth: u8,
    anchor_hash: Option<u32>,
    anchor_record: Option<u32>,
    target: Position,
}

impl TocEntry {
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn section(&self) -> usize {
        self.section
    }

    #[must_use]
    pub fn depth(&self) -> u8 {
        self.depth
    }

    #[must_use]
    pub fn target(&self) -> Position {
        self.target
    }

    pub(crate) fn anchor_record(&self) -> Option<u32> {
        self.anchor_record
    }

    pub(crate) fn set_target(&mut self, target: Position) {
        self.target = target;
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Toc {
    entries: Vec<TocEntry>,
    truncated: bool,
}

impl Toc {
    #[must_use]
    pub fn entries(&self) -> &[TocEntry] {
        &self.entries
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    pub(crate) fn entries_mut(&mut self) -> &mut [TocEntry] {
        &mut self.entries
    }

    fn push(&mut self, label: String, section: usize, depth: u8, anchor_hash: Option<u32>) -> bool {
        if self.entries.len() >= MAX_ENTRIES {
            self.truncated = true;
            return true;
        }
        if self.entries.try_reserve(1).is_err() {
            return false;
        }
        self.entries.push(TocEntry {
            label,
            section,
            depth,
            anchor_hash,
            anchor_record: None,
            target: Position {
                block: crate::doc::structured::section_position(section, 0),
                within: 0,
            },
        });
        true
    }

    pub(super) fn anchor_hashes(&self, section: usize) -> impl Iterator<Item = u32> + '_ {
        self.entries
            .iter()
            .filter(move |entry| entry.section == section)
            .filter_map(|entry| entry.anchor_hash)
    }

    pub(super) fn set_anchor_records(
        &mut self,
        section: usize,
        mut resolve: impl FnMut(u32) -> Option<u32>,
    ) {
        for entry in self
            .entries
            .iter_mut()
            .filter(|entry| entry.section == section)
        {
            entry.anchor_record = entry.anchor_hash.and_then(&mut resolve);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Epub3,
    Ncx,
}

/// One raw navigation link yielded by [`Parser`].
pub(super) struct Link {
    pub href: String,
    pub label: String,
    pub depth: u8,
}

pub(super) struct Parser {
    kind: Kind,
    active: bool,
    depth: u8,
    in_label: bool,
    link_depth: u8,
    href: Option<String>,
    label: String,
    carry: String,
    pub out_of_memory: bool,
}

impl Parser {
    pub fn new(kind: Kind) -> Self {
        Self {
            kind,
            active: false,
            depth: 0,
            in_label: false,
            link_depth: 0,
            href: None,
            label: String::new(),
            carry: String::new(),
            out_of_memory: false,
        }
    }

    pub fn push(&mut self, chunk: &str, emit: &mut dyn FnMut(Link)) {
        if self.out_of_memory {
            return;
        }
        if self.carry.try_reserve(chunk.len()).is_err() {
            self.out_of_memory = true;
            return;
        }
        self.carry.push_str(chunk);
        let mut buf = core::mem::take(&mut self.carry);
        let mut rest = buf.as_str();
        loop {
            let Some(lt) = rest.find('<') else {
                self.capture_text(rest);
                rest = "";
                break;
            };
            self.capture_text(rest.get(..lt).unwrap_or(""));
            let tag = rest.get(lt..).unwrap_or("");
            let Some(gt) = tag.find('>') else {
                rest = tag;
                break;
            };
            self.tag(tag.get(1..gt).unwrap_or(""), emit);
            rest = tag.get(gt + 1..).unwrap_or("");
        }
        let keep_from = buf.len().saturating_sub(rest.len());
        buf.drain(..keep_from);
        self.carry = buf;
        if self.carry.len() > MAX_TAG {
            self.carry.clear();
        }
    }

    fn tag(&mut self, body: &str, emit: &mut dyn FnMut(Link)) {
        let body = body.trim();
        if body.starts_with('!') || body.starts_with('?') {
            return;
        }
        let closing = body.starts_with('/');
        let trimmed = body.strip_prefix('/').unwrap_or(body).trim_start();
        let name_end = trimmed
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(trimmed.len());
        let name = local_name(trimmed.get(..name_end).unwrap_or(""));

        match self.kind {
            Kind::Epub3 => self.epub3_tag(name, body, closing, emit),
            Kind::Ncx => self.ncx_tag(name, body, closing, emit),
        }
    }

    fn epub3_tag(&mut self, name: &str, body: &str, closing: bool, emit: &mut dyn FnMut(Link)) {
        if name.eq_ignore_ascii_case("nav") {
            if closing {
                self.active = false;
            } else {
                self.active = attr(body, "epub:type")
                    .or_else(|| attr(body, "type"))
                    .is_some_and(|value| has_token(value, "toc"));
            }
            return;
        }
        if !self.active {
            return;
        }
        if name.eq_ignore_ascii_case("ol") {
            if closing {
                self.depth = self.depth.saturating_sub(1);
            } else {
                self.depth = self.depth.saturating_add(1);
            }
        } else if name.eq_ignore_ascii_case("a") {
            if closing {
                self.finish_link(emit);
            } else if let Some(href) = attr(body, "href").filter(|href| href.len() <= MAX_HREF) {
                let Some(href) = try_string(href) else {
                    self.out_of_memory = true;
                    return;
                };
                self.href = Some(href);
                self.label.clear();
                self.in_label = true;
                self.link_depth = self.depth.saturating_sub(1);
            }
        }
    }

    fn ncx_tag(&mut self, name: &str, body: &str, closing: bool, emit: &mut dyn FnMut(Link)) {
        if name.eq_ignore_ascii_case("navMap") {
            self.active = !closing;
            return;
        }
        if !self.active {
            return;
        }
        if name.eq_ignore_ascii_case("navPoint") {
            if closing {
                self.depth = self.depth.saturating_sub(1);
            } else {
                self.depth = self.depth.saturating_add(1);
                self.label.clear();
            }
        } else if name.eq_ignore_ascii_case("text") {
            self.in_label = !closing;
        } else if !closing && name.eq_ignore_ascii_case("content") {
            let Some(src) = attr(body, "src").filter(|src| src.len() <= MAX_HREF) else {
                return;
            };
            let Some(href) = try_string(src) else {
                self.out_of_memory = true;
                return;
            };
            self.href = Some(href);
            self.link_depth = self.depth.saturating_sub(1);
            self.finish_link(emit);
        }
    }

    fn capture_text(&mut self, text: &str) {
        if !self.in_label {
            return;
        }
        for c in text.chars() {
            if self.label.len() + c.len_utf8() > MAX_LABEL {
                return;
            }
            if self.label.try_reserve(c.len_utf8()).is_err() {
                self.out_of_memory = true;
                return;
            }
            self.label.push(c);
        }
    }

    fn finish_link(&mut self, emit: &mut dyn FnMut(Link)) {
        self.in_label = false;
        let Some(href) = self.href.take() else {
            return;
        };
        let Some(label) = decode_meta_text(&self.label) else {
            self.out_of_memory = true;
            return;
        };
        if !label.is_empty() {
            emit(Link {
                href,
                label,
                depth: self.link_depth,
            });
        }
    }
}

fn has_token(value: &str, wanted: &str) -> bool {
    value
        .split_ascii_whitespace()
        .any(|token| token.eq_ignore_ascii_case(wanted))
}

pub(super) fn push_entry(
    toc: &mut Toc,
    link: Link,
    section: usize,
    anchor_hash: Option<u32>,
) -> bool {
    toc.push(link.label, section, link.depth, anchor_hash)
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use super::*;

    fn parse(kind: Kind, chunks: &[&str]) -> Vec<(String, String, u8)> {
        let mut parser = Parser::new(kind);
        let mut links = Vec::new();
        for chunk in chunks {
            parser.push(chunk, &mut |link| {
                links.push((link.href, link.label, link.depth));
            });
        }
        assert!(!parser.out_of_memory);
        links
    }

    #[test]
    fn epub3_toc_handles_nesting_entities_and_chunked_tags() {
        let links = parse(
            Kind::Epub3,
            &[
                "<nav epub:type='toc'><ol><li><a href='one.xhtml'>One &amp;",
                " Only</a><ol><li><a href=\"two.xhtml#part\">Part <em>Two</em></a>",
                "</li></ol></li></ol></nav>",
            ],
        );
        assert_eq!(
            links,
            [
                ("one.xhtml".into(), "One & Only".into(), 0),
                ("two.xhtml#part".into(), "Part Two".into(), 1),
            ]
        );
    }

    #[test]
    fn ncx_navmap_yields_nested_points() {
        let links = parse(
            Kind::Ncx,
            &["<navMap><navPoint><navLabel><text>One</text></navLabel><content src='one.xhtml'/>\
               <navPoint><navLabel><text>Two</text></navLabel><content src='two.xhtml#p'/></navPoint>\
               </navPoint></navMap>"],
        );
        assert_eq!(
            links,
            [
                ("one.xhtml".into(), "One".into(), 0),
                ("two.xhtml#p".into(), "Two".into(), 1),
            ]
        );
    }

    #[test]
    fn toc_keeps_raw_labels_and_reports_its_memory_bound() {
        let mut toc = Toc::default();
        assert!(push_entry(
            &mut toc,
            Link {
                href: "one.xhtml".into(),
                label: "Child".into(),
                depth: 2,
            },
            0,
            None,
        ));
        assert_eq!(toc.entries()[0].label(), "Child");
        assert_eq!(toc.entries()[0].depth(), 2);

        for index in 1..=MAX_ENTRIES {
            assert!(push_entry(
                &mut toc,
                Link {
                    href: "one.xhtml".into(),
                    label: index.to_string(),
                    depth: 0,
                },
                0,
                None,
            ));
        }
        assert_eq!(toc.entries().len(), MAX_ENTRIES);
        assert!(toc.truncated());
    }
}
