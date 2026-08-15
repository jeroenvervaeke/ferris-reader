use js_sys::{Reflect, Uint8Array};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::JsFuture;
use web_sys::{RequestCache, RequestInit, Response};

use super::js::{await_call, js_message, string_field, window};
use crate::{
    device::{bind_release_identity, validate_image, validate_release_identity},
    identity::{matches_expected, FirmwareIdentity},
    FlashResult, RecoveryAction,
};

const RELEASE_IMAGE: &str = "ferris-reader-x3.bin";

pub(super) struct Release {
    pub(super) version: String,
    firmware_version: String,
    image_id: String,
    pub(super) commit: String,
    size: usize,
    sha256: String,
}

impl Release {
    pub(super) async fn fetch() -> FlashResult<Self> {
        let response = fetch("/firmware/release.json", RequestCache::NoStore).await?;
        let manifest = JsFuture::from(response.json().map_err(js_message)?)
            .await
            .map_err(js_message)?;
        let version = string_field(&manifest, "version")?;
        let firmware_version = string_field(&manifest, "firmware_version")?;
        let image_id = string_field(&manifest, "image_id")?;
        let commit = string_field(&manifest, "commit")?;
        let file = string_field(&manifest, "file")?;
        let sha256 = string_field(&manifest, "sha256")?.to_ascii_lowercase();
        let size = Reflect::get(&manifest, &"size".into())
            .map_err(js_message)?
            .as_f64()
            .filter(|value| {
                value.is_finite()
                    && value.fract() == 0.0
                    && *value >= 24.0
                    && *value <= 0x64_0000 as f64
            })
            .ok_or_else(|| "The release manifest has an invalid image size.".to_owned())?
            as usize;
        if file != RELEASE_IMAGE
            || sha256.len() != 64
            || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err("The release manifest is invalid.".into());
        }
        validate_release_identity(&firmware_version, &image_id, &commit)?;
        Ok(Self {
            version,
            firmware_version,
            image_id,
            commit,
            size,
            sha256,
        })
    }

    pub(super) async fn download(&self) -> FlashResult<Vec<u8>> {
        let path = format!("/firmware/{RELEASE_IMAGE}?sha256={}", self.sha256);
        let response = fetch(&path, RequestCache::Default).await?;
        let buffer = JsFuture::from(response.array_buffer().map_err(js_message)?)
            .await
            .map_err(js_message)?;
        let bytes = Uint8Array::new(&buffer).to_vec();
        if bytes.len() != self.size {
            return Err("The downloaded firmware size does not match the release manifest.".into());
        }
        let digest = sha256(&bytes).await?;
        if digest != self.sha256 {
            return Err(
                "The downloaded firmware checksum does not match the release manifest.".into(),
            );
        }
        Ok(bytes)
    }

    pub(super) fn verify_image(&self, image: &[u8], action: &RecoveryAction) -> FlashResult<()> {
        validate_release_identity(&self.firmware_version, &self.image_id, &self.commit)?;
        let (destination, chip_revision) = match action {
            RecoveryAction::Install(plan) => (plan.destination, plan.chip_revision),
            RecoveryAction::Confirm(plan) => (plan.destination, plan.chip_revision),
        };
        let identity = validate_image(image, destination, chip_revision)?;
        bind_release_identity(&identity, &self.firmware_version, &self.image_id)
    }

    pub(super) fn runtime_matches(&self, identity: Option<&FirmwareIdentity>) -> bool {
        identity.is_some_and(|identity| {
            matches_expected(
                identity,
                &self.firmware_version,
                &self.commit,
                &self.image_id,
            )
        })
    }

    pub(super) fn require_runtime(&self, identity: &FirmwareIdentity) -> FlashResult<()> {
        if self.runtime_matches(Some(identity)) {
            Ok(())
        } else {
            Err("The reader booted firmware that does not match the verified release.".into())
        }
    }
}

async fn fetch(path: &str, cache: RequestCache) -> FlashResult<Response> {
    let init = RequestInit::new();
    init.set_cache(cache);
    let response = JsFuture::from(window().fetch_with_str_and_init(path, &init))
        .await
        .map_err(js_message)?
        .dyn_into::<Response>()
        .map_err(|_| "The server returned an invalid response.".to_owned())?;
    if !response.ok() {
        return Err(format!(
            "The released firmware is unavailable (HTTP {}).",
            response.status()
        ));
    }
    Ok(response)
}

async fn sha256(bytes: &[u8]) -> FlashResult<String> {
    let window = window().into();
    let crypto = Reflect::get(&window, &"crypto".into()).map_err(js_message)?;
    let subtle = Reflect::get(&crypto, &"subtle".into()).map_err(js_message)?;
    let data = Uint8Array::from(bytes);
    let digest = await_call(&subtle, "digest", &["SHA-256".into(), data.into()]).await?;
    Ok(Uint8Array::new(&digest)
        .to_vec()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}
