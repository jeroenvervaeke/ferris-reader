use std::{env, io, net::SocketAddr};

use axum::Router;
use tokio::net::TcpListener;
use tower_http::services::ServeDir;

#[tokio::main]
async fn main() -> io::Result<()> {
    let address = env::var("BIND")
        .unwrap_or_else(|_| "0.0.0.0:8080".into())
        .parse::<SocketAddr>()
        .expect("BIND must be an IP address and port, for example 0.0.0.0:8080");
    let public_dir = env::var("PUBLIC_DIR").unwrap_or_else(|_| "public".into());
    let app = Router::new()
        .fallback_service(ServeDir::new(public_dir).append_index_html_on_directories(true));
    let listener = TcpListener::bind(address).await?;
    println!("Ferris Reader website listening on http://{address}");
    axum::serve(listener, app).await
}

#[cfg(test)]
mod tests {
    const PAGE: &str = include_str!("../public/index.html");
    const BROWSER_MODULES: &[&str] = &[
        include_str!("../flasher/src/browser.rs"),
        include_str!("../flasher/src/browser/js.rs"),
        include_str!("../flasher/src/browser/release.rs"),
        include_str!("../flasher/src/browser/serial.rs"),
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
            r#"<script type="application/ld+json">"#,
            r#""@context": "https://schema.org""#,
            r#""@type": "WebSite""#,
            r#""name": "Ferris Reader""#,
            r#""url": "https://ferrisreader.com/""#,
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
    fn ships_the_rust_web_installer_controls() {
        for marker in [
            "/wasm/ferris_reader_web_flasher.js",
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
    }

    fn assert_png_size(image: &[u8], width: u32, height: u32) {
        assert!(image.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(u32::from_be_bytes(image[16..20].try_into().unwrap()), width);
        assert_eq!(
            u32::from_be_bytes(image[20..24].try_into().unwrap()),
            height
        );
    }
}
