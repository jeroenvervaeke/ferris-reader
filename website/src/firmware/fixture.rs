//! Shared test fixtures: a stand-in release and a store pointed at a fake
//! origin, so every module's tests describe the same published bundle.

use std::time::Duration;

use hyper::http::uri::Scheme;
use sha2::{Digest, Sha256};

use super::{config::StoreConfig, hex, IMAGE_NAME};

pub(super) const IMAGE: &[u8] = b"an image that stands in for a released firmware build";
pub(super) const VERSION: &str = "v1.2.3";

pub(super) fn manifest_json(version: &str, image: &[u8]) -> String {
    format!(
        r#"{{
  "version": "{version}",
  "firmware_version": "0.1.2",
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "image_id": "{}",
  "file": "{IMAGE_NAME}",
  "size": {},
  "sha256": "{}"
}}
"#,
        "1".repeat(64),
        image.len(),
        hex(&Sha256::digest(image))
    )
}

pub(super) fn config(authority: &str, ttl: Duration) -> StoreConfig {
    StoreConfig {
        scheme: Scheme::HTTP,
        authority: authority.parse().unwrap(),
        bucket: "bucket".to_owned(),
        prefix: "firmware".to_owned(),
        region: "eu-west-1".to_owned(),
        key_id: "key".to_owned(),
        secret: "secret".to_owned(),
        ttl,
    }
}
