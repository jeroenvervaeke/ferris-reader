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
//! Everything the object store returns is untrusted until it is parsed in
//! [`manifest`]: the manifest must match the published schema, and the image
//! must match the manifest's size and SHA-256 before it is cached or served.
//! That is a consistency check and not provenance — both objects live in the
//! same bucket — so the browser repeats it and adds full ESP image validation.

mod cache;
mod client;
mod config;
#[cfg(test)]
mod fixture;
mod manifest;
mod sigv4;

use std::sync::Arc;

use axum::{
    body::Body,
    extract::State,
    http::{header::CONTENT_TYPE, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use bytes::Bytes;
use sha2::{Digest, Sha256};

use cache::Cached;
use client::Objects;
use config::StoreConfig;
use manifest::{parse_release, Release};

/// The only image the browser installer flashes; the X4 shares it.
const IMAGE_NAME: &str = "ferris-reader-x3.bin";
const MANIFEST_NAME: &str = "release.json";
/// Mutable pointer folder overwritten when a stable release is promoted.
const POINTER: &str = "latest";
const MAX_MANIFEST: usize = 4096;

/// A firmware bundle published in the release object store.
pub struct ReleaseStore {
    objects: Objects,
    cache: Cached,
}

impl ReleaseStore {
    /// The configured store, or `None` when the firmware is served from the
    /// local `public/firmware` directory instead.
    pub fn from_env() -> Result<Option<Self>, String> {
        Ok(StoreConfig::from_env()?.map(Self::new))
    }

    fn new(config: StoreConfig) -> Self {
        Self {
            objects: Objects::new(config),
            cache: Cached::default(),
        }
    }

    async fn manifest(&self) -> Result<Bytes, ReleaseError> {
        Ok(self.release().await?.0)
    }

    async fn image(&self) -> Result<Bytes, ReleaseError> {
        let (_, release) = self.release().await?;
        if let Some(cached) = self.cache.image(&release) {
            return Ok(cached);
        }
        let key = format!(
            "{}/{}/{IMAGE_NAME}",
            self.objects.config.prefix, release.version.0
        );
        // The manifest states the exact length, so refuse to buffer more than
        // that rather than the whole flashable slot.
        let bytes = self.fetch(&key, release.size).await?;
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
        self.cache.put_image(release.sha256, bytes.clone());
        Ok(bytes)
    }

    /// The current manifest bytes and their parsed release. A stale manifest is
    /// preferred over failing: an object store hiccup must not take the
    /// installer down, and the promoted release rarely changes.
    ///
    /// Concurrent misses each fetch; the objects are small, immutable and
    /// idempotent, so collapsing them would cost more than it saves.
    async fn release(&self) -> Result<(Bytes, Release), ReleaseError> {
        if let Some(fresh) = self.cache.manifest(Some(self.objects.config.ttl)) {
            return Ok(fresh);
        }
        if self.cache.failing() {
            if let Some(stale) = self.cache.manifest(None) {
                return Ok(stale);
            }
        }
        let key = format!("{}/{POINTER}/{MANIFEST_NAME}", self.objects.config.prefix);
        let error = match self.fetch(&key, MAX_MANIFEST).await {
            Ok(bytes) => match parse_release(&bytes) {
                Ok(release) => {
                    self.cache.put_manifest(bytes.clone(), release.clone());
                    return Ok((bytes, release));
                }
                Err(error) => ReleaseError::Bundle(format!("{key}: {error}")),
            },
            Err(error) => error,
        };
        match self.cache.manifest(None) {
            Some(stale) => {
                eprintln!("firmware: serving the cached release manifest: {error}");
                Ok(stale)
            }
            None => Err(error),
        }
    }
}

impl ReleaseStore {
    /// A fetch that also keeps the failure marker, so a dark object store is
    /// left alone rather than costing every visitor a full request timeout.
    async fn fetch(&self, key: &str, limit: usize) -> Result<Bytes, ReleaseError> {
        if self.cache.failing() {
            return Err(ReleaseError::Origin(format!(
                "{key} not requested while the object store is failing"
            )));
        }
        match self.objects.get(key, limit).await {
            Ok(bytes) => {
                self.cache.clear_failure();
                Ok(bytes)
            }
            Err(error) => {
                self.cache.mark_failure();
                Err(error)
            }
        }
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn lowercase_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, SocketAddr},
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            RwLock,
        },
        time::Duration,
    };

    use axum::{extract::Path, http::HeaderMap};
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    use super::{
        fixture::{self, manifest_json, IMAGE, VERSION},
        manifest::MAX_IMAGE,
        *,
    };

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
    async fn follows_the_pointer_to_a_newly_promoted_release() {
        const NEXT: &[u8] = b"the build promoted while the server was already running";
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        let store = origin.store_without_caching();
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
    async fn refuses_an_image_whose_size_does_not_match_the_manifest() {
        let origin =
            FakeOrigin::start(manifest_json(VERSION, IMAGE), b"a different build".to_vec()).await;
        let store = origin.store();

        let error = store.image().await.unwrap_err();
        assert!(
            matches!(&error, ReleaseError::Bundle(message) if message.contains("bytes, the manifest says")),
            "{error}"
        );
        assert!(store.cache.image(&released()).is_none());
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
        assert!(store.cache.image(&released()).is_none());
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
        let store = origin.store_without_caching();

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
    async fn leaves_a_failing_object_store_alone_before_retrying() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        let store = origin.store_without_caching();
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
    async fn reports_a_bad_gateway_when_there_is_nothing_to_serve() {
        let origin = FakeOrigin::start(manifest_json(VERSION, IMAGE), IMAGE.to_vec()).await;
        origin.fail();
        let error = origin.store().manifest().await.unwrap_err();
        assert!(matches!(error, ReleaseError::Origin(_)), "{error}");
        assert_eq!(error.into_response().status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn routes_both_installer_downloads() {
        use sha2::{Digest, Sha256};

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

    #[tokio::test]
    async fn signs_every_object_request_on_the_wire() {
        use axum::http::header::AUTHORIZATION;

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
                "AWS4-HMAC-SHA256 Credential=key/{}/eu-west-1/s3/aws4_request, \
                 SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature=",
                &sent[..8]
            )),
            "unexpected authorization: {authorization}"
        );
        assert_eq!(
            headers.get("x-amz-content-sha256").unwrap(),
            super::sigv4::EMPTY_SHA256
        );
        assert_eq!(
            headers.get(axum::http::header::HOST).unwrap(),
            &origin.address.to_string()
        );
    }

    fn released() -> Release {
        parse_release(manifest_json(VERSION, IMAGE).as_bytes()).unwrap()
    }

    async fn request(router: &Router, path: &str) -> (StatusCode, String, Bytes) {
        use http_body_util::BodyExt;

        let response = router
            .clone()
            .oneshot(hyper::Request::get(path).body(Body::empty()).unwrap())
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

    struct FakeOrigin {
        address: SocketAddr,
        state: Arc<OriginState>,
    }

    #[derive(Default)]
    struct OriginState {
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
            self.store_with_ttl(Duration::from_secs(300))
        }

        /// A store that re-reads the pointer every time, for the cases about
        /// what happens after the cached manifest expires.
        fn store_without_caching(&self) -> ReleaseStore {
            self.store_with_ttl(Duration::ZERO)
        }

        fn store_with_ttl(&self, ttl: Duration) -> ReleaseStore {
            ReleaseStore::new(fixture::config(&self.address.to_string(), ttl))
        }

        fn fail(&self) {
            self.state.failing.store(true, Ordering::SeqCst);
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
        if path.ends_with(MANIFEST_NAME) {
            state.manifest.read().unwrap().clone().into_response()
        } else {
            state.image.read().unwrap().clone().into_response()
        }
    }
}
