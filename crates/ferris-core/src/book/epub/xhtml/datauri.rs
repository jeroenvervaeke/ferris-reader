//! `data:` URI image support: the tag-prefix probe that spots a
//! base64-embedded image *before* the generic tag lexer would try to buffer
//! the whole multi-KB tag, and the seam-safe streaming base64 decoder the
//! emitter drives over the payload.
//!
//! A `data:` image's href **is** its payload — holding it like an ordinary
//! href means a content-sized owned copy at the decode trough, the exact
//! allocation class behind the #53 freeze. So the payload is never a string
//! anywhere: [`probe`] decides from a bounded tag prefix that a data image
//! starts, and the emitter then consumes the payload character by character
//! through [`B64`], handing decoded bytes onward in bounded slices (issue
//! #55). A payload split across pump chunks is fine — [`B64`] carries at most
//! three pending base64 characters between feeds, the same discipline as the
//! token lexer's carry.

use alloc::string::String;
use alloc::vec::Vec;

/// Marker prefix of a synthetic `data:` image href. A real document href
/// cannot collide: raw `data:` hrefs are consumed here and never reach the
/// pending-image queue.
pub const DATA_HREF_PREFIX: &str = "data:#";

/// Preferred capacity of the decoded-payload hand-over buffer: two SD-append
/// hops per typical embedded icon/equation. ponytail: a >256 KB data image
/// crosses in 2 KB hops (~128 appends); raise if big embedded covers show up.
pub(super) const DATA_BUF: usize = 2048;

/// Fallback capacity below the fragmented heap's observed contiguous-hole
/// floor. It costs more drain stops but preserves identical bytes.
const DATA_BUF_MIN: usize = 768;

/// Hostile payload bound: keep consuming the attribute, but stop retaining
/// decoded bytes beyond this point.
pub(super) const MAX_DATA_IMAGE_BYTES: u32 = 256 * 1024;

/// Leading decoded bytes included in the content id before folding in length.
const DATA_HASH_PREFIX: u32 = 4096;

/// The completed payload the XHTML parent must place as an inline image or
/// figure before calling [`Stream::settle`].
pub(super) struct Completed {
    pub href: String,
    id: u32,
    len: u32,
}

/// Result of consuming one input slice.
pub(super) enum Pump {
    /// The payload continues in the next input slice.
    Pending(usize),
    /// Stop before the next character so the caller can drain [`Stream::bytes`].
    Drain(usize),
    /// The closing `>` was consumed. `None` means the image was deliberately
    /// dropped while its tag was still eaten safely.
    Finished {
        consumed: usize,
        image: Option<Completed>,
    },
}

impl Pump {
    pub fn consumed(&self) -> usize {
        match *self {
            Self::Pending(consumed) | Self::Drain(consumed) | Self::Finished { consumed, .. } => {
                consumed
            }
        }
    }
}

/// Streaming state, bounded byte handoff, and completion pairing for one
/// `data:` image at a time.
#[derive(Default)]
pub(super) struct Stream {
    state: Option<State>,
    out: Vec<u8>,
    abandoned: bool,
    completed: Option<(u32, u32)>,
}

struct State {
    quote: u8,
    tail: bool,
    b64: B64,
    hash: u32,
    hashed: u32,
    len: u32,
    dropped: bool,
}

impl State {
    fn new(kind: DataKind, quote: u8, omit: bool) -> Self {
        Self {
            quote,
            tail: false,
            b64: B64::default(),
            hash: FNV_BASIS,
            hashed: 0,
            len: 0,
            dropped: omit || kind == DataKind::Skip,
        }
    }
}

impl Stream {
    pub fn start(&mut self, kind: DataKind, quote: u8, omit: bool) {
        self.state = Some(State::new(kind, quote, omit));
    }

    #[must_use]
    pub fn active(&self) -> bool {
        self.state.is_some()
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.out
    }

    pub fn clear(&mut self) {
        self.out.clear();
    }

    #[must_use]
    pub fn backlog(&self) -> bool {
        !self.out.is_empty() || self.completed.is_some()
    }

    pub fn take_abandoned(&mut self) -> bool {
        core::mem::take(&mut self.abandoned)
    }

    pub fn take_completed(&mut self) -> Option<(u32, u64)> {
        self.completed.take().map(|(id, len)| (id, u64::from(len)))
    }

    /// Drop an input that ended before the closing quote/tag.
    pub fn abort(&mut self) {
        if self.state.take().is_some_and(|state| state.len > 0) {
            self.abandoned = true;
            self.out.clear();
        }
    }

    /// Consume payload/tail characters without exposing them to the XHTML
    /// lexer. The caller owns only tag detection, image placement, and whether
    /// a returned drain/completion stops the outer parser.
    pub fn pump(&mut self, rest: &str) -> Pump {
        let Some(mut state) = self.state.take() else {
            return Pump::Pending(0);
        };
        if !state.tail && !state.dropped && !self.ensure_buf() {
            self.drop_image(&mut state);
        }
        let mut consumed = 0;
        for (i, ch) in rest.char_indices() {
            if state.tail {
                consumed = i + ch.len_utf8();
                if ch == '>' {
                    return Pump::Finished {
                        consumed,
                        image: self.finish(state),
                    };
                }
                continue;
            }
            if u32::from(state.quote) == u32::from(ch) {
                consumed = i + ch.len_utf8();
                state.tail = true;
                if !state.dropped {
                    let mut chunk: heapless::Vec<u8, 3> = heapless::Vec::new();
                    match state.b64.finish(&mut chunk) {
                        Ok(()) => self.store(&mut state, &chunk),
                        Err(()) => self.drop_image(&mut state),
                    }
                }
                continue;
            }
            if !state.dropped {
                if self.out.len() + 3 > self.out.capacity() {
                    self.state = Some(state);
                    return Pump::Drain(i);
                }
                let mut chunk: heapless::Vec<u8, 3> = heapless::Vec::new();
                match state.b64.feed(ch, &mut chunk) {
                    Ok(()) => self.store(&mut state, &chunk),
                    Err(()) => self.drop_image(&mut state),
                }
            }
            consumed = i + ch.len_utf8();
        }
        self.state = Some(state);
        Pump::Pending(consumed)
    }

    /// Pair the final bytes with the pending image entry. A refused href/image
    /// allocation instead abandons those bytes so no spill can be claimed later.
    pub fn settle(&mut self, image: Completed, placed: bool) {
        if placed {
            self.completed = Some((image.id, image.len));
        } else {
            self.abandoned = true;
            self.out.clear();
        }
    }

    fn store(&mut self, state: &mut State, bytes: &[u8]) {
        if bytes.is_empty() || state.dropped {
            return;
        }
        if state.len.saturating_add(bytes.len() as u32) > MAX_DATA_IMAGE_BYTES {
            self.drop_image(state);
            return;
        }
        let unhashed = (DATA_HASH_PREFIX.saturating_sub(state.hashed) as usize).min(bytes.len());
        state.hash = fnv_update(state.hash, bytes.get(..unhashed).unwrap_or(bytes));
        state.hashed += unhashed as u32;
        state.len += bytes.len() as u32;
        self.out.extend_from_slice(bytes);
    }

    fn drop_image(&mut self, state: &mut State) {
        state.dropped = true;
        if state.len > 0 {
            self.abandoned = true;
            self.out.clear();
        }
    }

    fn finish(&mut self, state: State) -> Option<Completed> {
        if state.dropped || state.len == 0 {
            return None;
        }
        let id = crate::doc::ImageId::source_hash(fnv_update(state.hash, &state.len.to_le_bytes()));
        let Some(href) = data_href(id, state.len) else {
            self.abandoned = true;
            self.out.clear();
            return None;
        };
        Some(Completed {
            href,
            id,
            len: state.len,
        })
    }

    fn ensure_buf(&mut self) -> bool {
        if self.out.capacity() >= DATA_BUF_MIN {
            return true;
        }
        if self.out.try_reserve_exact(DATA_BUF).is_ok() {
            return true;
        }
        self.out.try_reserve_exact(DATA_BUF_MIN).is_ok()
    }
}

/// Build the tiny synthetic `data:#<id>:<len>` href fallibly.
fn data_href(id: u32, len: u32) -> Option<String> {
    let mut href = String::new();
    href.try_reserve_exact(DATA_HREF_PREFIX.len() + 8 + 1 + 20)
        .ok()?;
    use core::fmt::Write as _;
    write!(href, "{DATA_HREF_PREFIX}{id:08x}:{len}").ok()?;
    Some(href)
}

/// What [`probe`] decided about the tag starting at a `<`.
pub(super) enum Probe {
    /// Not a data-URI image tag — lex it normally.
    No,
    /// Can't tell yet from the bytes present; wait for more input.
    Undecided,
    /// A data-URI image tag: consume `skip` bytes (through `base64,` for a
    /// decodable payload, or to the start of an undecodable one), then stream
    /// the payload until the closing `quote`.
    Data {
        skip: usize,
        kind: DataKind,
        quote: u8,
    },
}

/// The payload format behind `data:image/...;base64,`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DataKind {
    Png,
    Jpeg,
    Gif,
    /// Any other mediatype or a non-base64 encoding: the payload is consumed
    /// (so it never lands in the carry or the prose) but decodes to nothing —
    /// the image is dropped and the text flows on.
    Skip,
}

/// Decide whether the tag starting at `s[0] == '<'` is an `<img>`/`<image>`
/// whose source is a `data:` URI. Scans only the tag *prefix* — name, then
/// attributes up to the source attribute's opening quote and the first few
/// value bytes — so the decision is made long before the payload, from
/// bounded input. Quoted values only (XHTML); an unquoted `src=` never
/// matches and falls to the normal lexer.
pub(super) fn probe(s: &str, is_final: bool) -> Probe {
    let undecided = |_: ()| {
        if is_final {
            Probe::No
        } else {
            Probe::Undecided
        }
    };
    let b = s.as_bytes();
    let Some((after_name, for_image)) = image_tag_name_end(b) else {
        // A prefix of "image" that may still grow into one needs more bytes.
        if !is_final && is_name_prefix(b) {
            return Probe::Undecided;
        }
        return Probe::No;
    };
    let mut at = after_name;
    loop {
        // Skip whitespace between attributes.
        while b.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        let Some(&c) = b.get(at) else {
            return undecided(());
        };
        if c == b'>' || c == b'/' {
            return Probe::No; // tag ended without a data source attribute
        }
        // Attribute name.
        let name_start = at;
        while b
            .get(at)
            .is_some_and(|&c| c != b'=' && c != b'>' && !c.is_ascii_whitespace())
        {
            at += 1;
        }
        let name = s.get(name_start..at).unwrap_or("");
        // '=' (with optional surrounding whitespace).
        while b.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        match b.get(at) {
            None => return undecided(()),
            Some(b'=') => at += 1,
            // A bare attribute (no value): back to the top to read the next.
            Some(_) => continue,
        }
        while b.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        let Some(&quote) = b.get(at) else {
            return undecided(());
        };
        if quote != b'"' && quote != b'\'' {
            return Probe::No; // unquoted value: not XHTML, normal path
        }
        at += 1;
        let value_start = at;
        let is_source = if for_image {
            name.eq_ignore_ascii_case("xlink:href") || name.eq_ignore_ascii_case("href")
        } else {
            name.eq_ignore_ascii_case("src")
        };
        if !is_source {
            // Skip this attribute's value to its closing quote.
            while b.get(at).is_some_and(|&c| c != quote) {
                at += 1;
            }
            let Some(_) = b.get(at) else {
                return undecided(());
            };
            at += 1;
            continue;
        }
        // The source attribute: does its value start with `data:`?
        let Some(window) = s.get(value_start..) else {
            return Probe::No; // value starts mid-char: not a data URI
        };
        if window.len() < 5 && !is_final {
            return Probe::Undecided;
        }
        if !window
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        {
            return Probe::No;
        }
        return classify_payload(window, value_start, quote, is_final);
    }
}

/// A streaming base64 decoder: feed characters one at a time, decoded bytes
/// come out through the caller's sink in groups of at most three. Accepts the
/// standard and URL-safe alphabets, skips ASCII whitespace (books wrap long
/// attribute values), and handles `=` padding. Carries at most one incomplete
/// quad between feeds, so a payload split anywhere across pump chunks decodes
/// identically.
#[derive(Default)]
struct B64 {
    /// The 6-bit values of the incomplete quad.
    quad: [u8; 4],
    have: u8,
    /// Padding seen: only whitespace (and more padding) may follow.
    padded: bool,
}

impl B64 {
    /// Feed one payload character. Decoded bytes (0–3) land in `out`; `Err`
    /// means the character can't appear in a base64 payload — the caller
    /// drops the image and eats the rest of the payload undecoded.
    pub fn feed(&mut self, ch: char, out: &mut heapless::Vec<u8, 3>) -> Result<(), ()> {
        out.clear();
        if ch.is_ascii_whitespace() {
            return Ok(());
        }
        if ch == '=' {
            self.padded = true;
            // Padding completes a quad of 2 ("xx==" → 1 byte) or 3
            // ("xxx=" → 2 bytes) values; emit on the first '='.
            return match self.have {
                0 => Ok(()), // trailing extra '=' after an emitted quad
                2 => {
                    let _ = out.push(self.quad[0] << 2 | self.quad[1] >> 4);
                    self.have = 0;
                    Ok(())
                }
                3 => {
                    let _ = out.push(self.quad[0] << 2 | self.quad[1] >> 4);
                    let _ = out.push(self.quad[1] << 4 | self.quad[2] >> 2);
                    self.have = 0;
                    Ok(())
                }
                _ => Err(()), // '=' after a single value: malformed
            };
        }
        if self.padded {
            return Err(()); // data after padding: malformed
        }
        let value = decode_char(ch).ok_or(())?;
        if let Some(slot) = self.quad.get_mut(self.have as usize) {
            *slot = value;
        }
        self.have += 1;
        if self.have == 4 {
            let _ = out.push(self.quad[0] << 2 | self.quad[1] >> 4);
            let _ = out.push(self.quad[1] << 4 | self.quad[2] >> 2);
            let _ = out.push(self.quad[2] << 6 | self.quad[3]);
            self.have = 0;
        }
        Ok(())
    }

    /// End of payload (the closing quote). An unpadded final quad of 2 or 3
    /// values yields its bytes; a dangling single value is malformed.
    pub fn finish(&mut self, out: &mut heapless::Vec<u8, 3>) -> Result<(), ()> {
        out.clear();
        match self.have {
            0 => Ok(()),
            2 => {
                let _ = out.push(self.quad[0] << 2 | self.quad[1] >> 4);
                self.have = 0;
                Ok(())
            }
            3 => {
                let _ = out.push(self.quad[0] << 2 | self.quad[1] >> 4);
                let _ = out.push(self.quad[1] << 4 | self.quad[2] >> 2);
                self.have = 0;
                Ok(())
            }
            _ => Err(()),
        }
    }
}

/// FNV-1a, streaming: the id of a data image is the hash of its first
/// [`DATA_HASH_PREFIX`] decoded bytes continued over its total length
/// — a data URI has no entry name to hash (issue #55). Same constants as the
/// cache key's `fnv32`, so ids share one namespace with entry-name ids.
const FNV_BASIS: u32 = 0x811c_9dc5;

/// Continue an FNV-1a hash over `bytes`.
#[must_use]
fn fnv_update(mut hash: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// The end of the tag name (and whether it is `<image>`, vs `<img>`) if `b`
/// starts one of the two image element tags (the name followed by a non-name
/// byte), else `None`.
fn image_tag_name_end(b: &[u8]) -> Option<(usize, bool)> {
    let rest = b.strip_prefix(b"<")?;
    let (len, for_image) = if starts_ci(rest, b"image") {
        (5, true)
    } else if starts_ci(rest, b"img") {
        (3, false)
    } else {
        return None;
    };
    // The name must end here — `<imgx>` is some other element.
    match rest.get(len) {
        Some(&c) if !c.is_ascii_alphanumeric() => Some((1 + len, for_image)),
        _ => None,
    }
}

/// Whether `b` is a prefix of a possible `<img`/`<image` start (too short to
/// rule out yet).
fn is_name_prefix(b: &[u8]) -> bool {
    const FULL: &[u8; 6] = b"<image";
    b.len() < FULL.len()
        && b.iter()
            .zip(FULL.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn starts_ci(b: &[u8], prefix: &[u8]) -> bool {
    b.len() >= prefix.len()
        && b.iter()
            .zip(prefix.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// Classify the mediatype/encoding of the `data:` value starting at `window`
/// (which begins with `data:`). `value_start` is the value's byte offset in
/// the probed string, used to compute the returned `skip`.
fn classify_payload(window: &str, value_start: usize, quote: u8, is_final: bool) -> Probe {
    // Everything decodable looks like `data:image/png;base64,` — bound the
    // prefix we require before deciding. An unsupported mediatype or encoding
    // is consumed undecoded (`Skip`), never carried.
    const PNG: &str = "data:image/png;base64,";
    const JPEG: &str = "data:image/jpeg;base64,";
    const JPG: &str = "data:image/jpg;base64,";
    const GIF: &str = "data:image/gif;base64,";
    for (prefix, kind) in [
        (PNG, DataKind::Png),
        (JPEG, DataKind::Jpeg),
        (JPG, DataKind::Jpeg),
        (GIF, DataKind::Gif),
    ] {
        if window.len() >= prefix.len() {
            if window
                .get(..prefix.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            {
                return Probe::Data {
                    skip: value_start + prefix.len(),
                    kind,
                    quote,
                };
            }
        } else if !is_final
            && prefix
                .as_bytes()
                .iter()
                .zip(window.as_bytes())
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return Probe::Undecided; // still a live prefix of a decodable form
        }
    }
    // `data:` but not a decodable image payload (or the quote closes inside
    // the prefix): eat it from just past `data:`.
    Probe::Data {
        skip: value_start + 5,
        kind: DataKind::Skip,
        quote,
    }
}

/// The 6-bit value of a base64 character (standard or URL-safe alphabet).
fn decode_char(ch: char) -> Option<u8> {
    match ch {
        'A'..='Z' => Some(ch as u8 - b'A'),
        'a'..='z' => Some(ch as u8 - b'a' + 26),
        '0'..='9' => Some(ch as u8 - b'0' + 52),
        '+' | '-' => Some(62),
        '/' | '_' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::vec::Vec;

    use super::*;

    fn decode_all(payload: &str) -> Result<Vec<u8>, ()> {
        let mut b64 = B64::default();
        let mut out = Vec::new();
        let mut chunk = heapless::Vec::new();
        for ch in payload.chars() {
            b64.feed(ch, &mut chunk)?;
            out.extend_from_slice(&chunk);
        }
        b64.finish(&mut chunk)?;
        out.extend_from_slice(&chunk);
        Ok(out)
    }

    #[test]
    fn decodes_padded_and_unpadded_base64() {
        assert_eq!(decode_all("TWFu").unwrap(), b"Man");
        assert_eq!(decode_all("TWE=").unwrap(), b"Ma");
        assert_eq!(decode_all("TQ==").unwrap(), b"M");
        assert_eq!(decode_all("TWE").unwrap(), b"Ma"); // unpadded tail
        assert_eq!(decode_all("TQ").unwrap(), b"M");
    }

    #[test]
    fn decode_is_seam_independent() {
        // Feeding one char at a time (as chunk seams force) matches one-shot.
        let payload = "aGVsbG8gd29ybGQhIQ==";
        assert_eq!(decode_all(payload).unwrap(), b"hello world!!");
    }

    #[test]
    fn whitespace_inside_the_payload_is_skipped() {
        assert_eq!(decode_all("TW\n  Fu").unwrap(), b"Man");
    }

    #[test]
    fn url_safe_alphabet_decodes() {
        // '-' and '_' stand in for '+' and '/'.
        assert_eq!(decode_all("-_8=").unwrap(), decode_all("+/8=").unwrap());
    }

    #[test]
    fn invalid_characters_and_data_after_padding_error() {
        assert!(decode_all("TW!u").is_err());
        assert!(decode_all("TWE=x").is_err());
        assert!(decode_all("T").is_err()); // dangling single value
    }

    fn probe_str(s: &str) -> Probe {
        probe(s, false)
    }

    #[test]
    fn probes_img_src_data_png() {
        let s = "<img src=\"data:image/png;base64,AAAA\"/>";
        match probe_str(s) {
            Probe::Data { skip, kind, quote } => {
                assert_eq!(kind, DataKind::Png);
                assert_eq!(quote, b'"');
                assert_eq!(&s[skip..skip + 4], "AAAA");
            }
            _ => panic!("expected Data"),
        }
    }

    #[test]
    fn probes_image_xlink_href_jpeg_and_earlier_attrs_are_skipped() {
        let s = "<image width='10' xlink:href='data:image/jpeg;base64,QUJD'/>";
        match probe_str(s) {
            Probe::Data { skip, kind, quote } => {
                assert_eq!(kind, DataKind::Jpeg);
                assert_eq!(quote, b'\'');
                assert_eq!(&s[skip..skip + 4], "QUJD");
            }
            _ => panic!("expected Data"),
        }
    }

    #[test]
    fn probes_img_src_data_gif() {
        let s = "<img src=\"data:image/gif;base64,R0lG\"/>";
        match probe_str(s) {
            Probe::Data { skip, kind, .. } => {
                assert_eq!(kind, DataKind::Gif);
                assert_eq!(&s[skip..skip + 4], "R0lG");
            }
            _ => panic!("expected Data"),
        }
    }

    #[test]
    fn non_data_and_non_image_tags_probe_no() {
        assert!(matches!(probe_str("<img src=\"pic.png\"/>"), Probe::No));
        assert!(matches!(probe_str("<p>text</p>"), Probe::No));
        assert!(matches!(probe_str("<imgx src=\"data:x\"/>"), Probe::No));
        assert!(matches!(probe_str("<img alt=\"x\"/>"), Probe::No));
        // `image` tags read `xlink:href`/`href`, not `src` — parity with
        // `note_image`.
        assert!(matches!(
            probe_str("<image src=\"data:image/png;base64,A\"/>"),
            Probe::No
        ));
    }

    #[test]
    fn short_prefixes_stay_undecided_until_final() {
        for prefix in [
            "<im",
            "<img sr",
            "<img src=\"dat",
            "<img src=\"data:image/pn",
        ] {
            assert!(
                matches!(probe(prefix, false), Probe::Undecided),
                "{prefix:?} must be undecided"
            );
            assert!(
                !matches!(probe(prefix, true), Probe::Undecided),
                "{prefix:?} must decide at end of input"
            );
        }
    }

    #[test]
    fn unsupported_mediatype_or_encoding_probes_skip() {
        for s in [
            "<img src=\"data:image/svg+xml,<svg/>\"/>",
            "<img src=\"data:image/png,rawbytes\"/>",
            "<img src=\"data:,tiny\"/>",
        ] {
            match probe_str(s) {
                Probe::Data { kind, .. } => assert_eq!(kind, DataKind::Skip, "{s}"),
                _ => panic!("expected Skip data for {s}"),
            }
        }
    }

    #[test]
    fn unquoted_value_falls_to_the_normal_lexer() {
        assert!(matches!(
            probe_str("<img src=data:image/png;base64,AAAA>"),
            Probe::No
        ));
    }

    #[test]
    fn fnv_update_matches_one_shot() {
        let one = fnv_update(FNV_BASIS, b"hello world");
        let two = fnv_update(fnv_update(FNV_BASIS, b"hello "), b"world");
        assert_eq!(one, two);
    }
}
