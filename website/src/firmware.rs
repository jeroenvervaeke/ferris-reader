//! Serves the published firmware bundle from the release object store.
//!
//! The browser installer fetches `/firmware/release.json` and then
//! `/firmware/ferris-reader-x3.bin` from this origin. Those objects are not
//! baked into the image: publishing firmware must not require a website
//! rebuild. The release job writes an immutable `<prefix>/<version>/` folder
//! and promotes a release by overwriting the small `<prefix>/latest/
//! release.json` pointer, so this server always follows the pointer and
//! derives the image key from the manifest it just read.
//!
//! Everything the object store returns is untrusted until it is parsed here:
//! the manifest must match the published schema, and the image must match the
//! manifest's size and SHA-256 before it is cached or served. The browser
//! repeats those checks and adds the full ESP image validation.

use std::{
    env,
    sync::{Arc, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    extract::State,
    http::{
        header::{AUTHORIZATION, CONTENT_TYPE, HOST},
        HeaderValue, StatusCode,
    },
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use bytes::Bytes;
use hmac::{Hmac, Mac};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{
    http::uri::{Authority, Scheme},
    Request, Uri,
};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The only image the browser installer flashes; the X4 shares it.
const IMAGE_NAME: &str = "ferris-reader-x3.bin";
const MANIFEST_NAME: &str = "release.json";
/// Mutable pointer folder overwritten when a stable release is promoted.
const POINTER: &str = "latest";
const SERVICE: &str = "s3";
const ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// SHA-256 of the empty body every signed GET sends.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// The OTA app slot bounds the image; anything larger cannot be flashed.
const MAX_IMAGE: usize = 0x64_0000;
const MIN_IMAGE: usize = 24;
const MAX_MANIFEST: usize = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_TTL: u64 = 300;

type ObjectClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Empty<Bytes>>;

/// A firmware bundle published in the release object store.
pub struct ReleaseStore {
    client: ObjectClient,
    scheme: Scheme,
    authority: Authority,
    bucket: String,
    prefix: String,
    region: String,
    key_id: String,
    secret: String,
    ttl: Duration,
    cache: RwLock<Cache>,
}

impl ReleaseStore {
    /// Reads the object store configuration, or `None` when `S3_ENDPOINT` is
    /// unset and the firmware is served from the local `public/firmware`
    /// directory instead. A half-configured store is an error, never a silent
    /// fallback.
    pub fn from_env() -> Result<Option<Self>, String> {
        let Some(endpoint) = optional("S3_ENDPOINT") else {
            for name in ["S3_BUCKET", "S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY"] {
                if optional(name).is_some() {
                    return Err(format!("{name} is set but S3_ENDPOINT is missing"));
                }
            }
            return Ok(None);
        };
        let (scheme, authority) = origin(&endpoint)?;
        let ttl = match optional("FIRMWARE_TTL_SECONDS") {
            Some(value) => value
                .parse::<u64>()
                .map_err(|_| "FIRMWARE_TTL_SECONDS must be a whole number of seconds".to_owned())?,
            None => DEFAULT_TTL,
        };
        Ok(Some(Self {
            client: object_client(),
            scheme,
            authority,
            bucket: required("S3_BUCKET")?,
            prefix: optional("S3_PREFIX").unwrap_or_else(|| "firmware".to_owned()),
            region: optional("S3_REGION").unwrap_or_else(|| "us-east-1".to_owned()),
            key_id: required("S3_ACCESS_KEY_ID")?,
            secret: required("S3_SECRET_ACCESS_KEY")?,
            ttl: Duration::from_secs(ttl),
            cache: RwLock::new(Cache::default()),
        }))
    }

    async fn manifest(&self) -> Result<Bytes, ReleaseError> {
        Ok(self.release().await?.0)
    }

    async fn image(&self) -> Result<Bytes, ReleaseError> {
        let (_, release) = self.release().await?;
        if let Some(cached) = self.cached_image(&release) {
            return Ok(cached);
        }
        let key = format!("{}/{}/{IMAGE_NAME}", self.prefix, release.version.0);
        let bytes = self.get(&key, MAX_IMAGE).await?;
        if bytes.len() != release.size {
            return Err(ReleaseError::Bundle(format!(
                "{key} is {} bytes, the manifest says {}",
                bytes.len(),
                release.size
            )));
        }
        let digest = hex(&Sha256::digest(&bytes));
        if digest != release.sha256.0 {
            return Err(ReleaseError::Bundle(format!(
                "{key} hashes to {digest}, the manifest says {}",
                release.sha256.0
            )));
        }
        if let Ok(mut cache) = self.cache.write() {
            cache.image = Some(CachedImage {
                sha256: release.sha256.clone(),
                bytes: bytes.clone(),
            });
        }
        Ok(bytes)
    }

    /// The current manifest bytes and their parsed release. A stale manifest is
    /// preferred over failing: an object store hiccup must not take the
    /// installer down, and the promoted release rarely changes.
    ///
    /// Concurrent misses each fetch; the objects are small, immutable and
    /// idempotent, so collapsing them would cost more than it saves.
    async fn release(&self) -> Result<(Bytes, Release), ReleaseError> {
        if let Some(fresh) = self.cached_manifest(Some(self.ttl)) {
            return Ok(fresh);
        }
        let key = format!("{}/{POINTER}/{MANIFEST_NAME}", self.prefix);
        let error = match self.get(&key, MAX_MANIFEST).await {
            Ok(bytes) => match parse_release(&bytes) {
                Ok(release) => {
                    if let Ok(mut cache) = self.cache.write() {
                        cache.manifest = Some(CachedManifest {
                            bytes: bytes.clone(),
                            release: release.clone(),
                            fetched: Instant::now(),
                        });
                    }
                    return Ok((bytes, release));
                }
                Err(error) => ReleaseError::Bundle(format!("{key}: {error}")),
            },
            Err(error) => error,
        };
        match self.cached_manifest(None) {
            Some(stale) => {
                eprintln!("firmware: serving the cached release manifest: {error}");
                Ok(stale)
            }
            None => Err(error),
        }
    }

    fn cached_manifest(&self, ttl: Option<Duration>) -> Option<(Bytes, Release)> {
        let cache = self.cache.read().ok()?;
        let cached = cache.manifest.as_ref()?;
        match ttl {
            Some(ttl) if cached.fetched.elapsed() >= ttl => None,
            _ => Some((cached.bytes.clone(), cached.release.clone())),
        }
    }

    fn cached_image(&self, release: &Release) -> Option<Bytes> {
        let cache = self.cache.read().ok()?;
        let cached = cache.image.as_ref()?;
        (cached.sha256 == release.sha256).then(|| cached.bytes.clone())
    }

    /// Signed, size-capped GET of one object.
    async fn get(&self, key: &str, limit: usize) -> Result<Bytes, ReleaseError> {
        let path = encoded_path(&self.bucket, key);
        let amz_date = amz_date(SystemTime::now()).map_err(ReleaseError::Origin)?;
        let host = self.authority.as_str();
        let authorization = authorization(&SigningInput {
            method: "GET",
            path: &path,
            query: "",
            headers: &[
                (HOST.as_str(), host),
                ("x-amz-content-sha256", EMPTY_SHA256),
                ("x-amz-date", &amz_date.0),
            ],
            payload_sha256: EMPTY_SHA256,
            key_id: &self.key_id,
            secret: &self.secret,
            region: &self.region,
            service: SERVICE,
            amz_date: &amz_date,
        });
        let uri = Uri::builder()
            .scheme(self.scheme.clone())
            .authority(self.authority.clone())
            .path_and_query(path.clone())
            .build()
            .map_err(|error| ReleaseError::Origin(format!("{key} has no valid URL: {error}")))?;
        // `Host` is left to hyper, which derives it from this same authority.
        let request = Request::get(uri)
            .header("x-amz-content-sha256", EMPTY_SHA256)
            .header("x-amz-date", &amz_date.0)
            .header(AUTHORIZATION, authorization)
            .body(Empty::<Bytes>::new())
            .map_err(|error| ReleaseError::Origin(format!("{key} is unrequestable: {error}")))?;
        // The deadline covers the body too: a store that answers and then
        // trickles would otherwise hold the request handler open forever.
        let transfer = async {
            let response =
                self.client.request(request).await.map_err(|error| {
                    ReleaseError::Origin(format!("{key} is unreachable: {error}"))
                })?;
            if response.status() != StatusCode::OK {
                return Err(ReleaseError::Origin(format!(
                    "{key} returned HTTP {}",
                    response.status().as_u16()
                )));
            }
            Limited::new(response.into_body(), limit)
                .collect()
                .await
                .map_err(|error| ReleaseError::Origin(format!("{key} is unreadable: {error}")))
        };
        let body = tokio::time::timeout(REQUEST_TIMEOUT, transfer)
            .await
            .map_err(|_| ReleaseError::Origin(format!("{key} timed out")))??;
        Ok(body.to_bytes())
    }
}

/// Routes the two installer downloads at the object store.
pub fn router(store: ReleaseStore) -> Router {
    Router::new()
        .route(&format!("/firmware/{MANIFEST_NAME}"), get(manifest))
        .route(&format!("/firmware/{IMAGE_NAME}"), get(image))
        .with_state(Arc::new(store))
}

#[derive(Debug)]
enum ReleaseError {
    /// The object store could not be reached or refused the request.
    Origin(String),
    /// The object store answered with something this server refuses to serve.
    Bundle(String),
}

impl std::fmt::Display for ReleaseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Origin(message) | Self::Bundle(message) => formatter.write_str(message),
        }
    }
}

impl IntoResponse for ReleaseError {
    fn into_response(self) -> Response {
        eprintln!("firmware: {self}");
        (
            StatusCode::BAD_GATEWAY,
            "The released firmware is temporarily unavailable.\n",
        )
            .into_response()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Release {
    version: ReleaseVersion,
    size: usize,
    sha256: Sha256Hex,
}

/// A release folder name, parsed before it is ever used as an object key.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ReleaseVersion(String);

/// A lowercase hexadecimal SHA-256 digest.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sha256Hex(String);

impl ReleaseVersion {
    fn parse(value: &str) -> Result<Self, String> {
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

#[derive(Default)]
struct Cache {
    manifest: Option<CachedManifest>,
    image: Option<CachedImage>,
}

struct CachedManifest {
    bytes: Bytes,
    release: Release,
    fetched: Instant,
}

struct CachedImage {
    sha256: Sha256Hex,
    bytes: Bytes,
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

struct SigningInput<'a> {
    method: &'a str,
    /// Already URI-encoded, beginning with `/`.
    path: &'a str,
    query: &'a str,
    /// Lowercase header names, sorted by name, with trimmed values.
    headers: &'a [(&'a str, &'a str)],
    payload_sha256: &'a str,
    key_id: &'a str,
    secret: &'a str,
    region: &'a str,
    service: &'a str,
    amz_date: &'a AmzDate,
}

async fn manifest(State(store): State<Arc<ReleaseStore>>) -> Result<Response, ReleaseError> {
    let bytes = store.manifest().await?;
    Ok(served(bytes, "application/json"))
}

async fn image(State(store): State<Arc<ReleaseStore>>) -> Result<Response, ReleaseError> {
    let bytes = store.image().await?;
    Ok(served(bytes, "application/octet-stream"))
}

fn served(bytes: Bytes, content_type: &'static str) -> Response {
    (
        [(CONTENT_TYPE, HeaderValue::from_static(content_type))],
        Body::from(bytes),
    )
        .into_response()
}

fn parse_release(bytes: &[u8]) -> Result<Release, String> {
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

/// Path-style addressing: `/<bucket>/<key>`, every segment URI-encoded the way
/// the signature demands.
fn encoded_path(bucket: &str, key: &str) -> String {
    let mut path = String::from("/");
    path.push_str(&uri_encode(bucket));
    for segment in key.split('/') {
        path.push('/');
        path.push_str(&uri_encode(segment));
    }
    path
}

fn uri_encode(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn authorization(input: &SigningInput) -> String {
    let signed_headers = input
        .headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let mut canonical = format!("{}\n{}\n{}\n", input.method, input.path, input.query);
    for (name, value) in input.headers {
        canonical.push_str(&format!("{name}:{value}\n"));
    }
    canonical.push_str(&format!("\n{signed_headers}\n{}", input.payload_sha256));
    let scope = format!(
        "{}/{}/{}/aws4_request",
        input.amz_date.stamp(),
        input.region,
        input.service
    );
    let string_to_sign = format!(
        "{ALGORITHM}\n{}\n{scope}\n{}",
        input.amz_date.0,
        hex(&Sha256::digest(canonical.as_bytes()))
    );
    let mut key = hmac(
        format!("AWS4{}", input.secret).as_bytes(),
        input.amz_date.stamp().as_bytes(),
    );
    for part in [input.region, input.service, "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    let signature = hex(&hmac(&key, string_to_sign.as_bytes()));
    format!(
        "{ALGORITHM} Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        input.key_id
    )
}

fn hmac(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn lowercase_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// `YYYYMMDDTHHMMSSZ`, the only timestamp format SigV4 accepts. Building one
/// is the only way to get the `YYYYMMDD` credential-scope stamp, so the two can
/// never disagree.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AmzDate(String);

impl AmzDate {
    fn stamp(&self) -> &str {
        &self.0[..8]
    }
}

fn amz_date(now: SystemTime) -> Result<AmzDate, String> {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_err(|_| "the system clock is before 1970".to_owned())?
        .as_secs();
    let (year, month, day) = civil_from_days((seconds / 86_400) as i64);
    let time = seconds % 86_400;
    if !(0..=9999).contains(&year) {
        return Err("the system clock is outside the representable range".to_owned());
    }
    Ok(AmzDate(format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        time / 3600,
        (time % 3600) / 60,
        time % 60
    )))
}

/// Days since the Unix epoch to a civil date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * shifted_month + 2) / 5 + 1) as u32;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    } as u32;
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Only `ring` is enabled, so rustls resolves its default provider without a
/// process-wide install. The roots are compiled in: the runtime image carries
/// no certificate store.
fn object_client() -> ObjectClient {
    let https = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build();
    Client::builder(TokioExecutor::new()).build(https)
}

fn optional(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn required(name: &str) -> Result<String, String> {
    optional(name).ok_or_else(|| format!("{name} must be set alongside S3_ENDPOINT"))
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use axum::{extract::Path, http::HeaderMap};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    use super::*;

    const IMAGE: &[u8] = b"an image that stands in for a signed firmware build";
    const VERSION: &str = "v1.2.3";

    #[test]
    fn signs_the_documented_aws_example_request() {
        // aws-sig-v4-test-suite, get-vanilla.
        let signed = authorization(&SigningInput {
            method: "GET",
            path: "/",
            query: "",
            headers: &[
                ("host", "example.amazonaws.com"),
                ("x-amz-date", "20150830T123600Z"),
            ],
            payload_sha256: EMPTY_SHA256,
            key_id: "AKIDEXAMPLE",
            secret: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
            service: "service",
            amz_date: &AmzDate("20150830T123600Z".to_owned()),
        });
        assert_eq!(
            signed,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, \
             Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn signs_the_documented_s3_get_object_example() {
        // Amazon S3 SigV4 "GET Object" worked example.
        let signed = authorization(&SigningInput {
            method: "GET",
            path: "/test.txt",
            query: "",
            headers: &[
                ("host", "examplebucket.s3.amazonaws.com"),
                ("range", "bytes=0-9"),
                ("x-amz-content-sha256", EMPTY_SHA256),
                ("x-amz-date", "20130524T000000Z"),
            ],
            payload_sha256: EMPTY_SHA256,
            key_id: "AKIAIOSFODNN7EXAMPLE",
            secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            region: "us-east-1",
            service: "s3",
            amz_date: &AmzDate("20130524T000000Z".to_owned()),
        });
        assert!(
            signed.ends_with(
                "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            ),
            "unexpected signature: {signed}"
        );
    }

    #[test]
    fn formats_timestamps_the_way_sigv4_requires() {
        for (seconds, expected) in [
            (0, "19700101T000000Z"),
            (1_440_938_160, "20150830T123600Z"),
            (951_782_400, "20000229T000000Z"),
            (4_107_542_399, "21000228T235959Z"),
        ] {
            let now = UNIX_EPOCH + Duration::from_secs(seconds);
            assert_eq!(amz_date(now).unwrap().0, expected, "for {seconds}");
        }
    }

    #[test]
    fn encodes_every_reserved_character_in_object_keys() {
        assert_eq!(
            encoded_path("bucket", "firmware/v1.0.0+build/ferris-reader-x3.bin"),
            "/bucket/firmware/v1.0.0%2Bbuild/ferris-reader-x3.bin"
        );
        assert_eq!(uri_encode("a b~c_d.e-f"), "a%20b~c_d.e-f");
    }

    #[test]
    fn accepts_the_published_manifest() {
        let release = parse_release(manifest_json(VERSION, IMAGE).as_bytes()).unwrap();
        assert_eq!(release.version.0, VERSION);
        assert_eq!(release.size, IMAGE.len());
        assert_eq!(release.sha256.0, hex(&Sha256::digest(IMAGE)));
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
        let manifest = manifest_json(VERSION, IMAGE).replace(
            &hex(&Sha256::digest(IMAGE)),
            &hex(&Sha256::digest(IMAGE)).to_uppercase(),
        );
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

    #[tokio::test]
    async fn serves_and_caches_the_promoted_release() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        let store = origin.store();

        let manifest = store.manifest().await.unwrap();
        assert_eq!(manifest, Bytes::from(manifest_json(VERSION, IMAGE)));
        assert_eq!(store.image().await.unwrap(), Bytes::from_static(IMAGE));
        assert_eq!(
            origin.paths(),
            vec![
                format!("/bucket/firmware/{POINTER}/{MANIFEST_NAME}"),
                format!("/bucket/firmware/{VERSION}/{IMAGE_NAME}"),
            ]
        );

        assert_eq!(store.image().await.unwrap(), Bytes::from_static(IMAGE));
        assert_eq!(origin.requests(), 2, "a cached release refetched objects");
    }

    #[tokio::test]
    async fn signs_every_object_request() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        origin.store().manifest().await.unwrap();

        let headers = origin.headers();
        let authorization = headers.get(AUTHORIZATION).unwrap().to_str().unwrap();
        assert!(
            authorization.starts_with(&format!(
                "{ALGORITHM} Credential=key/{}/eu-west-1/s3/aws4_request, \
                 SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=",
                amz_date(SystemTime::now()).unwrap().stamp()
            )),
            "unexpected authorization: {authorization}"
        );
        assert_eq!(
            headers.get("x-amz-content-sha256").unwrap(),
            HeaderValue::from_static(EMPTY_SHA256)
        );
        assert!(headers.contains_key("x-amz-date"));
    }

    #[tokio::test]
    async fn refuses_an_image_that_does_not_match_the_manifest() {
        let origin =
            FakeOrigin::start(manifest_json(VERSION, IMAGE), b"a different build".to_vec()).await;
        let store = origin.store();

        let error = store.image().await.unwrap_err();
        assert!(matches!(error, ReleaseError::Bundle(_)), "{error}");
        assert!(store
            .cached_image(&parse_release(manifest_json(VERSION, IMAGE).as_bytes()).unwrap())
            .is_none());
    }

    #[tokio::test]
    async fn refuses_a_manifest_the_installer_would_reject() {
        let origin = FakeOrigin::start(r#"{"version": "v1.2.3"}"#.to_owned(), IMAGE.to_vec()).await;
        let error = origin.store().manifest().await.unwrap_err();
        assert!(matches!(error, ReleaseError::Bundle(_)), "{error}");
    }

    #[tokio::test]
    async fn keeps_serving_the_last_release_when_the_object_store_fails() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        let store = ReleaseStore {
            ttl: Duration::ZERO,
            ..origin.store()
        };

        assert!(store.manifest().await.is_ok());
        assert!(store.image().await.is_ok());
        origin.fail();
        assert_eq!(
            store.manifest().await.unwrap(),
            Bytes::from(manifest_json(VERSION, IMAGE)),
            "a failing object store must not take the installer down"
        );
        assert_eq!(store.image().await.unwrap(), Bytes::from_static(IMAGE));
    }

    #[tokio::test]
    async fn reports_a_bad_gateway_when_there_is_nothing_to_serve() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        origin.fail();
        let error = origin.store().manifest().await.unwrap_err();
        assert!(matches!(error, ReleaseError::Origin(_)), "{error}");
        assert_eq!(error.into_response().status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn routes_both_installer_downloads() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        let router = router(origin.store());

        let manifest = request(&router, &format!("/firmware/{MANIFEST_NAME}")).await;
        assert_eq!(manifest.0, StatusCode::OK);
        assert_eq!(manifest.1, "application/json");
        assert_eq!(manifest.2, Bytes::from(manifest_json(VERSION, IMAGE)));

        // The installer appends the digest it is about to verify.
        let image = request(
            &router,
            &format!(
                "/firmware/{IMAGE_NAME}?sha256={}",
                hex(&Sha256::digest(IMAGE))
            ),
        )
        .await;
        assert_eq!(image.0, StatusCode::OK);
        assert_eq!(image.1, "application/octet-stream");
        assert_eq!(image.2, Bytes::from_static(IMAGE));
    }

    #[tokio::test]
    async fn routes_report_a_bad_gateway_instead_of_a_missing_release() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        origin.fail();
        let router = router(origin.store());

        for path in [
            format!("/firmware/{MANIFEST_NAME}"),
            format!("/firmware/{IMAGE_NAME}"),
        ] {
            assert_eq!(
                request(&router, &path).await.0,
                StatusCode::BAD_GATEWAY,
                "{path}"
            );
        }
    }

    async fn request(router: &Router, path: &str) -> (StatusCode, String, Bytes) {
        let response = router
            .clone()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .map(|value| value.to_str().unwrap().to_owned())
            .unwrap_or_default();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, content_type, body)
    }

    fn manifest_json(version: &str, image: &[u8]) -> String {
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

    struct FakeOrigin {
        address: SocketAddr,
        state: Arc<OriginState>,
    }

    #[derive(Default)]
    struct OriginState {
        manifest: String,
        image: Vec<u8>,
        paths: RwLock<Vec<String>>,
        headers: RwLock<Option<HeaderMap>>,
        requests: AtomicUsize,
        failing: AtomicBool,
    }

    impl FakeOrigin {
        async fn start(manifest: String, image: Vec<u8>) -> Self {
            let state = Arc::new(OriginState {
                manifest,
                image,
                ..OriginState::default()
            });
            let router = Router::new()
                .route("/{*path}", get(serve))
                .with_state(Arc::clone(&state));
            let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
                .await
                .unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move { axum::serve(listener, router).await });
            Self { address, state }
        }

        fn store(&self) -> ReleaseStore {
            ReleaseStore {
                client: object_client(),
                scheme: Scheme::HTTP,
                authority: self.address.to_string().parse().unwrap(),
                bucket: "bucket".to_owned(),
                prefix: "firmware".to_owned(),
                region: "eu-west-1".to_owned(),
                key_id: "key".to_owned(),
                secret: "secret".to_owned(),
                ttl: Duration::from_secs(DEFAULT_TTL),
                cache: RwLock::new(Cache::default()),
            }
        }

        fn fail(&self) {
            self.state.failing.store(true, Ordering::SeqCst);
        }

        fn paths(&self) -> Vec<String> {
            self.state.paths.read().unwrap().clone()
        }

        fn headers(&self) -> HeaderMap {
            self.state.headers.read().unwrap().clone().unwrap()
        }

        fn requests(&self) -> usize {
            self.state.requests.load(Ordering::SeqCst)
        }
    }

    async fn serve(
        State(state): State<Arc<OriginState>>,
        Path(path): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        state.requests.fetch_add(1, Ordering::SeqCst);
        state.paths.write().unwrap().push(format!("/{path}"));
        *state.headers.write().unwrap() = Some(headers);
        if state.failing.load(Ordering::SeqCst) {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
        if path.ends_with(MANIFEST_NAME) {
            state.manifest.clone().into_response()
        } else {
            state.image.clone().into_response()
        }
    }
}
