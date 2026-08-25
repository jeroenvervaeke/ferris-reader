//! The published release manifest, parsed at the trust boundary.
//!
//! Anything the object store returns is untrusted until it has been through
//! here. Parsing yields types the rest of the module can use without
//! re-checking: a version that is safe to put in an object key, and a digest
//! that is known to be lowercase hexadecimal.

use serde::Deserialize;

use super::{lowercase_hex, IMAGE_NAME};

/// The OTA app slot bounds the image; anything larger cannot be flashed.
pub(super) const MAX_IMAGE: usize = 0x64_0000;
const MIN_IMAGE: usize = 24;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Release {
    pub(super) version: ReleaseVersion,
    pub(super) size: usize,
    pub(super) sha256: Sha256Hex,
}

/// A release folder name, parsed before it is ever used as an object key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ReleaseVersion(pub(super) String);

/// A lowercase hexadecimal SHA-256 digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Sha256Hex(pub(super) String);

impl ReleaseVersion {
    pub(super) fn parse(value: &str) -> Result<Self, String> {
        let valid = (1..=64).contains(&value.len())
            && !value.starts_with('.')
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_+".contains(&byte));
        if valid {
            Ok(Self(value.to_owned()))
        } else {
            Err(format!("invalid release version {value:?}"))
        }
    }
}

impl Sha256Hex {
    fn parse(value: &str) -> Result<Self, String> {
        if lowercase_hex(value, 64) {
            Ok(Self(value.to_owned()))
        } else {
            Err(format!("invalid SHA-256 {value:?}"))
        }
    }
}

/// The published manifest schema. Unknown or missing fields mean the publisher
/// and this server disagree, which is never safe to serve.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: String,
    firmware_version: String,
    commit: String,
    image_id: String,
    file: String,
    size: usize,
    sha256: String,
}

pub(super) fn parse_release(bytes: &[u8]) -> Result<Release, String> {
    let manifest: Manifest =
        serde_json::from_slice(bytes).map_err(|error| format!("unreadable manifest: {error}"))?;
    if manifest.file != IMAGE_NAME {
        return Err(format!("unexpected firmware filename {:?}", manifest.file));
    }
    if !(MIN_IMAGE..=MAX_IMAGE).contains(&manifest.size) {
        return Err(format!("invalid firmware size {}", manifest.size));
    }
    // The same identity rules the browser applies, so this server never caches
    // a manifest the installer is going to reject.
    if manifest.firmware_version.is_empty()
        || manifest.firmware_version.len() >= 32
        || manifest.firmware_version.contains('\0')
        || !lowercase_hex(&manifest.image_id, 64)
        || !lowercase_hex(&manifest.commit, 40)
    {
        return Err("invalid firmware identity".to_owned());
    }
    Ok(Release {
        version: ReleaseVersion::parse(&manifest.version)?,
        size: manifest.size,
        sha256: Sha256Hex::parse(&manifest.sha256)?,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        super::fixture::{manifest_json, IMAGE, VERSION},
        *,
    };

    #[test]
    fn accepts_the_published_manifest() {
        use sha2::{Digest, Sha256};

        let release = parse_release(manifest_json(VERSION, IMAGE).as_bytes()).unwrap();
        assert_eq!(release.version.0, VERSION);
        assert_eq!(release.size, IMAGE.len());
        assert_eq!(release.sha256.0, super::super::hex(&Sha256::digest(IMAGE)));
    }

    #[test]
    fn rejects_a_manifest_with_an_unknown_field() {
        let manifest = manifest_json(VERSION, IMAGE).replace('{', r#"{"extra": 1,"#);
        assert!(parse_release(manifest.as_bytes()).is_err());
    }

    #[test]
    fn rejects_a_manifest_missing_a_field() {
        let manifest = manifest_json(VERSION, IMAGE).replace(r#""commit""#, r#""commitish""#);
        assert!(parse_release(manifest.as_bytes()).is_err());
    }

    #[test]
    fn rejects_a_manifest_naming_another_file() {
        let manifest = manifest_json(VERSION, IMAGE).replace(IMAGE_NAME, "ferris-reader-x4.bin");
        assert!(parse_release(manifest.as_bytes()).is_err());
    }

    #[test]
    fn rejects_a_manifest_with_an_unflashable_size() {
        for size in ["23", "6553601"] {
            let manifest = manifest_json(VERSION, IMAGE).replace(
                &format!(r#""size": {}"#, IMAGE.len()),
                &format!(r#""size": {size}"#),
            );
            assert!(
                parse_release(manifest.as_bytes()).is_err(),
                "accepted {size}"
            );
        }
    }

    #[test]
    fn rejects_a_manifest_with_an_uppercase_digest() {
        use sha2::{Digest, Sha256};

        let digest = super::super::hex(&Sha256::digest(IMAGE));
        let manifest = manifest_json(VERSION, IMAGE).replace(&digest, &digest.to_uppercase());
        assert!(parse_release(manifest.as_bytes()).is_err());
    }

    #[test]
    fn rejects_a_manifest_with_a_broken_firmware_identity() {
        for (field, value) in [
            (
                r#""firmware_version": "0.1.2""#,
                r#""firmware_version": """#,
            ),
            (
                r#""commit": "0123456789abcdef0123456789abcdef01234567""#,
                r#""commit": "0123456789ABCDEF0123456789abcdef01234567""#,
            ),
        ] {
            let manifest = manifest_json(VERSION, IMAGE).replace(field, value);
            assert!(
                parse_release(manifest.as_bytes()).is_err(),
                "accepted {value}"
            );
        }
    }

    #[test]
    fn rejects_a_version_that_escapes_its_release_folder() {
        for version in ["../latest", "..", ".", "a/b", "", "v1 2", &"v".repeat(65)] {
            assert!(
                ReleaseVersion::parse(version).is_err(),
                "accepted version {version:?}"
            );
        }
        for version in ["v1.2.3", "v1.2.3-rc.1", "local-7dda15a", "1.0.0+build_2"] {
            assert!(
                ReleaseVersion::parse(version).is_ok(),
                "rejected version {version:?}"
            );
        }
    }
}
