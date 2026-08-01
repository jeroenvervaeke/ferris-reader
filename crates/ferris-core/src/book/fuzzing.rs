//! Narrow host-only entry points for the `cargo-fuzz` package.

use alloc::vec::Vec;

use ferris_hal::Storage;

use super::{drive, epub, EpubError, InflatePool, StepState};

pub const INPUT_PATH: &str = "/input.epub";

pub fn epub_open(storage: &mut dyn Storage, pool: &mut InflatePool) -> Result<(), EpubError> {
    drive(epub::Epub::open(INPUT_PATH, storage, pool)).map(|_| ())
}

pub fn section_decode(
    storage: &mut dyn Storage,
    pool: &mut InflatePool,
    records: &mut Vec<u8>,
) -> Result<usize, EpubError> {
    let epub = drive(epub::Epub::open(INPUT_PATH, storage, pool))?;
    let mut section = drive(epub.section_text(0, storage, pool))?;
    let mut steps = 0;
    loop {
        steps += 1;
        let state = drive(section.pump(storage, pool, records));
        drop(section.take_images());
        section.clear_data();
        let _ = section.take_data_abandoned();
        let _ = section.take_data_completed();
        match state? {
            StepState::Done => {
                section.reclaim(pool);
                return Ok(steps);
            }
            StepState::More if steps < 1_000_000 => {}
            StepState::More => {
                section.reclaim(pool);
                return Err(EpubError::OutOfMemory);
            }
        }
    }
}

pub fn utf8_feed(input: &[u8], seed: u64, out: &mut Vec<u8>) -> bool {
    super::epub::fuzz_utf8_feed(input, seed, out)
}

pub fn css_parse(css: &mut [u8]) -> bool {
    super::epub::fuzz_css_parse(css)
}

/// Build a valid STORE-only three-section EPUB around fuzzed XHTML bytes.
pub fn section_epub(body: &[u8]) -> Vec<u8> {
    let mut document = Vec::with_capacity(body.len() + 25);
    document.extend_from_slice(b"<html><body>");
    document.extend_from_slice(body);
    document.extend_from_slice(b"</body></html>");
    let container = b"<?xml version=\"1.0\"?><container><rootfiles><rootfile full-path=\"OPS/content.opf\"/></rootfiles></container>";
    let opf = b"<package><manifest><item id=\"s0\" href=\"s0.xhtml\" media-type=\"application/xhtml+xml\"/><item id=\"s1\" href=\"s1.xhtml\" media-type=\"application/xhtml+xml\"/><item id=\"s2\" href=\"s2.xhtml\" media-type=\"application/xhtml+xml\"/></manifest><spine><itemref idref=\"s0\"/><itemref idref=\"s1\"/><itemref idref=\"s2\"/></spine></package>";
    let before = b"<html><body><p>prefix</p></body></html>";
    let after = b"<html><body><p>suffix</p></body></html>";
    let entries = [
        ("META-INF/container.xml", container.as_slice()),
        ("OPS/content.opf", opf.as_slice()),
        ("OPS/s0.xhtml", document.as_slice()),
        ("OPS/s1.xhtml", before.as_slice()),
        ("OPS/s2.xhtml", after.as_slice()),
    ];
    store_zip(&entries)
}

fn store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    const LOCAL: u32 = 0x0403_4b50;
    const CDIR: u32 = 0x0201_4b50;
    const EOCD: u32 = 0x0605_4b50;
    let mut out = Vec::new();
    let mut directory = Vec::new();
    let mut offsets = Vec::with_capacity(entries.len());
    for (name, data) in entries {
        offsets.push(out.len() as u32);
        out.extend_from_slice(&LOCAL.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
    }
    for ((name, data), offset) in entries.iter().zip(offsets) {
        directory.extend_from_slice(&CDIR.to_le_bytes());
        directory.extend_from_slice(&[0; 6]);
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&[0; 8]);
        directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(data.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
        directory.extend_from_slice(&[0; 6]);
        directory.extend_from_slice(&[0; 2]);
        directory.extend_from_slice(&[0; 4]);
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let directory_offset = out.len() as u32;
    out.extend_from_slice(&directory);
    out.extend_from_slice(&EOCD.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(directory.len() as u32).to_le_bytes());
    out.extend_from_slice(&directory_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
