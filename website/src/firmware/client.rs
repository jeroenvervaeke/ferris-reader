//! Signed reads from the release object store.
//!
//! One responsibility: turn an object key into bytes, or into an error saying
//! why not. Every request is SigV4-signed, size-capped, and deadlined.

use std::time::{Duration, SystemTime};

use axum::http::{
    header::{AUTHORIZATION, HOST},
    StatusCode,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, Uri};
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client},
    rt::TokioExecutor,
};

use super::{
    config::StoreConfig,
    sigv4::{self, authorization, encoded_path, SigningInput, EMPTY_SHA256, SERVICE},
    ReleaseError,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

type HttpsClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Empty<Bytes>>;

pub(super) struct Objects {
    client: HttpsClient,
    pub(super) config: StoreConfig,
}

impl Objects {
    /// Only `ring` is enabled, so rustls resolves its default provider without
    /// a process-wide install. The roots are compiled in: the runtime image
    /// carries no certificate store.
    pub(super) fn new(config: StoreConfig) -> Self {
        let https = HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .build();
        Self {
            client: Client::builder(TokioExecutor::new()).build(https),
            config,
        }
    }

    /// Signed, size-capped GET of one object.
    pub(super) async fn get(&self, key: &str, limit: usize) -> Result<Bytes, ReleaseError> {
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
        let body = tokio::time::timeout(REQUEST_TIMEOUT, transfer)
            .await
            .map_err(|_| ReleaseError::Origin(format!("{key} timed out")))??;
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
    pub(super) fn signed_request(&self, key: &str) -> Result<Request<Empty<Bytes>>, ReleaseError> {
        let path = encoded_path(&self.config.bucket, key);
        let amz_date = sigv4::amz_date(SystemTime::now()).map_err(ReleaseError::Origin)?;
        let host = self.config.authority.as_str();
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
            key_id: &self.config.key_id,
            secret: &self.config.secret,
            region: &self.config.region,
            service: SERVICE,
            amz_date: &amz_date,
        });
        let uri = Uri::builder()
            .scheme(self.config.scheme.clone())
            .authority(self.config.authority.clone())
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

#[cfg(test)]
mod tests {
    use super::{
        super::{
            fixture,
            sigv4::{AmzDate, ALGORITHM},
            MANIFEST_NAME, POINTER,
        },
        *,
    };

    #[test]
    fn sends_the_host_header_the_signature_covers() {
        // Left to hyper, `Host` is rebuilt from the URI: an explicit default
        // port is dropped and an IPv6 authority loses its brackets, so the
        // store would hash a different `Host` than the one that was signed.
        for authority in ["s3.example.com", "s3.example.com:443", "127.0.0.1:9000"] {
            let objects = Objects::new(fixture::config(authority, Duration::from_secs(300)));
            let key = format!("firmware/{POINTER}/{MANIFEST_NAME}");
            let request = objects.signed_request(&key).unwrap();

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
                path: &format!("/bucket/{key}"),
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
            assert!(expected.starts_with(ALGORITHM));
        }
    }
}
