//! Shared test fixtures for the emulator flow tests.

/// Build a minimal, valid EPUB in memory (STORE/uncompressed entries): a
/// container pointing at an OPF whose spine lists one XHTML document per
/// `(_, body)` section, in order. The DEFLATE decode path is covered by
/// `ferris-core`'s unit tests and by the real book in interactive use; STORE
/// keeps this fixture dependency-free while still exercising the whole
/// open → decode → cache → page flow.
pub fn epub_bytes(sections: &[(&str, &str)]) -> Vec<u8> {
    epub_bytes_titled("", "", sections)
}

/// Like [`epub_bytes`], with an OPF `<metadata>` block declaring the Dublin
/// Core title/author (both empty = no metadata block).
pub fn epub_bytes_titled(title: &str, author: &str, sections: &[(&str, &str)]) -> Vec<u8> {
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
