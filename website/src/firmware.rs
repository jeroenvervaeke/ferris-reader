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
    sync::{Arc, PoisonError, RwLock},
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
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The only image the browser installer flashes; the X4 shares it.
const IMAGE_NAME: &str = "ferris-reader-x3.bin";
const MANIFEST_NAME: &str = "release.json";
/// Mutable pointer folder overwritten when a stable release is promoted.
const POINTER: &str = "latest";
/// The promoted release: one object holding the manifest and the signature
/// over it. Keeping them in a single object makes promotion one atomic write,
/// so a reader can never catch a new manifest beside an old signature and
/// mistake an ordinary promotion for tampering.
const POINTER_NAME: &str = "release.signed";
/// A hex-encoded Ed25519 signature, on the envelope's first line.
const SIGNATURE_HEX: usize = 128;
/// Raw Ed25519 public key length, as 64 hex characters.
const PUBLIC_KEY_HEX: usize = 64;
const SERVICE: &str = "s3";
const ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// SHA-256 of the empty body every signed GET sends.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// The OTA app slot bounds the image; anything larger cannot be flashed.
const MAX_IMAGE: usize = 0x64_0000;
const MIN_IMAGE: usize = 24;
const MAX_MANIFEST: usize = 4096;
const MAX_POINTER: usize = MAX_MANIFEST + SIGNATURE_HEX + 1;
/// Every setting that only means something alongside `S3_ENDPOINT`. Naming one
/// without the endpoint is a deployment mistake, not a reason to quietly fall
/// back to the local bundle, so the whole list is checked and not just the
/// credentials.
const ENDPOINT_SETTINGS: &[&str] = &[
    "S3_BUCKET",
    "S3_ACCESS_KEY_ID",
    "S3_SECRET_ACCESS_KEY",
    "S3_REGION",
    "S3_PREFIX",
    "FIRMWARE_PUBLIC_KEY",
    "FIRMWARE_TTL_SECONDS",
];
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a failing object store is left alone. Without it every visitor
/// pays the full request timeout, twice over for a cold image, for as long as
/// the store stays dark.
const RETRY_BACKOFF: Duration = Duration::from_secs(30);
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
    public_key: Vec<u8>,
    ttl: Duration,
    cache: RwLock<Cache>,
}

impl ReleaseStore {
    /// Reads the object store configuration, or `None` when `S3_ENDPOINT` is
    /// unset and the firmware is served from the local `public/firmware`
    /// directory instead. A half-configured store is an error, never a silent
    /// fallback.
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::configured(&optional)
    }

    /// `from_env` against an arbitrary setting source, so every branch of the
    /// configuration contract is testable without mutating the process
    /// environment.
    fn configured(setting: &dyn Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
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
            client: object_client(),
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
            public_key: public_key(&required("FIRMWARE_PUBLIC_KEY")?)?,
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
        // The manifest states the exact length, so refuse to buffer more than
        // that rather than the whole flashable slot.
        let bytes = self.get(&key, release.size).await?;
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
        self.cache().image = Some(CachedImage {
            sha256: release.sha256.clone(),
            bytes: bytes.clone(),
        });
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
        if let Some(stale) = self.backing_off() {
            return Ok(stale);
        }
        let key = format!("{}/{POINTER}/{POINTER_NAME}", self.prefix);
        let error = match self.signed_manifest(&key).await {
            Ok(bytes) => match parse_release(&bytes) {
                Ok(release) => {
                    self.cache().manifest = Some(CachedManifest {
                        bytes: bytes.clone(),
                        release: release.clone(),
                        fetched: Instant::now(),
                    });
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
        let cache = self.cache();
        let cached = cache.manifest.as_ref()?;
        match ttl {
            Some(ttl) if cached.fetched.elapsed() >= ttl => None,
            _ => Some((cached.bytes.clone(), cached.release.clone())),
        }
    }

    fn cached_image(&self, release: &Release) -> Option<Bytes> {
        let cache = self.cache();
        let cached = cache.image.as_ref()?;
        (cached.sha256 == release.sha256).then(|| cached.bytes.clone())
    }

    /// The cache, recovered rather than abandoned if a reader panicked while
    /// holding the lock. `Cache` is two independent `Option`s with no invariant
    /// spanning them, so a poisoned guard still holds usable data — and
    /// discarding it would silently and permanently disable the fallback that
    /// keeps the installer up when the object store is unreachable.
    fn cache(&self) -> std::sync::RwLockWriteGuard<'_, Cache> {
        self.cache.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// The promoted release's manifest bytes, once its signature is verified.
    ///
    /// The envelope is a hex Ed25519 signature, a newline, then the manifest
    /// verbatim. Nothing downstream sees the bytes until the signature over
    /// them checks out, so a bucket write alone cannot change what is served.
    async fn signed_manifest(&self, key: &str) -> Result<Bytes, ReleaseError> {
        let envelope = self.get(key, MAX_POINTER).await?;
        verified_manifest(&envelope, &self.public_key)
            .map_err(|reason| ReleaseError::Bundle(format!("{key} {reason}")))
    }

    /// Whether the object store failed recently enough to be left alone.
    fn failing(&self) -> bool {
        self.cache()
            .failed
            .is_some_and(|at| at.elapsed() < RETRY_BACKOFF)
    }

    /// The last good release while a failing store is left alone, so a dark
    /// object store costs one slow request rather than one per visitor.
    fn backing_off(&self) -> Option<(Bytes, Release)> {
        self.failing().then(|| self.cached_manifest(None)).flatten()
    }

    /// Signed, size-capped GET of one object.
    async fn get(&self, key: &str, limit: usize) -> Result<Bytes, ReleaseError> {
        if self.failing() {
            return Err(ReleaseError::Origin(format!(
                "{key} not requested while the object store is failing"
            )));
        }
        let request = self.signed_request(key)?;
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
        let body = match tokio::time::timeout(REQUEST_TIMEOUT, transfer).await {
            Ok(Ok(body)) => body,
            reached => {
                self.cache().failed = Some(Instant::now());
                return Err(match reached {
                    Err(_) => ReleaseError::Origin(format!("{key} timed out")),
                    Ok(Err(error)) => error,
                    Ok(Ok(_)) => unreachable!("the success arm is matched above"),
                });
            }
        };
        self.cache().failed = None;
        Ok(body.to_bytes())
    }

    /// The signed GET for one object key.
    ///
    /// `Host` is set here rather than left to hyper. Hyper derives it from the
    /// URI, and in doing so drops an explicit default port (`:443` under https,
    /// `:80` under http) and strips the brackets off an IPv6 authority — either
    /// would send a `Host` the signature does not cover, which the store
    /// rejects as a bad signature. Signing and sending the one string cannot
    /// drift.
    fn signed_request(&self, key: &str) -> Result<Request<Empty<Bytes>>, ReleaseError> {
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
            .path_and_query(path)
            .build()
            .map_err(|error| ReleaseError::Origin(format!("{key} has no valid URL: {error}")))?;
        Request::get(uri)
            .header(HOST, host)
            .header("x-amz-content-sha256", EMPTY_SHA256)
            .header("x-amz-date", &amz_date.0)
            .header(AUTHORIZATION, authorization)
            .body(Empty::<Bytes>::new())
            .map_err(|error| ReleaseError::Origin(format!("{key} is unrequestable: {error}")))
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
    /// When the object store last failed, so it can be left alone briefly.
    failed: Option<Instant>,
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
    /// Lowercase header names with trimmed values, in any order.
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

/// The manifest inside a signed envelope, once the release key's signature
/// over it verifies.
///
/// The envelope is a hex Ed25519 signature, a newline, then the manifest
/// verbatim. Nothing downstream sees the bytes until the signature over them
/// checks out, so write access to the bucket alone cannot change what is
/// served.
fn verified_manifest(envelope: &Bytes, public_key: &[u8]) -> Result<Bytes, String> {
    let split = envelope
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or("is not a signed release")?;
    if split != SIGNATURE_HEX {
        return Err("does not start with a hex Ed25519 signature".to_owned());
    }
    let signature = std::str::from_utf8(&envelope[..split])
        .ok()
        .filter(|value| lowercase_hex(value, SIGNATURE_HEX))
        .and_then(decode_hex)
        .ok_or("has a malformed signature")?;
    let manifest = envelope.slice(split + 1..);
    UnparsedPublicKey::new(&ED25519, public_key)
        .verify(&manifest, &signature)
        .map_err(|_| "is not signed by the release key".to_owned())?;
    Ok(manifest)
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

/// A bucket is one path segment. A slash inside it would be percent-encoded
/// into that segment and silently address a bucket that does not exist.
/// The release signing key, as raw bytes. Verification is not optional once a
/// store is configured: the alternative is trusting whoever can write to the
/// bucket, which is exactly what signing exists to stop.
fn public_key(value: &str) -> Result<Vec<u8>, String> {
    if !lowercase_hex(value, PUBLIC_KEY_HEX) {
        return Err(format!(
            "FIRMWARE_PUBLIC_KEY must be {PUBLIC_KEY_HEX} lowercase hex characters"
        ));
    }
    decode_hex(value).ok_or_else(|| "FIRMWARE_PUBLIC_KEY is not hexadecimal".to_owned())
}

fn decode_hex(value: &str) -> Option<Vec<u8>> {
    value
        .len()
        .is_multiple_of(2)
        .then(|| {
            (0..value.len() / 2)
                .map(|index| u8::from_str_radix(value.get(index * 2..index * 2 + 2)?, 16).ok())
                .collect::<Option<Vec<u8>>>()
        })
        .flatten()
}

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
    // Sorted here rather than asked of the caller: canonical headers out of
    // order produce a signature the store rejects, and a prose contract would
    // be one added header away from a production-only 403.
    let mut headers = input.headers.to_vec();
    headers.sort_by_key(|(name, _)| *name);
    let signed_headers = headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let mut canonical = format!("{}\n{}\n{}\n", input.method, input.path, input.query);
    for (name, value) in &headers {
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
    // Infallible: `new_from_slice` only rejects a key length, and HMAC is
    // defined for every length, so the `hmac` crate never returns `Err` here.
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
    env::var(name).ok().and_then(|value| blank_to_none(&value))
}

/// A blank setting counts as unset, so a commented-out line left as `S3_PREFIX=`
/// in an env file falls back to the default instead of pointing the server at an
/// empty prefix, and a stray newline never becomes part of a signing key.
fn blank_to_none(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use std::sync::OnceLock;

    use axum::{extract::Path, http::HeaderMap};
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    use super::*;

    const IMAGE: &[u8] = b"an image that stands in for a signed firmware build";
    const VERSION: &str = "v1.2.3";
    /// Every setting a deployment must supply; the rest have defaults.
    /// An arbitrary well-formed release key, for the settings fixtures.
    const SETTINGS_PUBLIC_KEY: &str =
        "7622fe56b02f5b2718944ab6400886ce60ec0ec76167c2a295eef619ab11515d";
    const COMPLETE: &[(&str, &str)] = &[
        ("S3_ENDPOINT", "https://s3.example.com"),
        ("S3_BUCKET", "releases"),
        ("S3_ACCESS_KEY_ID", "key"),
        ("S3_SECRET_ACCESS_KEY", "secret"),
        ("FIRMWARE_PUBLIC_KEY", SETTINGS_PUBLIC_KEY),
    ];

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
    fn sends_the_host_header_the_signature_covers() {
        // Left to hyper, `Host` is rebuilt from the URI: an explicit default
        // port is dropped and an IPv6 authority loses its brackets, so the
        // store would hash a different `Host` than the one that was signed.
        for authority in ["s3.example.com", "s3.example.com:443", "127.0.0.1:9000"] {
            let store = ReleaseStore {
                authority: authority.parse().unwrap(),
                ..store_at("s3.example.com")
            };
            let request = store
                .signed_request(&format!("firmware/{POINTER}/{MANIFEST_NAME}"))
                .unwrap();

            assert_eq!(request.headers().get(HOST).unwrap(), authority);
            let amz_date = AmzDate(
                request
                    .headers()
                    .get("x-amz-date")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned(),
            );
            let expected = authorization(&SigningInput {
                method: "GET",
                path: &format!("/bucket/firmware/{POINTER}/{MANIFEST_NAME}"),
                query: "",
                headers: &[
                    (HOST.as_str(), authority),
                    ("x-amz-content-sha256", EMPTY_SHA256),
                    ("x-amz-date", &amz_date.0),
                ],
                payload_sha256: EMPTY_SHA256,
                key_id: "key",
                secret: "secret",
                region: "eu-west-1",
                service: SERVICE,
                amz_date: &amz_date,
            });
            assert_eq!(
                request.headers().get(AUTHORIZATION).unwrap(),
                &expected,
                "signature does not cover the sent Host for {authority}"
            );
        }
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

    #[test]
    fn defaults_every_optional_object_store_setting() {
        let store = configured(COMPLETE).unwrap().expect("a configured store");
        assert_eq!(store.scheme, Scheme::HTTPS);
        assert_eq!(store.authority.as_str(), "s3.example.com");
        assert_eq!(store.bucket, "releases");
        assert_eq!(store.prefix, "firmware");
        assert_eq!(store.region, "us-east-1");
        assert_eq!(store.ttl, Duration::from_secs(DEFAULT_TTL));
    }

    #[test]
    fn overrides_every_optional_object_store_setting() {
        let mut settings = COMPLETE.to_vec();
        settings.extend([
            ("S3_PREFIX", "builds"),
            ("S3_REGION", "eu-west-1"),
            ("FIRMWARE_TTL_SECONDS", "30"),
        ]);
        let store = configured(&settings).unwrap().expect("a configured store");
        assert_eq!(store.prefix, "builds");
        assert_eq!(store.region, "eu-west-1");
        assert_eq!(store.ttl, Duration::from_secs(30));
    }

    #[test]
    fn requires_a_well_formed_release_key_alongside_a_store() {
        let mut without: Vec<(&str, &str)> = COMPLETE
            .iter()
            .copied()
            .filter(|(name, _)| *name != "FIRMWARE_PUBLIC_KEY")
            .collect();
        assert_eq!(
            configuration_error(&without),
            "FIRMWARE_PUBLIC_KEY must be set alongside S3_ENDPOINT"
        );

        for malformed in [
            "",
            "not-hex",
            &"a".repeat(PUBLIC_KEY_HEX - 2),
            &"A".repeat(PUBLIC_KEY_HEX),
            &"a".repeat(PUBLIC_KEY_HEX + 2),
        ] {
            without.push(("FIRMWARE_PUBLIC_KEY", malformed));
            let error = configuration_error(&without);
            assert!(
                error.contains("FIRMWARE_PUBLIC_KEY"),
                "accepted {malformed:?}: {error}"
            );
            without.pop();
        }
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
        let store = configured(&settings).unwrap().expect("a configured store");
        assert_eq!(
            store.prefix, "firmware",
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
        let store = configured(&settings).unwrap().expect("a configured store");
        assert_eq!(store.prefix, "firmware");
        assert_eq!(store.region, "eu-west-1");
    }

    /// A signature produced by the OpenSSL invocation the release workflow
    /// runs, over a fixed message, under a throwaway key whose private half was
    /// discarded. It proves the publisher and this verifier agree on the wire
    /// format, which a signature produced by this crate's own signer cannot.
    #[test]
    fn verifies_a_signature_produced_by_the_release_workflow() {
        const PUBLIC_KEY: &str = "7622fe56b02f5b2718944ab6400886ce60ec0ec76167c2a295eef619ab11515d";
        const SIGNATURE: &str = "8dddf57994ce9e428a78cdbd7955dc491abbbb0c9ed12460fd19eebd2dbb6d09\
                                 e79b88b76448d516050f1ac1244373a3ec79ccdffcf02e6aa35984c1212d1906";
        const MESSAGE: &str = "ferris-reader release signing interop fixture";

        let key = decode_hex(PUBLIC_KEY).unwrap();
        let envelope = Bytes::from(format!("{SIGNATURE}\n{MESSAGE}"));
        assert_eq!(
            verified_manifest(&envelope, &key).unwrap(),
            Bytes::from(MESSAGE)
        );

        let tampered = Bytes::from(format!("{SIGNATURE}\n{MESSAGE} "));
        assert_eq!(
            verified_manifest(&tampered, &key).unwrap_err(),
            "is not signed by the release key"
        );
    }

    #[test]
    fn sorts_canonical_headers_regardless_of_the_order_given() {
        let signed = |headers: &[(&str, &str)]| {
            authorization(&SigningInput {
                method: "GET",
                path: "/test.txt",
                query: "",
                headers,
                payload_sha256: EMPTY_SHA256,
                key_id: "AKIAIOSFODNN7EXAMPLE",
                secret: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                region: "us-east-1",
                service: "s3",
                amz_date: &AmzDate("20130524T000000Z".to_owned()),
            })
        };
        let ordered = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", EMPTY_SHA256),
            ("x-amz-date", "20130524T000000Z"),
        ];
        let mut shuffled = ordered;
        shuffled.reverse();
        assert_eq!(signed(&ordered), signed(&shuffled));
        assert!(signed(&shuffled).ends_with(
            "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        ));
    }

    #[test]
    fn refuses_an_envelope_that_is_not_a_signed_release() {
        let key = signing_key().1.clone();
        let manifest = manifest_json(VERSION, IMAGE);
        let valid = signed(&manifest);
        let signature = valid.split_once('\n').unwrap().0.to_owned();

        for (envelope, expected) in [
            (
                manifest.clone(),
                "does not start with a hex Ed25519 signature",
            ),
            (signature.clone(), "is not a signed release"),
            (
                format!("{signature}0\n{manifest}"),
                "does not start with a hex Ed25519 signature",
            ),
            (
                format!("{}\n{manifest}", signature.to_uppercase()),
                "has a malformed signature",
            ),
            (
                format!("{}\n{manifest}", "z".repeat(SIGNATURE_HEX)),
                "has a malformed signature",
            ),
        ] {
            assert_eq!(
                verified_manifest(&Bytes::from(envelope), &key).unwrap_err(),
                expected
            );
        }
    }

    #[test]
    fn refuses_an_envelope_signed_by_another_key() {
        let random = SystemRandom::new();
        let other = Ed25519KeyPair::generate_pkcs8(&random).unwrap();
        let envelope = signed_by(other.as_ref(), &manifest_json(VERSION, IMAGE));
        assert_eq!(
            verified_manifest(&Bytes::from(envelope), &signing_key().1).unwrap_err(),
            "is not signed by the release key"
        );
    }

    #[tokio::test]
    async fn refuses_a_promoted_release_the_release_key_did_not_sign() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        let store = origin.store();
        let manifest = manifest_json(VERSION, IMAGE);
        // A bucket write alone: the manifest is replaced, the signature is not.
        let signature = signed(&manifest).split_once('\n').unwrap().0.to_owned();
        origin.serve_envelope(&format!(
            "{signature}\n{}",
            manifest.replace(VERSION, "v6.6.6")
        ));

        let error = store.manifest().await.unwrap_err();
        assert!(matches!(error, ReleaseError::Bundle(_)), "{error}");
        assert!(
            error
                .to_string()
                .contains("is not signed by the release key"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn leaves_a_failing_object_store_alone_before_retrying() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        let store = ReleaseStore {
            ttl: Duration::ZERO,
            ..origin.store()
        };
        assert!(store.manifest().await.is_ok());
        assert!(store.image().await.is_ok());
        let settled = origin.requests();

        origin.fail();
        assert!(
            store.manifest().await.is_ok(),
            "the stale release still serves"
        );
        let after_failure = origin.requests();
        assert_eq!(
            after_failure,
            settled + 1,
            "one request discovers the failure"
        );

        for _ in 0..5 {
            assert!(store.manifest().await.is_ok());
            assert!(store.image().await.is_ok());
        }
        assert_eq!(
            origin.requests(),
            after_failure,
            "a failing object store must not be retried by every visitor"
        );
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
                format!("/bucket/firmware/{POINTER}/{POINTER_NAME}"),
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
        // The scope date comes from the request's own timestamp, so this
        // neither re-derives it from the code under test nor breaks when the
        // suite happens to straddle midnight UTC.
        let sent = headers.get("x-amz-date").unwrap().to_str().unwrap();
        assert!(
            authorization.starts_with(&format!(
                "{ALGORITHM} Credential=key/{}/eu-west-1/s3/aws4_request, \
                 SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=",
                &sent[..8]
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
    async fn refuses_an_image_whose_size_does_not_match_the_manifest() {
        let origin =
            FakeOrigin::start(manifest_json(VERSION, IMAGE), b"a different build".to_vec()).await;
        let store = origin.store();

        let error = store.image().await.unwrap_err();
        assert!(
            matches!(&error, ReleaseError::Bundle(message) if message.contains("bytes, the manifest says")),
            "{error}"
        );
        assert!(store
            .cached_image(&parse_release(manifest_json(VERSION, IMAGE).as_bytes()).unwrap())
            .is_none());
    }

    #[tokio::test]
    async fn refuses_an_image_whose_digest_does_not_match_the_manifest() {
        // The size check runs first, so only a same-length body reaches the
        // digest comparison — the one control between a compromised object
        // store and a flashed device.
        let mut tampered = IMAGE.to_vec();
        tampered[0] ^= 0xff;
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), tampered).await;
        let store = origin.store();

        let error = store.image().await.unwrap_err();
        assert!(
            matches!(&error, ReleaseError::Bundle(message) if message.contains("hashes to")),
            "{error}"
        );
        assert!(store
            .cached_image(&parse_release(manifest_json(VERSION, IMAGE).as_bytes()).unwrap())
            .is_none());
    }

    #[tokio::test]
    async fn follows_the_pointer_to_a_newly_promoted_release() {
        const NEXT: &[u8] = b"the build promoted while the server was already running";
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        let store = ReleaseStore {
            ttl: Duration::ZERO,
            ..origin.store()
        };
        assert_eq!(store.image().await.unwrap(), Bytes::from_static(IMAGE));

        origin.promote(manifest_json("v1.2.4", NEXT), NEXT.to_vec());

        assert_eq!(
            store.image().await.unwrap(),
            Bytes::from_static(NEXT),
            "a promoted release must replace the cached image"
        );
        assert_eq!(
            origin.paths().last().unwrap(),
            &format!("/bucket/firmware/v1.2.4/{IMAGE_NAME}"),
            "the image key must follow the version the pointer names"
        );
    }

    #[tokio::test]
    async fn refuses_an_image_larger_than_the_flashable_slot() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        origin.promote(manifest_json(VERSION, IMAGE), vec![0; MAX_IMAGE + 1]);

        let error = origin.store().image().await.unwrap_err();
        assert!(matches!(error, ReleaseError::Origin(_)), "{error}");
    }

    #[tokio::test]
    async fn refuses_a_manifest_larger_than_the_published_schema() {
        let padded = format!(
            "{}{}",
            manifest_json(VERSION, IMAGE),
            " ".repeat(MAX_MANIFEST)
        );
        let origin = FakeOrigin::start(padded, IMAGE.to_vec()).await;

        let error = origin.store().manifest().await.unwrap_err();
        assert!(matches!(error, ReleaseError::Origin(_)), "{error}");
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

    /// One Ed25519 key for the whole test run, standing in for the release
    /// signing key the publisher holds.
    fn signing_key() -> &'static (Vec<u8>, Vec<u8>) {
        static KEYS: OnceLock<(Vec<u8>, Vec<u8>)> = OnceLock::new();
        KEYS.get_or_init(|| {
            let random = SystemRandom::new();
            let document = Ed25519KeyPair::generate_pkcs8(&random).unwrap();
            let pair = Ed25519KeyPair::from_pkcs8(document.as_ref()).unwrap();
            (
                document.as_ref().to_vec(),
                pair.public_key().as_ref().to_vec(),
            )
        })
    }

    /// The envelope the publisher writes: hex signature, newline, manifest.
    fn signed(manifest: &str) -> String {
        signed_by(&signing_key().0, manifest)
    }

    fn signed_by(pkcs8: &[u8], manifest: &str) -> String {
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8).unwrap();
        format!(
            "{}\n{manifest}",
            hex(pair.sign(manifest.as_bytes()).as_ref())
        )
    }

    struct FakeOrigin {
        address: SocketAddr,
        state: Arc<OriginState>,
    }

    #[derive(Default)]
    struct OriginState {
        /// Replaces the signed envelope wholesale, for the cases where the
        /// envelope itself is what is under test.
        envelope: RwLock<Option<String>>,
        manifest: RwLock<String>,
        image: RwLock<Vec<u8>>,
        paths: RwLock<Vec<String>>,
        headers: RwLock<Option<HeaderMap>>,
        requests: AtomicUsize,
        failing: AtomicBool,
    }

    impl FakeOrigin {
        async fn start(manifest: String, image: Vec<u8>) -> Self {
            let state = Arc::new(OriginState {
                manifest: RwLock::new(manifest),
                image: RwLock::new(image),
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
            store_at(&self.address.to_string())
        }

        fn fail(&self) {
            self.state.failing.store(true, Ordering::SeqCst);
        }

        fn serve_envelope(&self, envelope: &str) {
            *self.state.envelope.write().unwrap() = Some(envelope.to_owned());
        }

        /// Replaces both objects, the way promoting a new release does.
        fn promote(&self, manifest: String, image: Vec<u8>) {
            *self.state.manifest.write().unwrap() = manifest;
            *self.state.image.write().unwrap() = image;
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
        if path.ends_with(POINTER_NAME) {
            let override_envelope = state.envelope.read().unwrap().clone();
            match override_envelope {
                Some(envelope) => envelope.into_response(),
                None => signed(&state.manifest.read().unwrap().clone()).into_response(),
            }
        } else if path.ends_with(MANIFEST_NAME) {
            state.manifest.read().unwrap().clone().into_response()
        } else {
            state.image.read().unwrap().clone().into_response()
        }
    }

    fn store_at(authority: &str) -> ReleaseStore {
        ReleaseStore {
            client: object_client(),
            scheme: Scheme::HTTP,
            authority: authority.parse().unwrap(),
            bucket: "bucket".to_owned(),
            prefix: "firmware".to_owned(),
            region: "eu-west-1".to_owned(),
            key_id: "key".to_owned(),
            secret: "secret".to_owned(),
            public_key: signing_key().1.clone(),
            ttl: Duration::from_secs(DEFAULT_TTL),
            cache: RwLock::new(Cache::default()),
        }
    }

    /// The error `ReleaseStore::configured` reports for a setting table it
    /// refuses. `ReleaseStore` deliberately has no `Debug`, since it holds the
    /// signing secret, so `unwrap_err` is not available here.
    fn configuration_error(settings: &[(&str, &str)]) -> String {
        match configured(settings) {
            Err(error) => error,
            Ok(_) => panic!("accepted {settings:?}"),
        }
    }

    /// `ReleaseStore::configured` over a fixed setting table, normalized exactly
    /// the way the environment reader normalizes real values.
    fn configured(settings: &[(&str, &str)]) -> Result<Option<ReleaseStore>, String> {
        let settings: Vec<(String, String)> = settings
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        ReleaseStore::configured(&|name| {
            settings
                .iter()
                .find(|(candidate, _)| candidate == name)
                .and_then(|(_, value)| blank_to_none(value))
        })
    }
}
