//! Minimal CSS emphasis resolution: which classes, elements, and inline styles
//! a book renders **bold** or *italic*.
//!
//! This is deliberately *not* a CSS engine. Many EPUBs express emphasis through
//! a stylesheet — `<span class="i">` with `.i { font-style: italic }`, or an
//! inline `style="font-weight:bold"` — rather than a semantic `<b>`/`<i>` tag.
//! Without this the reader would miss all of it. So this reads just enough of a
//! stylesheet to answer one question per element: *does it switch on bold and/or
//! italic?* — from the `font-weight` and `font-style` properties, on the simple
//! selectors real books use (`.class`, `tag`, `tag.class`).
//!
//! Two deliberate simplifications, both cosmetic when wrong:
//! - **Additive only.** A rule can *add* emphasis, never remove it — the cascade
//!   and specificity that would let `em { font-style: normal }` un-italicise an
//!   `<em>` are not modelled. Turning emphasis *off* via CSS is rare; the loss
//!   is at worst an italicised word that should have been upright.
//! - **Global sheet.** Every stylesheet in the book merges into one map, with no
//!   per-document scoping — emphasis classes almost never collide across a book,
//!   and this keeps the decode a single pass with a tiny, shared map.
//!
//! The resolved emphasis is baked into the block cache, so a change here is a
//! cache-format change — bump `CACHE_FORMAT` (see [`crate::book`]).

use alloc::string::String;
use alloc::vec::Vec;

use crate::doc::InlineStyle;

/// Emphasis rules gathered from a book's stylesheets: which class and element
/// names switch on bold/italic. Cheap to clone (a handful of short names), so
/// each section's decoder gets its own copy to augment with in-document
/// `<style>` rules (see [`super::xhtml`]).
#[derive(Default, Clone)]
pub struct Emphasis {
    /// `.class` (or `tag.class`, keyed on the class) → the emphasis it adds, kept
    /// **sorted by class name** so `for_element` binary-searches it in `O(log n)`
    /// per class instead of scanning — the lookup runs once per decoded element,
    /// so on a big book it is hot. Stays a `Vec` (not a `BTreeMap`) to keep the
    /// `try_reserve` OOM-safety the rest of the decoder relies on.
    classes: Vec<(String, InlineStyle)>,
    /// A bare `tag` selector → the emphasis it adds (`em { font-style: italic }`).
    /// Names are stored lowercased for case-insensitive element matching. Element
    /// selectors are rare (a handful), so this stays a plain scan.
    tags: Vec<(String, InlineStyle)>,
    /// A growth allocation failed while parsing; the book still decodes, just
    /// without the class emphasis that overflowed (mirrors the OPF/XHTML passes).
    oom: bool,
}

impl Emphasis {
    /// A fallible deep clone. The per-section copy this feeds (see
    /// [`super::Epub::section_text`]) is multi-KB on a stylesheet-heavy book,
    /// and the infallible `Clone` panicked a tight heap mid-decode — the
    /// silent executor freeze. Failure surfaces as "no copy", which the
    /// caller turns into a recoverable decode error.
    pub fn try_clone(&self) -> Option<Self> {
        fn copy_rules(rules: &[(String, InlineStyle)]) -> Option<Vec<(String, InlineStyle)>> {
            let mut out = Vec::new();
            out.try_reserve_exact(rules.len()).ok()?;
            for (name, style) in rules {
                let copy = super::try_string(name)?;
                out.push((copy, *style));
            }
            Some(out)
        }
        Some(Self {
            classes: copy_rules(&self.classes)?,
            tags: copy_rules(&self.tags)?,
            oom: self.oom,
        })
    }

    /// Merge one stylesheet's emphasis rules into the map, blanking `/* … */`
    /// comments **in place** first. Taking the sheet as mutable bytes (rather
    /// than copying it comment-free) matters on device: the copy doubled a
    /// 64 KB sheet's footprint at open time, which OOM'd against the heap the
    /// session's inflate window now occupies. Malformed UTF-8 skips the sheet
    /// (it only costs some class emphasis), mirroring the caller's contract.
    pub fn parse_into_bytes(&mut self, css: &mut [u8]) {
        blank_comments(css);
        if let Ok(text) = core::str::from_utf8(css) {
            self.parse_into(text);
        }
    }

    /// Merge one comment-free stylesheet's emphasis rules into the map.
    /// Callers with a raw sheet use [`parse_into_bytes`](Self::parse_into_bytes);
    /// a `/* … */` here would fool the rule splitting below.
    fn parse_into(&mut self, css: &str) {
        if self.oom {
            return;
        }
        // Each rule is `selectors { declarations }`; split on the block close.
        for rule in css.split('}') {
            let Some((selectors, decls)) = rule.split_once('{') else {
                continue; // trailing text with no block
            };
            let style = declarations_style(decls);
            if style == InlineStyle::PLAIN {
                continue; // nothing this pass renders
            }
            for selector in selectors.split(',') {
                self.add_selector(selector.trim(), style);
            }
        }
    }

    /// The emphasis an element switches on, from its tag `name` and raw `attrs`
    /// (`class="…" style="…"`). The caller unions this with any semantic-tag
    /// emphasis ([`super::xhtml`]'s `style_of`).
    #[must_use]
    pub fn for_element(&self, name: &str, attrs: &str) -> InlineStyle {
        let mut style = InlineStyle::PLAIN;
        // A bare element rule (`em { … }`).
        for (tag, s) in &self.tags {
            if name.eq_ignore_ascii_case(tag) {
                style = style.with(*s);
            }
        }
        // Fast path: an element with no attributes (`<em>`, `<p>`, most tags) can
        // carry neither a `class` nor an inline `style`, so nothing more applies —
        // skip the attribute scans entirely. This is the common element.
        if attrs.is_empty() {
            return style;
        }
        // Each class the element carries (`class="a b"`), matched case-sensitively
        // as CSS class names are — binary-searched in the sorted index.
        if let Some(class_attr) = super::attr(attrs, "class") {
            for class in class_attr.split_whitespace() {
                if let Ok(i) = self
                    .classes
                    .binary_search_by(|(k, _)| k.as_str().cmp(class))
                {
                    if let Some(&(_, s)) = self.classes.get(i) {
                        style = style.with(s);
                    }
                }
            }
        }
        // An inline `style="…"` — highest authority, applied directly.
        if let Some(inline) = super::attr(attrs, "style") {
            style = style.with(declarations_style(inline));
        }
        style
    }

    /// Whether a growth allocation failed while parsing a stylesheet.
    #[must_use]
    pub fn out_of_memory(&self) -> bool {
        self.oom
    }

    /// Total class + element rules held — a test probe for how much a stylesheet
    /// contributed.
    #[cfg(test)]
    #[must_use]
    pub fn rule_count(&self) -> usize {
        self.classes.len() + self.tags.len()
    }

    /// Record one selector's emphasis, keeping only the simple forms real books
    /// use for emphasis: `.class`, `tag`, `tag.class`. Anything with a combinator
    /// or attribute/pseudo selector (`a b`, `x>y`, `[hidden]`, `:first-child`) is
    /// skipped — matching it would need the cascade this pass doesn't model.
    fn add_selector(&mut self, selector: &str, style: InlineStyle) {
        if selector.is_empty()
            || selector.contains([' ', '>', '+', '~', '[', ']', ':', '#', '*', '('])
        {
            return;
        }
        match selector.split_once('.') {
            // `.class` or `tag.class`: key on the class name (the tag qualifier is
            // dropped, so `p.i` and `.i` both match any `class="i"` — a harmless
            // over-match for emphasis).
            Some((_tag, class)) if !class.is_empty() && !class.contains('.') => {
                self.add_rule(false, class, style);
            }
            // A bare element selector (`em`, `strong`), no `.`.
            None => self.add_rule(true, selector, style),
            // `.` at the end or a compound `a.b.c` we don't model: skip.
            _ => {}
        }
    }

    /// Insert (or merge into) a class/tag rule, bounded against a pathological
    /// stylesheet. `is_tag` picks the tag map (name lowercased, unsorted) or the
    /// class map (kept sorted for `for_element`'s binary search).
    fn add_rule(&mut self, is_tag: bool, name: &str, style: InlineStyle) {
        if name.len() > MAX_NAME {
            return;
        }
        if is_tag {
            // Element selectors are few and matched case-insensitively, so store
            // lowercased and merge by a plain scan.
            let Some(mut lower) = super::try_string(name) else {
                self.oom = true;
                return;
            };
            lower.make_ascii_lowercase();
            if let Some(entry) = self.tags.iter_mut().find(|(k, _)| *k == lower) {
                entry.1 = entry.1.with(style);
                return;
            }
            if self.tags.len() >= MAX_RULES {
                return;
            }
            if self.tags.try_reserve(1).is_err() {
                self.oom = true;
                return;
            }
            self.tags.push((lower, style));
            return;
        }
        // Classes: keep the vec sorted by name so lookups binary-search. A
        // repeated selector merges; a new one inserts at its sorted position.
        match self.classes.binary_search_by(|(k, _)| k.as_str().cmp(name)) {
            Ok(i) => {
                if let Some(entry) = self.classes.get_mut(i) {
                    entry.1 = entry.1.with(style);
                }
            }
            Err(i) => {
                if self.classes.len() >= MAX_RULES {
                    return; // full: drop further rules (graceful, bounded)
                }
                let Some(name) = super::try_string(name) else {
                    self.oom = true;
                    return;
                };
                if self.classes.try_reserve(1).is_err() {
                    self.oom = true;
                    return;
                }
                self.classes.insert(i, (name, style));
            }
        }
    }
}

/// Overwrite every `/* … */` comment span with spaces, in place, so rule
/// splitting and declaration parsing can't be fooled by a `{`/`}`/`;` (or a
/// stray property) inside a comment. An unterminated comment blanks to the
/// end. UTF-8 stays valid: spans open and close on ASCII markers (always
/// char boundaries), so only whole characters are overwritten.
fn blank_comments(bytes: &mut [u8]) {
    let mut i = 0;
    while i + 1 < bytes.len() {
        if !matches!((bytes.get(i), bytes.get(i + 1)), (Some(b'/'), Some(b'*'))) {
            i += 1;
            continue;
        }
        // The close scan starts past the opener so `/*/` stays open (the `*`
        // can't serve both markers), matching how a real CSS tokenizer reads it.
        let close = (i + 2..bytes.len())
            .find(|&j| matches!((bytes.get(j), bytes.get(j + 1)), (Some(b'*'), Some(b'/'))));
        let end = close.map_or(bytes.len(), |j| j + 2);
        if let Some(span) = bytes.get_mut(i..end) {
            span.fill(b' ');
        }
        i = end;
    }
}

/// Bound on rules kept per map, against a stylesheet built to blow memory.
const MAX_RULES: usize = 128;
/// Bound on a stored selector name's length (a real class/tag is far shorter).
const MAX_NAME: usize = 64;

/// The emphasis a declaration block (`font-weight: bold; font-style: italic`)
/// switches on: bold for a bold `font-weight`, italic for an italic/oblique
/// `font-style`. Only these two properties are read; everything else is ignored.
fn declarations_style(decls: &str) -> InlineStyle {
    let mut style = InlineStyle::PLAIN;
    for decl in decls.split(';') {
        let Some((prop, value)) = decl.split_once(':') else {
            continue;
        };
        let prop = prop.trim();
        // Drop a trailing `!important` so `font-weight: bold !important` still
        // matches on the keyword/number.
        let value = value
            .trim()
            .trim_end_matches("!important")
            .trim_end_matches("! important")
            .trim();
        if prop.eq_ignore_ascii_case("font-weight") && is_bold_weight(value) {
            style = style.with(InlineStyle::BOLD);
        } else if prop.eq_ignore_ascii_case("font-style") && is_italic_style(value) {
            style = style.with(InlineStyle::ITALIC);
        }
    }
    style
}

/// Whether a `font-weight` value is bold: the `bold`/`bolder` keywords or a
/// numeric weight of 600+ (500 and below read as regular).
fn is_bold_weight(value: &str) -> bool {
    if value.eq_ignore_ascii_case("bold") || value.eq_ignore_ascii_case("bolder") {
        return true;
    }
    value.parse::<u32>().is_ok_and(|w| w >= 600)
}

/// Whether a `font-style` value is slanted: `italic` or `oblique`.
fn is_italic_style(value: &str) -> bool {
    value.eq_ignore_ascii_case("italic") || value.eq_ignore_ascii_case("oblique")
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    /// The emphasis a one-off stylesheet assigns an element with `attrs`.
    fn resolve(css: &str, name: &str, attrs: &str) -> InlineStyle {
        let mut e = Emphasis::default();
        e.parse_into_bytes(&mut css.as_bytes().to_vec());
        assert!(!e.out_of_memory(), "test stylesheets must not OOM");
        e.for_element(name, attrs)
    }

    #[test]
    fn class_font_style_italic_makes_the_class_italic() {
        let s = resolve(".i { font-style: italic; }", "span", "class=\"i\"");
        assert_eq!(s, InlineStyle::ITALIC);
    }

    #[test]
    fn class_font_weight_bold_makes_the_class_bold() {
        let s = resolve(".b { font-weight: bold }", "span", "class=\"b\"");
        assert_eq!(s, InlineStyle::BOLD);
    }

    #[test]
    fn numeric_weight_is_bold_only_at_600_and_above() {
        assert_eq!(
            resolve(".x{font-weight:700}", "span", "class=\"x\""),
            InlineStyle::BOLD
        );
        assert_eq!(
            resolve(".x{font-weight:400}", "span", "class=\"x\""),
            InlineStyle::PLAIN
        );
    }

    #[test]
    fn a_class_can_switch_on_both_bold_and_italic() {
        let s = resolve(
            ".bi { font-weight: bold; font-style: italic }",
            "span",
            "class=\"bi\"",
        );
        assert_eq!(s, InlineStyle::BOLD.with(InlineStyle::ITALIC));
    }

    #[test]
    fn element_selector_styles_a_bare_tag() {
        // A book that italicises `<cite>` via CSS, no class involved.
        let s = resolve("cite { font-style: italic }", "cite", "");
        assert_eq!(s, InlineStyle::ITALIC);
    }

    #[test]
    fn tag_qualified_class_matches_on_the_class() {
        let s = resolve("p.first { font-weight: bold }", "p", "class=\"first\"");
        assert_eq!(s, InlineStyle::BOLD);
    }

    #[test]
    fn inline_style_attribute_is_applied_directly() {
        let s = resolve("", "span", "style=\"font-style: italic\"");
        assert_eq!(s, InlineStyle::ITALIC);
    }

    #[test]
    fn only_the_matching_class_is_styled() {
        let css = ".i { font-style: italic } .b { font-weight: bold }";
        assert_eq!(resolve(css, "span", "class=\"i\""), InlineStyle::ITALIC);
        assert_eq!(resolve(css, "span", "class=\"b\""), InlineStyle::BOLD);
        assert_eq!(resolve(css, "span", "class=\"other\""), InlineStyle::PLAIN);
    }

    #[test]
    fn multiple_classes_on_one_element_union() {
        let css = ".i { font-style: italic } .b { font-weight: bold }";
        assert_eq!(
            resolve(css, "span", "class=\"i b\""),
            InlineStyle::BOLD.with(InlineStyle::ITALIC)
        );
    }

    #[test]
    fn comma_selector_list_applies_to_every_selector() {
        let css = ".a, .b { font-style: italic }";
        assert_eq!(resolve(css, "span", "class=\"a\""), InlineStyle::ITALIC);
        assert_eq!(resolve(css, "span", "class=\"b\""), InlineStyle::ITALIC);
    }

    #[test]
    fn comments_do_not_break_rule_splitting() {
        let css = "/* a } b ; comment */ .i { font-style: italic }";
        assert_eq!(resolve(css, "span", "class=\"i\""), InlineStyle::ITALIC);
    }

    #[test]
    fn comment_inside_declarations_is_blanked() {
        let css = ".b { font-weight: /* keep bold */ bold }";
        assert_eq!(resolve(css, "span", "class=\"b\""), InlineStyle::BOLD);
    }

    #[test]
    fn unterminated_comment_drops_the_tail() {
        let css = ".b { font-weight: bold } /* open .i { font-style: italic }";
        assert_eq!(resolve(css, "span", "class=\"b\""), InlineStyle::BOLD);
        assert_eq!(resolve(css, "span", "class=\"i\""), InlineStyle::PLAIN);
    }

    #[test]
    fn slash_star_slash_does_not_self_close() {
        // The `*` of `/*/` cannot serve as both the opener's and the closer's
        // half — everything after it stays commented out.
        let css = "/*/ .i { font-style: italic }";
        assert_eq!(resolve(css, "span", "class=\"i\""), InlineStyle::PLAIN);
    }

    #[test]
    fn multibyte_text_inside_a_comment_stays_valid_utf8() {
        // Blanking overwrites whole characters only; the sheet must still
        // parse as UTF-8 afterwards, or the rule after the comment is lost.
        let css = "/* naïve ☃ décor */ .b { font-weight: bold }";
        assert_eq!(resolve(css, "span", "class=\"b\""), InlineStyle::BOLD);
    }

    #[test]
    fn blank_comments_overwrites_only_comment_spans() {
        let mut bytes = *b".a{x} /* ] */ .b{y}";
        blank_comments(&mut bytes);
        assert_eq!(&bytes, b".a{x}         .b{y}");
    }

    #[test]
    fn unsupported_selectors_are_ignored_not_misapplied() {
        // Descendant, child, attribute and pseudo selectors need the cascade this
        // pass skips, so they must not leak emphasis onto a matching class.
        for css in [
            ".x .i { font-style: italic }",
            ".x > .i { font-style: italic }",
            ".i:hover { font-style: italic }",
            "[data-i] { font-style: italic }",
        ] {
            assert_eq!(
                resolve(css, "span", "class=\"i\""),
                InlineStyle::PLAIN,
                "unsupported selector wrongly applied: {css:?}"
            );
        }
    }

    #[test]
    fn regular_font_style_or_weight_adds_no_emphasis() {
        assert_eq!(
            resolve(
                ".n { font-style: normal; font-weight: normal }",
                "span",
                "class=\"n\""
            ),
            InlineStyle::PLAIN
        );
    }

    #[test]
    fn tag_names_match_case_insensitively() {
        let s = resolve("EM { font-style: italic }", "em", "");
        assert_eq!(s, InlineStyle::ITALIC);
    }

    #[test]
    fn many_classes_added_out_of_order_all_resolve() {
        // The class index is kept sorted for binary search; classes arrive in
        // stylesheet order (not sorted), so verify each still resolves after the
        // sorted inserts — a bad insert position or search would drop matches.
        let css = ".zebra{font-style:italic} .alpha{font-weight:bold} \
                   .mid{font-style:italic} .beta{font-weight:bold} .abba{font-style:italic}";
        let mut e = Emphasis::default();
        e.parse_into_bytes(&mut css.as_bytes().to_vec());
        assert!(!e.out_of_memory());
        for (class, want) in [
            ("zebra", InlineStyle::ITALIC),
            ("alpha", InlineStyle::BOLD),
            ("mid", InlineStyle::ITALIC),
            ("beta", InlineStyle::BOLD),
            ("abba", InlineStyle::ITALIC),
        ] {
            assert_eq!(
                e.for_element("span", &std::format!("class=\"{class}\"")),
                want,
                "class {class:?} lost after sorted insert"
            );
        }
        // An unknown class between two known ones still resolves to plain.
        assert_eq!(e.for_element("span", "class=\"aaa\""), InlineStyle::PLAIN);
    }

    #[test]
    fn refused_nested_class_string_keeps_existing_rules() {
        let mut e = Emphasis::default();
        e.add_rule(false, "keep", InlineStyle::BOLD);
        e.classes.try_reserve(1).expect("spare outer capacity");

        let name = "refused-class";
        let layout = std::alloc::Layout::array::<u8>(name.len()).expect("layout");
        let ((), refused) = super::super::tests::with_refused_layout(layout, || {
            e.add_rule(false, name, InlineStyle::ITALIC);
        });

        assert!(refused);
        assert!(e.out_of_memory());
        assert_eq!(e.for_element("span", "class=\"keep\""), InlineStyle::BOLD);
        assert_eq!(
            e.for_element("span", "class=\"refused-class\""),
            InlineStyle::PLAIN
        );
    }

    #[test]
    fn important_is_stripped_so_the_value_still_matches() {
        assert_eq!(
            resolve(".b { font-weight: bold !important }", "span", "class=\"b\""),
            InlineStyle::BOLD
        );
        assert_eq!(
            resolve(
                ".i { font-style: italic !important }",
                "span",
                "class=\"i\""
            ),
            InlineStyle::ITALIC
        );
    }

    #[test]
    fn a_repeated_selector_merges_rather_than_duplicating() {
        let css = ".x { font-weight: bold } .x { font-style: italic }";
        assert_eq!(
            resolve(css, "span", "class=\"x\""),
            InlineStyle::BOLD.with(InlineStyle::ITALIC)
        );
    }
}
