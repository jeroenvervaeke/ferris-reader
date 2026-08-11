//! What a book *is*: recognise its format from the path, resolve where the
//! readable content lives, and name it for the title strip.

use alloc::string::{String, ToString};

/// Directly pageable formats. EPUB never enters this type: it is opened by the
/// decoder service and returned to the reader as cache metadata.
pub(super) enum Content {
    Text(String),
    Markdown(String),
}

pub(super) fn resolve_content(path: &str) -> Option<Content> {
    match format_of(path) {
        Format::Text => Some(Content::Text(path.to_string())),
        Format::Markdown => Some(Content::Markdown(path.to_string())),
        Format::Epub => None,
    }
}

/// Book title for the strip: file name without directory or extension.
pub(super) fn display_name(path: &str) -> &str {
    let name = path.rsplit_once('/').map(|(_, n)| n).unwrap_or(path);
    name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name)
}

/// A recognised book format, by file extension.
enum Format {
    /// Plain text (`.txt` and anything unrecognised): read directly.
    Text,
    /// Markdown: parsed directly into the shared document IR.
    Markdown,
    /// EPUB: decoded to a structured block cache, then paged from it.
    Epub,
}

fn format_of(path: &str) -> Format {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some(ext) if ext.eq_ignore_ascii_case("epub") => Format::Epub,
        Some(ext) if ext.eq_ignore_ascii_case("md") => Format::Markdown,
        _ => Format::Text,
    }
}

pub(super) fn is_epub(path: &str) -> bool {
    matches!(format_of(path), Format::Epub)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn display_name_strips_directory_and_extension() {
        assert_eq!(
            display_name("/Books/The Silent Meadow.txt"),
            "The Silent Meadow"
        );
        assert_eq!(display_name("/notes"), "notes");
        assert_eq!(display_name("plain.md"), "plain");
    }

    #[test]
    fn format_is_detected_by_extension() {
        assert!(matches!(format_of("/a.txt"), Format::Text));
        assert!(matches!(format_of("/README"), Format::Text)); // no extension
        assert!(matches!(format_of("/book.epub"), Format::Epub));
        assert!(matches!(format_of("/book.EPUB"), Format::Epub)); // case-insensitive
        assert!(matches!(format_of("/notes.md"), Format::Markdown));
        assert!(matches!(format_of("/notes.MD"), Format::Markdown));
    }

    #[test]
    fn resolve_content_pages_a_txt_directly() {
        let resolved = resolve_content("/Books/a.txt");
        assert!(matches!(
            resolved,
            Some(Content::Text(path)) if path == "/Books/a.txt"
        ));
    }

    #[test]
    fn resolve_content_pages_markdown_directly() {
        let resolved = resolve_content("/Books/a.md");
        assert!(matches!(
            resolved,
            Some(Content::Markdown(path)) if path == "/Books/a.md"
        ));
    }

    #[test]
    fn epub_is_reserved_for_the_decoder_service() {
        assert!(resolve_content("/Books/book.epub").is_none());
    }
}
