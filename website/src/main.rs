use std::{env, io, net::SocketAddr, path::Path, process};

use axum::{
    http::{
        header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY},
        HeaderValue,
    },
    Router,
};
use tokio::net::TcpListener;
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer};

mod firmware;

const CSP: &str = "default-src 'none'; base-uri 'none'; connect-src 'self'; font-src 'self'; form-action 'none'; frame-ancestors 'none'; img-src 'self' data:; object-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'";

/// The firmware routes come from the release object store when one is
/// configured, and from `public/firmware` otherwise, which is how a local
/// build serves a bundle staged by `scripts/web_release.py`. The live
/// emulator's books are served under `/library` straight from the test-book
/// corpus (`testdata/books`), so the site and the tests share one copy.
fn app(
    public_dir: impl AsRef<Path>,
    library_dir: impl AsRef<Path>,
    store: Option<firmware::ReleaseStore>,
) -> Router {
    let router = match store {
        Some(store) => Router::new().merge(firmware::router(store)),
        None => Router::new(),
    };
    router
        .nest_service("/library", ServeDir::new(library_dir))
        .fallback_service(ServeDir::new(public_dir).append_index_html_on_directories(true))
        .layer(SetResponseHeaderLayer::overriding(
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(CSP),
        ))
        .layer(SetResponseHeaderLayer::overriding(
            CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let address = env::var("BIND")
        .unwrap_or_else(|_| "0.0.0.0:8080".into())
        .parse::<SocketAddr>()
        .expect("BIND must be an IP address and port, for example 0.0.0.0:8080");
    let public_dir = env::var("PUBLIC_DIR").unwrap_or_else(|_| "public".into());
    let library_dir = env::var("LIBRARY_DIR").unwrap_or_else(|_| "../testdata/books".into());
    if !Path::new(&library_dir).is_dir() {
        eprintln!(
            "library: {library_dir} is not a directory (set LIBRARY_DIR to the test-book corpus)"
        );
        process::exit(1);
    }
    let store = firmware::ReleaseStore::from_env().unwrap_or_else(|error| {
        eprintln!("firmware: {error}");
        process::exit(1)
    });
    if store.is_none() {
        // Without a store and without a staged bundle the firmware routes
        // would answer 404 forever while the site itself kept returning 200,
        // so a liveness probe would never notice.
        let manifest = Path::new(&public_dir).join("firmware").join("release.json");
        if !manifest.is_file() {
            eprintln!(
                "firmware: no S3_ENDPOINT is configured and there is no staged bundle at {}",
                manifest.display()
            );
            process::exit(1);
        }
        println!("Ferris Reader website serving firmware from {public_dir}");
    }
    let app = app(public_dir, library_dir, store);
    let listener = TcpListener::bind(address).await?;
    println!("Ferris Reader website listening on http://{address}");
    axum::serve(listener, app).await
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    const APP_JS: &str = include_str!("../public/app.js");
    const CSS: &str = include_str!("../public/styles.css");
    const EMULATOR_LOADER: &str = include_str!("../public/emulator.js");
    const FLASHER_LOADER: &str = include_str!("../public/flasher.js");
    const PAGE: &str = include_str!("../public/index.html");
    const ORCHESTRATOR: &str = include_str!("../flasher/src/browser.rs");
    const RETRY: &str = include_str!("../flasher/src/browser/retry.rs");
    const JS: &str = include_str!("../flasher/src/browser/js.rs");
    const SERIAL: &str = include_str!("../flasher/src/browser/serial.rs");
    const BROWSER_MODULES: &[&str] = &[
        ORCHESTRATOR,
        JS,
        include_str!("../flasher/src/browser/release.rs"),
        RETRY,
        SERIAL,
        include_str!("../flasher/src/browser/ui.rs"),
    ];

    #[test]
    fn publishes_search_and_social_metadata() {
        for tag in [
            r#"<title>Ferris Reader — Xteink X3 &amp; X4 firmware</title>"#,
            r#"<link rel="canonical" href="https://ferrisreader.com/">"#,
            r#"<link rel="icon" type="image/png" sizes="64x64" href="/assets/favicon.png">"#,
            r#"<meta property="og:title" content="Ferris Reader — Xteink X3 &amp; X4 firmware">"#,
            r#"<meta property="og:description" content="Fast, open-source Rust firmware for technical books on Xteink X3 and X4 e-readers.">"#,
            r#"<meta property="og:url" content="https://ferrisreader.com/">"#,
            r#"<meta property="og:image" content="https://ferrisreader.com/assets/social-card.png">"#,
            r#"<meta property="og:image:width" content="1200">"#,
            r#"<meta property="og:image:height" content="630">"#,
            r#"<meta name="twitter:card" content="summary_large_image">"#,
            r#"<meta name="twitter:title" content="Ferris Reader — Xteink X3 &amp; X4 firmware">"#,
            r#"<meta name="twitter:description" content="Fast, open-source Rust firmware for technical books on Xteink X3 and X4 e-readers.">"#,
            r#"<meta name="twitter:image" content="https://ferrisreader.com/assets/social-card.png">"#,
            // Impact's verifier matches its snippet literally, quotes and `value=` included.
            r#"<meta name='impact-site-verification' value='92c6724e-f027-4d02-8cab-4be621d5e78d'>"#,
        ] {
            assert!(PAGE.contains(tag), "missing metadata: {tag}");
        }

        assert!(PAGE.contains("Both Xteink X3 and X4 are fully supported."));
        assert_png_size(
            include_bytes!("../public/assets/social-card.png"),
            1200,
            630,
        );
        assert_png_size(include_bytes!("../public/assets/favicon.png"), 64, 64);
    }

    #[test]
    fn marks_every_xteink_store_affiliate_link_sponsored() {
        const URL: &str = "https://go.sjv.io/c/7767965/3930529/54011";
        let sponsored = format!(r#"<a href="{URL}" rel="sponsored">"#);

        // Search engines require affiliate links to be marked, so no copy may omit it.
        assert_eq!(PAGE.matches(URL).count(), 2, "nav and footer links");
        assert_eq!(PAGE.matches(&sponsored).count(), 2, "unsponsored copy");
    }

    #[test]
    fn hides_benchmark_placeholder_until_measured() {
        // #242 flips this once the chart shows measured TTFR results.
        for marker in [
            r#"<section class="benchmarks" id="benchmarks" hidden>"#,
            r##"<a href="#benchmarks" hidden>Benchmarks</a>"##,
        ] {
            assert!(PAGE.contains(marker), "benchmarks not hidden: {marker}");
        }
    }

    #[test]
    fn ships_the_rust_web_installer_controls() {
        for marker in [
            "<script type=\"module\" src=\"flasher.js\"></script>",
            "id=\"flash-action\"",
            "id=\"flash-progress\"",
            "id=\"flash-message\" role=\"status\"",
            "No device access is requested automatically.",
        ] {
            assert!(PAGE.contains(marker), "missing installer marker: {marker}");
        }
        assert!(!PAGE.contains("Prototype only"));
        assert!(!PAGE.contains("flash-confirmation"));
        assert!(!BROWSER_MODULES
            .iter()
            .any(|source| source.contains("confirm_with_message")));
        assert!(FLASHER_LOADER.contains("from '/wasm/ferris_reader_web_flasher.js'"));
    }

    #[test]
    fn ships_the_live_emulator() {
        for marker in [
            r#"<button class="button button-primary" id="emulator-launch" type="button">"#,
            r#"<canvas id="emulator-screen" width="528" height="792" hidden"#,
            r#"id="emulator-overlay" role="status" aria-live="polite" hidden"#,
            r#"<div class="emulated-device idle" id="emulator-device" tabindex="-1" role="group""#,
            r#"<svg class="x3-shell" viewBox="0 0 710 1035" role="group" aria-label="Xteink X3 buttons">"#,
            r#"id="emulator-fullscreen" type="button" hidden"#,
            r#"<input id="emulator-upload" type="file" accept=".epub,.txt,.md" multiple hidden>"#,
            r#"<button class="button button-secondary" id="emulator-upload-button" type="button">"#,
            "Nothing is uploaded.",
        ] {
            assert!(PAGE.contains(marker), "missing emulator marker: {marker}");
        }
        for button in ["power", "up", "down", "back", "confirm", "left", "right"] {
            let control = format!(
                r#"<g data-button="{button}" role="button" tabindex="-1" aria-disabled="true" aria-label="#
            );
            assert_eq!(PAGE.matches(&control).count(), 1, "{button} control");
        }
        // Every emulator CTA reaches the live experience; the prototype's
        // dead link and localhost chrome are gone.
        assert!(!PAGE.contains(r##"href="#""##));
        assert!(!PAGE.contains("localhost"));
        assert_eq!(
            PAGE.matches(r##"href="#emulator""##).count(),
            3,
            "nav, hero, scroll cue"
        );
        assert!(EMULATOR_LOADER.contains("import('/wasm/ferris_reader_web_emulator.js')"));
        assert!(EMULATOR_LOADER.contains("could not start"));
        assert!(EMULATOR_LOADER
            .contains("uploadButton.addEventListener('click', () => upload.click())"));
        assert!(!PAGE.contains("emulator-hint"));
        assert!(
            !CSS.contains("--orange")
                || !CSS
                    .split("Live emulator")
                    .nth(1)
                    .unwrap()
                    .contains("--orange")
        );

        // Every book the page seeds exists in the shared test-book corpus, and
        // the card names it gives them are unique.
        let corpus = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../testdata/books"));
        let entries: Vec<(String, String)> = EMULATOR_LOADER
            .split_once("const LIBRARY = [")
            .unwrap()
            .1
            .split_once("];")
            .unwrap()
            .0
            .lines()
            .filter_map(|line| {
                let file = line.split_once("file: '")?.1.split_once('\'')?.0;
                let name = line.split_once("name: '")?.1.split_once('\'')?.0;
                Some((file.to_owned(), name.to_owned()))
            })
            .collect();
        assert!(entries.len() >= 4, "{entries:?}");
        for (file, name) in &entries {
            assert!(
                corpus.join(file).is_file(),
                "{file} is not in testdata/books"
            );
            assert!(name.ends_with(".epub"), "{name}");
        }
        let mut names: Vec<&str> = entries.iter().map(|(_, name)| name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), entries.len(), "duplicate card names");
        assert!(EMULATOR_LOADER.contains("const OPEN_AT_START = 'Einstein - Relativity.epub';"));
        assert!(names.contains(&"Einstein - Relativity.epub"));
    }

    #[test]
    fn page_has_no_remote_or_inline_runtime_content() {
        let mut rest = PAGE;
        let mut scripts = Vec::new();
        while let Some(start) = rest.find("<script") {
            rest = &rest[start..];
            let tag_end = rest.find('>').unwrap();
            let close = rest.find("</script>").unwrap();
            scripts.push(&rest[..=tag_end]);
            assert!(rest[tag_end + 1..close].trim().is_empty());
            rest = &rest[close + "</script>".len()..];
        }
        assert_eq!(
            scripts,
            [
                r#"<script defer src="app.js">"#,
                r#"<script type="module" src="emulator.js">"#,
                r#"<script type="module" src="flasher.js">"#,
            ]
        );
        assert!(!PAGE.contains("application/ld+json"));
        assert!(!PAGE.contains(" src=\"http"));
        assert!(!PAGE.contains("<style"));
        assert!(!PAGE.to_ascii_lowercase().contains("javascript:"));
        assert_no_inline_attributes(PAGE);
        assert!(!APP_JS.contains(".style"));
        assert!(!APP_JS.contains("lottie"));
        assert!(!APP_JS.contains("http:"));
        assert!(!APP_JS.contains("https:"));
        assert!(!FLASHER_LOADER.contains("http:"));
        assert!(!FLASHER_LOADER.contains("https:"));
        assert!(!EMULATOR_LOADER.contains("http:"));
        assert!(!EMULATOR_LOADER.contains("https:"));
        assert!(!EMULATOR_LOADER.contains(".style"));
        assert!(!CSS.contains("@import"));
        assert!(!CSS.contains("http:"));
        assert!(!CSS.contains("https:"));
        assert!(!CSS.contains("lottie"));
    }

    #[test]
    fn webserial_promises_are_not_poisoned_by_timeouts() {
        let open = SERIAL
            .split_once("pub(super) async fn open")
            .unwrap()
            .1
            .split_once("pub(super) fn port_clone")
            .unwrap()
            .0;
        assert!(open.contains("await_call(&port, \"open\""));
        assert!(!open.contains("with_timeout"));

        let read = SERIAL.split_once("async fn read(&mut self").unwrap().1;
        assert_eq!(
            read.matches("promise_call(&self.reader, \"read\"").count(),
            1
        );
        assert_eq!(read.matches("self.pending_read = None").count(), 2);
        assert!(read.contains("Ok(None) => return Err(READ_TIMEOUT.into())"));
        let success = read
            .split_once("Ok(Some(result)) =>")
            .unwrap()
            .1
            .split_once("Err(error) =>")
            .unwrap()
            .0;
        assert!(success.contains("self.pending_read = None"));
        let rejection = read.split_once("Err(error) =>").unwrap().1;
        assert!(rejection.contains("self.pending_read = None"));
        assert!(rejection.contains("return Err(error)"));

        let timeout = JS
            .split_once("pub(super) async fn with_timeout")
            .unwrap()
            .1
            .split_once("pub(super) async fn pause")
            .unwrap()
            .0;
        assert!(timeout.contains("Promise::new(&mut |resolve, _|"));
        assert!(timeout.contains("map_err(js_message)?"));
    }

    #[test]
    fn completion_is_gated_by_restart_identity_and_confirmation() {
        assert_eq!(RETRY.matches("\n    Ok(true)\n").count(), 1);
        let install = ORCHESTRATOR
            .split_once("async fn install")
            .unwrap()
            .1
            .split_once("async fn close_only")
            .unwrap()
            .0;
        // Recovery entry is proved, not assumed: a reader that landed back in
        // its application is retried rather than reported as unresponsive.
        assert!(
            install.find("release.download").unwrap()
                < install.find("enter_recovery_confirmed(serial)").unwrap()
        );
        assert!(
            install.find("release.verify_image").unwrap()
                < install.find("session.booted_image_matches").unwrap()
        );
        assert!(
            install.find("session.booted_image_matches").unwrap()
                < install.find(".install(&plan").unwrap()
        );
        assert!(!install.contains("try_query_identity"));
        let completion = RETRY
            .split_once("async fn complete_after_boot")
            .unwrap()
            .1
            .split_once("async fn restart_and_verify")
            .unwrap()
            .0;
        assert!(
            completion.find("restart_and_verify").unwrap() < completion.find("Ok(true)").unwrap()
        );

        let restart = RETRY
            .split_once("async fn restart_and_verify")
            .unwrap()
            .1
            .split_once("async fn restart_and_query")
            .unwrap()
            .0;
        assert!(
            restart.find("restart_and_query").unwrap() < restart.find("require_runtime").unwrap()
        );
        let query = RETRY
            .split_once("async fn restart_and_query")
            .unwrap()
            .1
            .split_once("async fn restart_and_reopen")
            .unwrap()
            .0;
        assert!(query.find("restart_and_reopen").unwrap() < query.find("query_identity").unwrap());
        let reopen = RETRY
            .split_once("async fn restart_and_reopen")
            .unwrap()
            .1
            .split_once("async fn cleanup_unconfirmed")
            .unwrap()
            .0;
        // Reopening the port already resets the reader. A second reset here
        // would cost the candidate the single boot the bootloader promotes it
        // on, aborting and rolling it back before it could be confirmed.
        assert!(!reopen.contains("serial.restart().await"));
        assert!(
            reopen.find("serial.close().await").unwrap()
                < reopen.find("BrowserSerial::reopen").unwrap()
        );

        let confirmation = RETRY
            .split_once("async fn confirm_then_complete")
            .unwrap()
            .1
            .split_once("async fn restart_and_verify")
            .unwrap()
            .0;
        assert!(
            confirmation.find("session.confirm").unwrap()
                < confirmation.find("complete_after_boot").unwrap()
        );
        assert!(confirmation.contains("cleanup_unconfirmed(session.into_channel(), error)"));
    }

    fn assert_png_size(image: &[u8], width: u32, height: u32) {
        assert!(image.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(u32::from_be_bytes(image[16..20].try_into().unwrap()), width);
        assert_eq!(
            u32::from_be_bytes(image[20..24].try_into().unwrap()),
            height
        );
    }

    fn assert_no_inline_attributes(page: &str) {
        for tag in page
            .split('<')
            .skip(1)
            .filter_map(|tag| tag.split_once('>'))
        {
            let source: String = tag
                .0
                .to_ascii_lowercase()
                .chars()
                .map(|character| {
                    if character.is_ascii_whitespace() {
                        ' '
                    } else {
                        character
                    }
                })
                .collect();
            for (index, _) in source.match_indices(' ') {
                let tail = &source[index + 1..];
                let end = tail
                    .find(|character: char| character.is_ascii_whitespace() || character == '=')
                    .unwrap_or(tail.len());
                let name = &tail[..end];
                let assigned = tail[end..].trim_start().starts_with('=');
                if assigned {
                    assert_ne!(name, "style", "inline style attribute");
                    assert!(
                        !(name.len() > 2
                            && name.starts_with("on")
                            && name[2..]
                                .chars()
                                .all(|character| character.is_ascii_alphabetic())),
                        "inline event handler: {name}"
                    );
                }
            }
        }
    }
}
