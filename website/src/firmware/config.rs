//! Deployment settings for the release object store.
//!
//! Every value arrives as a string from the environment and is parsed once,
//! here, so the rest of the module works with settings that are already known
//! to be usable — an origin that is a bare origin, a bucket that is one path
//! segment, a prefix that cannot produce an empty key segment.

use std::{env, time::Duration};

use hyper::{
    http::uri::{Authority, Scheme},
    Uri,
};

/// Every setting that only means something alongside `S3_ENDPOINT`. Naming one
/// without the endpoint is a deployment mistake, not a reason to quietly fall
/// back to the local bundle, so the whole list is checked and not just the
/// credentials.
pub(super) const ENDPOINT_SETTINGS: &[&str] = &[
    "S3_BUCKET",
    "S3_ACCESS_KEY_ID",
    "S3_SECRET_ACCESS_KEY",
    "S3_REGION",
    "S3_PREFIX",
    "FIRMWARE_TTL_SECONDS",
];
const DEFAULT_TTL: u64 = 300;

pub(super) struct StoreConfig {
    pub(super) scheme: Scheme,
    pub(super) authority: Authority,
    pub(super) bucket: String,
    pub(super) prefix: String,
    pub(super) region: String,
    pub(super) key_id: String,
    pub(super) secret: String,
    pub(super) ttl: Duration,
}

impl StoreConfig {
    /// The configured store, or `None` when `S3_ENDPOINT` is unset and the
    /// firmware is served from the local `public/firmware` directory instead.
    /// A half-configured store is an error, never a silent fallback.
    pub(super) fn from_env() -> Result<Option<Self>, String> {
        Self::from_settings(&optional)
    }

    /// `from_env` against an arbitrary setting source, so every branch of the
    /// configuration contract is testable without mutating the process
    /// environment.
    pub(super) fn from_settings(
        setting: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, String> {
        let required = |name: &str| {
            setting(name).ok_or_else(|| format!("{name} must be set alongside S3_ENDPOINT"))
        };
        let Some(endpoint) = setting("S3_ENDPOINT") else {
            for name in ENDPOINT_SETTINGS {
                if setting(name).is_some() {
                    return Err(format!("{name} is set but S3_ENDPOINT is missing"));
                }
            }
            return Ok(None);
        };
        let (scheme, authority) = origin(&endpoint)?;
        let ttl = match setting("FIRMWARE_TTL_SECONDS") {
            Some(value) => value
                .parse::<u64>()
                .map_err(|_| "FIRMWARE_TTL_SECONDS must be a whole number of seconds".to_owned())?,
            None => DEFAULT_TTL,
        };
        Ok(Some(Self {
            scheme,
            authority,
            bucket: bucket(&required("S3_BUCKET")?)?,
            prefix: match setting("S3_PREFIX") {
                Some(value) => prefix(&value)?,
                None => "firmware".to_owned(),
            },
            region: setting("S3_REGION").unwrap_or_else(|| "us-east-1".to_owned()),
            key_id: required("S3_ACCESS_KEY_ID")?,
            secret: required("S3_SECRET_ACCESS_KEY")?,
            ttl: Duration::from_secs(ttl),
        }))
    }
}

fn origin(endpoint: &str) -> Result<(Scheme, Authority), String> {
    let uri = endpoint
        .parse::<Uri>()
        .map_err(|error| format!("S3_ENDPOINT is not a URL: {error}"))?;
    let scheme = uri
        .scheme()
        .filter(|scheme| *scheme == &Scheme::HTTP || *scheme == &Scheme::HTTPS)
        .ok_or_else(|| "S3_ENDPOINT must start with http:// or https://".to_owned())?;
    let authority = uri
        .authority()
        .ok_or_else(|| "S3_ENDPOINT must name a host".to_owned())?;
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return Err("S3_ENDPOINT must be a bare origin, without a path".to_owned());
    }
    // The authority is signed as the `Host` header, so credentials embedded in
    // it would sign something hyper never sends.
    if authority.as_str().contains('@') {
        return Err("S3_ENDPOINT must not embed credentials".to_owned());
    }
    Ok((scheme.clone(), authority.clone()))
}

/// A bucket is one path segment. A slash inside it would be percent-encoded
/// into that segment and silently address a bucket that does not exist.
fn bucket(value: &str) -> Result<String, String> {
    if value.contains('/') {
        return Err(format!("S3_BUCKET must not contain a slash: {value:?}"));
    }
    Ok(value.to_owned())
}

/// Surrounding or doubled slashes would become empty key segments, asking the
/// store for `//latest/release.json` — a 404 the operator reads as a missing
/// release rather than as the typo it is.
fn prefix(value: &str) -> Result<String, String> {
    let trimmed = value.trim_matches('/');
    if trimmed.is_empty() || trimmed.contains("//") {
        return Err(format!("S3_PREFIX must name a key prefix: {value:?}"));
    }
    Ok(trimmed.to_owned())
}

fn optional(name: &str) -> Option<String> {
    env::var(name).ok().and_then(|value| blank_to_none(&value))
}

/// A blank setting counts as unset, so a commented-out line left as `S3_PREFIX=`
/// in an env file falls back to the default instead of pointing the server at an
/// empty prefix, and a stray newline never becomes part of a credential.
pub(super) fn blank_to_none(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every setting a deployment must supply; the rest have defaults.
    const COMPLETE: &[(&str, &str)] = &[
        ("S3_ENDPOINT", "https://s3.example.com"),
        ("S3_BUCKET", "releases"),
        ("S3_ACCESS_KEY_ID", "key"),
        ("S3_SECRET_ACCESS_KEY", "secret"),
    ];

    #[test]
    fn rejects_an_endpoint_that_is_not_a_bare_origin() {
        for endpoint in [
            "s3.example.com",
            "ftp://s3.example.com",
            "https://s3.example.com/prefix",
            "https://s3.example.com/?list",
            "https://key:secret@s3.example.com",
        ] {
            assert!(origin(endpoint).is_err(), "accepted {endpoint}");
        }
        let (scheme, authority) = origin("http://127.0.0.1:9000").unwrap();
        assert_eq!(scheme, Scheme::HTTP);
        assert_eq!(authority.as_str(), "127.0.0.1:9000");
    }

    #[test]
    fn defaults_every_optional_object_store_setting() {
        let config = configured(COMPLETE).unwrap().expect("a configured store");
        assert_eq!(config.scheme, Scheme::HTTPS);
        assert_eq!(config.authority.as_str(), "s3.example.com");
        assert_eq!(config.bucket, "releases");
        assert_eq!(config.prefix, "firmware");
        assert_eq!(config.region, "us-east-1");
        assert_eq!(config.ttl, Duration::from_secs(DEFAULT_TTL));
    }

    #[test]
    fn overrides_every_optional_object_store_setting() {
        let mut settings = COMPLETE.to_vec();
        settings.extend([
            ("S3_PREFIX", "builds"),
            ("S3_REGION", "eu-west-1"),
            ("FIRMWARE_TTL_SECONDS", "30"),
        ]);
        let config = configured(&settings).unwrap().expect("a configured store");
        assert_eq!(config.prefix, "builds");
        assert_eq!(config.region, "eu-west-1");
        assert_eq!(config.ttl, Duration::from_secs(30));
    }

    #[test]
    fn serves_the_local_bundle_when_no_object_store_is_configured() {
        assert!(configured(&[]).unwrap().is_none());
    }

    #[test]
    fn refuses_object_store_settings_without_an_endpoint() {
        // The README and `from_env`'s own doc comment both promise this for
        // every endpoint setting, not only the credentials.
        for name in ENDPOINT_SETTINGS {
            let error = configuration_error(&[(name, "1")]);
            assert!(error.contains(name), "{error}");
        }
    }

    #[test]
    fn refuses_an_endpoint_missing_a_bucket_or_credentials() {
        for missing in ["S3_BUCKET", "S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY"] {
            let settings: Vec<(&str, &str)> = COMPLETE
                .iter()
                .copied()
                .filter(|(name, _)| *name != missing)
                .collect();
            let error = configuration_error(&settings);
            assert!(error.contains(missing), "{error}");
        }
    }

    #[test]
    fn refuses_a_bucket_that_is_not_one_path_segment() {
        let mut settings = COMPLETE.to_vec();
        settings.retain(|(name, _)| *name != "S3_BUCKET");
        settings.push(("S3_BUCKET", "releases/firmware"));
        let error = configuration_error(&settings);
        assert!(error.contains("S3_BUCKET"), "{error}");
    }

    #[test]
    fn trims_surrounding_slashes_from_the_key_prefix() {
        let mut settings = COMPLETE.to_vec();
        settings.push(("S3_PREFIX", "/firmware/"));
        let config = configured(&settings).unwrap().expect("a configured store");
        assert_eq!(
            config.prefix, "firmware",
            "a stray slash would ask the store for an empty key segment"
        );
    }

    #[test]
    fn refuses_a_key_prefix_that_is_only_slashes() {
        for value in ["/", "///", "a//b"] {
            let mut settings = COMPLETE.to_vec();
            settings.push(("S3_PREFIX", value));
            let error = configuration_error(&settings);
            assert!(error.contains("S3_PREFIX"), "accepted {value}: {error}");
        }
    }

    #[test]
    fn refuses_a_cache_lifetime_that_is_not_a_whole_number_of_seconds() {
        for value in ["five minutes", "-1", "1.5"] {
            let mut settings = COMPLETE.to_vec();
            settings.push(("FIRMWARE_TTL_SECONDS", value));
            assert!(configured(&settings).is_err(), "accepted {value}");
        }
    }

    #[test]
    fn treats_a_blank_setting_as_unset() {
        let mut settings = COMPLETE.to_vec();
        settings.extend([("S3_PREFIX", "  "), ("S3_REGION", " eu-west-1\n")]);
        let config = configured(&settings).unwrap().expect("a configured store");
        assert_eq!(config.prefix, "firmware");
        assert_eq!(config.region, "eu-west-1");
    }

    /// The error a setting table is refused with. `StoreConfig` deliberately
    /// has no `Debug`, since it holds the store credentials, so `unwrap_err` is
    /// not available here.
    fn configuration_error(settings: &[(&str, &str)]) -> String {
        match configured(settings) {
            Err(error) => error,
            Ok(_) => panic!("accepted {settings:?}"),
        }
    }

    /// `from_settings` over a fixed table, normalized exactly the way the
    /// environment reader normalizes real values.
    fn configured(settings: &[(&str, &str)]) -> Result<Option<StoreConfig>, String> {
        let settings: Vec<(String, String)> = settings
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        StoreConfig::from_settings(&|name| {
            settings
                .iter()
                .find(|(candidate, _)| candidate == name)
                .and_then(|(_, value)| blank_to_none(value))
        })
    }
}
