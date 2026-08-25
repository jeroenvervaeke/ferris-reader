//! AWS SigV4 signing for object store reads.
//!
//! The store authenticates every GET, so each request carries a signature over
//! its own canonical form. The algorithm is unforgiving — one byte out of place
//! in the canonical request yields a signature the store rejects as bad
//! credentials — so the two published AWS worked examples are checked into the
//! tests below rather than trusting this to be self-consistent.

use std::time::{SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use super::hex;

pub(super) const SERVICE: &str = "s3";
pub(super) const ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// SHA-256 of the empty body every signed GET sends.
pub(super) const EMPTY_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

pub(super) struct SigningInput<'a> {
    pub(super) method: &'a str,
    /// Already URI-encoded, beginning with `/`.
    pub(super) path: &'a str,
    pub(super) query: &'a str,
    /// Lowercase header names with trimmed values, in any order.
    pub(super) headers: &'a [(&'a str, &'a str)],
    pub(super) payload_sha256: &'a str,
    pub(super) key_id: &'a str,
    pub(super) secret: &'a str,
    pub(super) region: &'a str,
    pub(super) service: &'a str,
    pub(super) amz_date: &'a AmzDate,
}

/// `YYYYMMDDTHHMMSSZ`, the only timestamp format SigV4 accepts. Building one
/// is the only way to get the `YYYYMMDD` credential-scope stamp, so the two can
/// never disagree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AmzDate(pub(super) String);

impl AmzDate {
    pub(super) fn stamp(&self) -> &str {
        &self.0[..8]
    }
}

pub(super) fn authorization(input: &SigningInput) -> String {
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

/// Path-style addressing: `/<bucket>/<key>`, every segment URI-encoded the way
/// the signature demands.
pub(super) fn encoded_path(bucket: &str, key: &str) -> String {
    let mut path = String::from("/");
    path.push_str(&uri_encode(bucket));
    for segment in key.split('/') {
        path.push('/');
        path.push_str(&uri_encode(segment));
    }
    path
}

pub(super) fn amz_date(now: SystemTime) -> Result<AmzDate, String> {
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

fn hmac(key: &[u8], message: &[u8]) -> Vec<u8> {
    // Infallible: `new_from_slice` only rejects a key length, and HMAC is
    // defined for every length, so the `hmac` crate never returns `Err` here.
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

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
        assert!(
            s3_example(&[
                ("host", "examplebucket.s3.amazonaws.com"),
                ("range", "bytes=0-9"),
                ("x-amz-content-sha256", EMPTY_SHA256),
                ("x-amz-date", "20130524T000000Z"),
            ])
            .ends_with(
                "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
            ),
            "unexpected signature"
        );
    }

    #[test]
    fn sorts_canonical_headers_regardless_of_the_order_given() {
        let ordered = [
            ("host", "examplebucket.s3.amazonaws.com"),
            ("range", "bytes=0-9"),
            ("x-amz-content-sha256", EMPTY_SHA256),
            ("x-amz-date", "20130524T000000Z"),
        ];
        let mut shuffled = ordered;
        shuffled.reverse();
        assert_eq!(s3_example(&ordered), s3_example(&shuffled));
        assert!(s3_example(&shuffled).ends_with(
            "Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        ));
    }

    #[test]
    fn formats_timestamps_the_way_sigv4_requires() {
        for (seconds, expected) in [
            (0, "19700101T000000Z"),
            (1_440_938_160, "20150830T123600Z"),
            (951_782_400, "20000229T000000Z"),
            (4_107_542_399, "21000228T235959Z"),
        ] {
            let now = std::time::UNIX_EPOCH + Duration::from_secs(seconds);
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

    /// The Amazon S3 SigV4 "GET Object" worked example, signed over whatever
    /// header order the caller supplies.
    fn s3_example(headers: &[(&str, &str)]) -> String {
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
    }
}
