//! Shared test fixtures for the emulator flow tests.

use ferris_core::render::Element;
use ferris_core::typography::Font;
use ferris_emulator::Emulator;

/// Whether the reader's visible page shows book content — reading-face text or
/// a figure — as opposed to the sliced open's empty page (#48), which carries
/// only the title strip, chrome, and the progress banner.
#[allow(dead_code)] // each test binary compiles its own copy of this module
pub fn page_has_content(emu: &Emulator) -> bool {
    emu.scene().iter().any(|e| match e {
        Element::Text { font, .. } => {
            matches!(
                font,
                Font::Reading(_)
                    | Font::ReadingTitle(_)
                    | Font::ReadingHeading(_)
                    | Font::ReadingSubheading(_)
                    | Font::ReadingCode
            )
        }
        Element::Image { .. } => true,
        _ => false,
    })
}

/// Run background slices until the sliced open's first content lands — what
/// the device's idle loop does right after an open (#48). Stops if the work
/// runs out first (a broken decode leaves nothing to land on).
#[allow(dead_code)]
pub fn settle_open(emu: &mut Emulator) {
    while !page_has_content(emu) && emu.step_background() {}
}

/// Build a minimal, valid EPUB in memory (STORE/uncompressed entries): a
/// container pointing at an OPF whose spine lists one XHTML document per
/// `(_, body)` section, in order. The DEFLATE decode path is covered by
/// `ferris-core`'s unit tests and by the real book in interactive use; STORE
/// keeps this fixture dependency-free while still exercising the whole
/// open → decode → cache → page flow.
#[allow(dead_code)] // each test binary compiles its own copy of this module
pub fn epub_bytes(sections: &[(&str, &str)]) -> Vec<u8> {
    epub_bytes_full("", "", sections, &[])
}

/// Like [`epub_bytes`], with an EPUB 3 navigation document whose labels come
/// from each section's first tuple field.
#[allow(dead_code)]
pub fn epub_bytes_with_toc(sections: &[(&str, &str)]) -> Vec<u8> {
    let links: String = sections
        .iter()
        .enumerate()
        .map(|(i, (title, _))| format!("<li><a href=\"s{i}.xhtml\">{title}</a></li>"))
        .collect();
    epub_bytes_variant("", "", sections, &[], false, Some(&links))
}

#[allow(dead_code)]
pub fn epub_bytes_with_toc_and_images(
    sections: &[(&str, &str)],
    images: &[(&str, &[u8])],
) -> Vec<u8> {
    let links: String = sections
        .iter()
        .enumerate()
        .map(|(i, (title, _))| format!("<li><a href=\"s{i}.xhtml\">{title}</a></li>"))
        .collect();
    epub_bytes_variant("", "", sections, images, false, Some(&links))
}

/// Like [`epub_bytes_with_toc`], with caller-supplied markup inside the
/// navigation document's root `<ol>`.
#[allow(dead_code)]
pub fn epub_bytes_with_nav(sections: &[(&str, &str)], links: &str) -> Vec<u8> {
    epub_bytes_variant("", "", sections, &[], false, Some(links))
}

/// Standard padded base64, for embedding fixture payloads as `data:` URIs.
#[allow(dead_code)] // each test binary compiles its own copy of this module
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk.first().copied().unwrap_or(0),
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let idx = [
            b[0] >> 2,
            (b[0] << 4 | b[1] >> 4) & 0x3F,
            (b[1] << 2 | b[2] >> 6) & 0x3F,
            b[2] & 0x3F,
        ];
        for (i, &v) in idx.iter().enumerate() {
            if i <= chunk.len() {
                out.push(ALPHABET[v as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Like [`epub_bytes`], with extra binary image entries stored under `OPS/`
/// (referenced from section bodies as e.g. `<img src="tones.png"/>`).
#[allow(dead_code)] // each test binary compiles its own copy of this module
pub fn epub_bytes_with_images(sections: &[(&str, &str)], images: &[(&str, &[u8])]) -> Vec<u8> {
    epub_bytes_full("", "", sections, images)
}

/// An 8-bit grayscale PNG of `w`×`h` with four equal horizontal bands — black,
/// dark gray (85), light gray (170), white — the luminances that dither to the
/// four `Ink` levels exactly, so on-glass assertions are deterministic.
#[allow(dead_code)]
pub fn four_tone_png(w: u32, h: u32) -> Vec<u8> {
    let mut rows = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        let tone = match y * 4 / h {
            0 => 0u8,
            1 => 85,
            2 => 170,
            _ => 255,
        };
        rows.extend(std::iter::repeat_n(tone, w as usize));
    }
    encode_gray_png(w, h, &rows)
}

/// An 8-bit grayscale PNG holding only pure black/white checker pixels — a
/// picture that must *not* engage the grayscale pass.
#[allow(dead_code)]
pub fn bw_png(w: u32, h: u32) -> Vec<u8> {
    let mut rows = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            rows.push(if (x / 8 + y / 8) % 2 == 0 { 0 } else { 255 });
        }
    }
    encode_gray_png(w, h, &rows)
}

/// An 8-bit grayscale PNG of incompressible noise — big enough that its pixel
/// decode spans many background slices (a stand-in for a real multi-MB chart).
#[allow(dead_code)]
pub fn noise_png(w: u32, h: u32) -> Vec<u8> {
    let mut rows = Vec::with_capacity((w * h) as usize);
    let mut lcg = 0x1234_5678u32;
    for _ in 0..w * h {
        lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        rows.push((lcg >> 24) as u8);
    }
    encode_gray_png(w, h, &rows)
}

#[allow(dead_code)]
fn encode_gray_png(w: u32, h: u32, rows: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, w, h);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(rows).expect("png rows");
    }
    out
}

/// Like [`epub_bytes`], with an OPF `<metadata>` block declaring the Dublin
/// Core title/author (both empty = no metadata block).
#[allow(dead_code)]
pub fn epub_bytes_titled(title: &str, author: &str, sections: &[(&str, &str)]) -> Vec<u8> {
    epub_bytes_full(title, author, sections, &[])
}

/// Like [`epub_bytes_titled`], with caller-supplied image entries.
#[allow(dead_code)]
pub fn epub_bytes_titled_with_images(
    title: &str,
    author: &str,
    sections: &[(&str, &str)],
    images: &[(&str, &[u8])],
) -> Vec<u8> {
    epub_bytes_full(title, author, sections, images)
}

/// Like [`epub_bytes`], but with DEFLATEd section entries — the real-book
/// shape: the entry reader inflates in [`OUT_CHUNK`]-sized (8 KB) pieces
/// instead of STORE's 4 KB input chunks, which matters to tests pinning
/// allocation sizes downstream of the decompressed push size.
#[allow(dead_code)]
pub fn epub_bytes_deflated(sections: &[(&str, &str)]) -> Vec<u8> {
    epub_bytes_variant("", "", sections, &[], true, None)
}

/// The real-book combination used by the TTFR stress benchmark: DEFLATEd
/// XHTML sections plus stored image entries.
#[allow(dead_code)]
pub fn epub_bytes_deflated_with_images(
    sections: &[(&str, &str)],
    images: &[(&str, &[u8])],
) -> Vec<u8> {
    epub_bytes_variant("", "", sections, images, true, None)
}

/// The shared builder behind every fixture variant.
fn epub_bytes_full(
    title: &str,
    author: &str,
    sections: &[(&str, &str)],
    images: &[(&str, &[u8])],
) -> Vec<u8> {
    epub_bytes_variant(title, author, sections, images, false, None)
}

fn epub_bytes_variant(
    title: &str,
    author: &str,
    sections: &[(&str, &str)],
    images: &[(&str, &[u8])],
    deflate_sections: bool,
    toc_links: Option<&str>,
) -> Vec<u8> {
    const LOCAL: u32 = 0x0403_4b50;
    const CDIR: u32 = 0x0201_4b50;
    const EOCD: u32 = 0x0605_4b50;

    let mut metadata = String::new();
    if !title.is_empty() || !author.is_empty() {
        metadata.push_str("<metadata>");
        if !title.is_empty() {
            metadata.push_str(&format!("<dc:title>{title}</dc:title>"));
        }
        if !author.is_empty() {
            metadata.push_str(&format!("<dc:creator>{author}</dc:creator>"));
        }
        metadata.push_str("</metadata>");
    }

    let mut manifest = String::new();
    let mut spine = String::new();
    // (name, stored bytes, method, uncompressed size)
    let mut entries: Vec<(String, Vec<u8>, u16, u32)> = Vec::new();
    let store = |data: Vec<u8>| {
        let len = data.len() as u32;
        (data, 0u16, len)
    };
    let (data, method, len) = store(
        b"<?xml version=\"1.0\"?><container><rootfiles>\
          <rootfile full-path=\"OPS/content.opf\"/></rootfiles></container>"
            .to_vec(),
    );
    entries.push(("META-INF/container.xml".into(), data, method, len));
    for (name, bytes) in images {
        let (data, method, len) = store(bytes.to_vec());
        entries.push((format!("OPS/{name}"), data, method, len));
    }
    for (i, (_title, body)) in sections.iter().enumerate() {
        let (id, href) = (format!("s{i}"), format!("s{i}.xhtml"));
        manifest.push_str(&format!(
            "<item id=\"{id}\" href=\"{href}\" media-type=\"application/xhtml+xml\"/>"
        ));
        spine.push_str(&format!("<itemref idref=\"{id}\"/>"));
        let plain = format!("<html><body>{body}</body></html>").into_bytes();
        let (data, method, len) = if deflate_sections {
            let len = plain.len() as u32;
            (miniz_oxide::deflate::compress_to_vec(&plain, 6), 8u16, len)
        } else {
            store(plain)
        };
        entries.push((format!("OPS/{href}"), data, method, len));
    }
    if let Some(links) = toc_links {
        manifest.push_str(
            "<item id=\"nav\" href=\"nav.xhtml\" media-type=\"application/xhtml+xml\" \
             properties=\"nav\"/>",
        );
        let (data, method, len) = store(
            format!(
                "<html xmlns:epub=\"http://www.idpf.org/2007/ops\"><body>\
                 <nav epub:type=\"toc\"><ol>{links}</ol></nav></body></html>"
            )
            .into_bytes(),
        );
        entries.push(("OPS/nav.xhtml".into(), data, method, len));
    }
    let (data, method, len) = store(
        format!(
            "<package>{metadata}<manifest>{manifest}</manifest><spine>{spine}</spine></package>"
        )
        .into_bytes(),
    );
    entries.push(("OPS/content.opf".into(), data, method, len));

    let mut out = Vec::new();
    let mut dir = Vec::new();
    for (name, data, method, uncompressed) in &entries {
        let offset = out.len() as u32;
        out.extend_from_slice(&LOCAL.to_le_bytes());
        out.extend_from_slice(&[0; 4]); // version + flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&[0; 8]); // time/date + crc (unchecked)
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // compressed size
        out.extend_from_slice(&uncompressed.to_le_bytes()); // uncompressed size
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        dir.extend_from_slice(&CDIR.to_le_bytes());
        dir.extend_from_slice(&[0; 6]); // versions + flags
        dir.extend_from_slice(&method.to_le_bytes());
        dir.extend_from_slice(&[0; 8]); // time/date + crc
        dir.extend_from_slice(&(data.len() as u32).to_le_bytes());
        dir.extend_from_slice(&uncompressed.to_le_bytes());
        dir.extend_from_slice(&(name.len() as u16).to_le_bytes());
        dir.extend_from_slice(&[0; 6]); // extra/comment len + disk start
        dir.extend_from_slice(&[0; 2]); // internal attrs
        dir.extend_from_slice(&[0; 4]); // external attrs
        dir.extend_from_slice(&offset.to_le_bytes());
        dir.extend_from_slice(name.as_bytes());
    }
    let dir_offset = out.len() as u32;
    let dir_size = dir.len() as u32;
    out.extend_from_slice(&dir);
    out.extend_from_slice(&EOCD.to_le_bytes());
    out.extend_from_slice(&[0; 4]); // disk numbers
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&dir_size.to_le_bytes());
    out.extend_from_slice(&dir_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}
