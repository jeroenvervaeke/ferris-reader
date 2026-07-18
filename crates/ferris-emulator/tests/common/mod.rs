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
            matches!(font, Font::Reading(_) | Font::ReadingHeading(_))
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

/// The shared builder behind every fixture variant.
fn epub_bytes_full(
    title: &str,
    author: &str,
    sections: &[(&str, &str)],
    images: &[(&str, &[u8])],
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
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    entries.push((
        "META-INF/container.xml".into(),
        b"<?xml version=\"1.0\"?><container><rootfiles>\
          <rootfile full-path=\"OPS/content.opf\"/></rootfiles></container>"
            .to_vec(),
    ));
    for (name, bytes) in images {
        entries.push((format!("OPS/{name}"), bytes.to_vec()));
    }
    for (i, (_title, body)) in sections.iter().enumerate() {
        let (id, href) = (format!("s{i}"), format!("s{i}.xhtml"));
        manifest.push_str(&format!(
            "<item id=\"{id}\" href=\"{href}\" media-type=\"application/xhtml+xml\"/>"
        ));
        spine.push_str(&format!("<itemref idref=\"{id}\"/>"));
        entries.push((
            format!("OPS/{href}"),
            format!("<html><body>{body}</body></html>").into_bytes(),
        ));
    }
    entries.push((
        "OPS/content.opf".into(),
        format!(
            "<package>{metadata}<manifest>{manifest}</manifest><spine>{spine}</spine></package>"
        )
        .into_bytes(),
    ));

    let mut out = Vec::new();
    let mut dir = Vec::new();
    for (name, data) in &entries {
        let offset = out.len() as u32;
        out.extend_from_slice(&LOCAL.to_le_bytes());
        out.extend_from_slice(&[0; 4]); // version + flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method 0 = STORE
        out.extend_from_slice(&[0; 8]); // time/date + crc (unchecked)
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // compressed size
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // uncompressed size
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        dir.extend_from_slice(&CDIR.to_le_bytes());
        dir.extend_from_slice(&[0; 6]); // versions + flags
        dir.extend_from_slice(&0u16.to_le_bytes()); // method
        dir.extend_from_slice(&[0; 8]); // time/date + crc
        dir.extend_from_slice(&(data.len() as u32).to_le_bytes());
        dir.extend_from_slice(&(data.len() as u32).to_le_bytes());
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
