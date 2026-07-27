//! What a book *is*: recognise its format from the path, resolve where the
//! readable content lives, and name it for the title strip.

use alloc::boxed::Box;
use alloc::string::{String, ToString};

use ferris_hal::{Storage, StorageError};

use crate::book::{EpubError, InflatePool, OpenOptions, Prepared, ZipError};

/// A book's readable content: a plain-text file to page directly, or a prepared
/// EPUB (its section-cache paths plus the resumable background build). The EPUB
/// variant is boxed — it carries the sizeable [`Builder`] — so the enum stays
/// small (it is a transient, moved straight into [`ReaderActivity::open`]).
///
/// [`Builder`]: crate::book::Builder
/// [`ReaderActivity::open`]: super::ReaderActivity::open
pub(super) enum Content {
    Text(String),
    Epub(Box<Prepared>),
}

/// The result of resolving a book path. A book is either readable content or a
/// notice explaining why it cannot be read; callers cannot construct both (or
/// neither).
pub(super) enum ResolvedContent {
    Readable(Content),
    Notice {
        message: &'static str,
        retryable: bool,
    },
}

/// Decide where a book's readable content lives and whether it can be rendered.
/// An EPUB has its first section decoded here (or every section re-decoded when
/// the options request it); a decode failure degrades to a notice rather than
/// an error screen, and saves no reading position.
pub(super) fn resolve_content(
    path: &str,
    options: OpenOptions,
    storage: &mut dyn Storage,
    pool: &mut InflatePool,
    env: &dyn crate::book::EnvFactory,
) -> ResolvedContent {
    crate::profile_scope!("content.resolve");
    match format_of(path) {
        Format::Text => ResolvedContent::Readable(Content::Text(path.to_string())),
        Format::Markdown => ResolvedContent::Notice {
            message: "Markdown support coming soon",
            retryable: false,
        },
        Format::Epub => {
            match env.open_epub(path, storage, options, pool) {
                Ok(prepared) => ResolvedContent::Readable(Content::Epub(Box::new(prepared))),
                Err(EpubError::Zip(ZipError::Storage(StorageError::NotAvailable))) => {
                    ResolvedContent::Notice {
                        message: "No SD card",
                        retryable: true,
                    }
                }
                Err(EpubError::Zip(ZipError::Storage(_))) => ResolvedContent::Notice {
                    message: "Storage error",
                    retryable: true,
                },
                // A decode that ran out of heap gets its own message; everything
                // else (bad zip, malformed EPUB) is one generic notice.
                Err(EpubError::OutOfMemory) => ResolvedContent::Notice {
                    message: "Book too large to open",
                    retryable: false,
                },
                Err(_) => ResolvedContent::Notice {
                    message: "Can't open this EPUB",
                    retryable: false,
                },
            }
        }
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
    /// Markdown: still awaits a real styling pass, so it shows a notice.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::MemStorage;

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
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let env = storage.clone();
        let mut pool = InflatePool::new();
        let resolved = resolve_content(
            "/Books/a.txt",
            OpenOptions {
                cache: crate::book::CachePolicy::Reuse,
                image_width: 480,
                target: None,
                fast_target: false,
                index_images: true,
                restore_window: crate::book::RestoreWindow::default(),
            },
            &mut storage,
            &mut pool,
            &env,
        );
        assert!(matches!(
            resolved,
            ResolvedContent::Readable(Content::Text(path)) if path == "/Books/a.txt"
        ));
    }

    #[test]
    fn resolve_content_shows_a_notice_for_markdown() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        let env = storage.clone();
        let mut pool = InflatePool::new();
        let resolved = resolve_content(
            "/Books/a.md",
            OpenOptions {
                cache: crate::book::CachePolicy::Reuse,
                image_width: 480,
                target: None,
                fast_target: false,
                index_images: true,
                restore_window: crate::book::RestoreWindow::default(),
            },
            &mut storage,
            &mut pool,
            &env,
        );
        assert!(matches!(
            resolved,
            ResolvedContent::Notice {
                message: "Markdown support coming soon",
                retryable: false
            }
        ));
    }

    #[test]
    fn resolve_content_degrades_a_broken_epub_to_a_notice() {
        let mut storage = crate::book::SyncEnv::new(MemStorage::default());
        storage.with_sync(|s, _| s.seed("/Books/broken.epub", b"this is not a zip archive"));
        let env = storage.clone();
        let mut pool = InflatePool::new();
        let resolved = resolve_content(
            "/Books/broken.epub",
            OpenOptions {
                cache: crate::book::CachePolicy::Reuse,
                image_width: 480,
                target: None,
                fast_target: false,
                index_images: true,
                restore_window: crate::book::RestoreWindow::default(),
            },
            &mut storage,
            &mut pool,
            &env,
        );
        assert!(matches!(
            resolved,
            ResolvedContent::Notice {
                message: "Can't open this EPUB",
                retryable: false
            }
        ));
    }

    #[test]
    fn resolve_content_makes_storage_errors_retryable() {
        let memory = MemStorage {
            broken: true,
            ..MemStorage::default()
        };
        let mut storage = crate::book::SyncEnv::new(memory);
        let env = storage.clone();
        let mut pool = InflatePool::new();
        let resolved = resolve_content(
            "/Books/book.epub",
            OpenOptions {
                cache: crate::book::CachePolicy::Reuse,
                image_width: 480,
                target: None,
                fast_target: false,
                index_images: true,
                restore_window: crate::book::RestoreWindow::default(),
            },
            &mut storage,
            &mut pool,
            &env,
        );
        assert!(matches!(
            resolved,
            ResolvedContent::Notice {
                message: "No SD card",
                retryable: true
            }
        ));
    }
}
