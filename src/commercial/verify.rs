//! Decode + verify a base64-encoded license blob against the baked-in
//! public keys (offline root, and the licence shop's web key). The
//! OPLB/CBOR wire-format decode and the ML-DSA-65 + Ed25519 composite
//! signature check are delegated to the MIT `signetlib` crate; everything
//! here is Stackpit's entitlement policy (product check, timestamp
//! coercion, and the typed [`License`] mapping). Stackpit never signs licenses.

use std::sync::{Arc, LazyLock};

use chrono::{DateTime, TimeZone, Utc};
use signetlib::{DecodeError, TrustedKey, Verifier};

use crate::commercial::license::{Feature, License};
use crate::commercial::{PUBLIC_KEY_DER, WEB_PUBLIC_KEY_DER};

/// The `product` claim this binary accepts. Per-product signing keys are the
/// real gate; this is defense-in-depth for clearer "wrong product" errors.
const EXPECTED_PRODUCT: &str = "stackpit";

// Parsing the ML-DSA keys is the expensive part, so it happens once.
static EMBEDDED: LazyLock<Arc<Verifier>> = LazyLock::new(|| {
    let key = |der| {
        // Compile-time constants; `tests::both_embedded_keys_parse_and_differ` guards them.
        TrustedKey::from_spki_der(der).expect("embedded license public key is valid")
    };
    Arc::new(Verifier::new(vec![
        key(PUBLIC_KEY_DER),
        key(WEB_PUBLIC_KEY_DER),
    ]))
});

/// Verifier trusting the embedded root and web keys. v1 (Ed25519-only)
/// blobs are rejected: no legacy allowlist is configured.
pub fn embedded_verifier() -> Arc<Verifier> {
    EMBEDDED.clone()
}

#[derive(Debug)]
pub enum VerifyError {
    /// Empty input. Surfaces nicer in the UI than "base64 error".
    Empty,
    /// Couldn't base64-decode, doesn't carry the magic, unknown version,
    /// or CBOR parse failure.
    Malformed(String),
    /// Parses fine, but doesn't verify against either baked-in key:
    /// tampered, or signed with a key this build doesn't trust (e.g. an old
    /// key after rotation).
    BadSignature,
    /// A v1 (Ed25519-only) blob. This build accepts v2 blobs only.
    UnsupportedFormat,
    /// Signed correctly but carries a different product's `product` claim.
    WrongProduct,
    /// `issued_at` or `expires_at` couldn't be coerced into a UTC
    /// `DateTime`. Should never happen for issuer-emitted blobs but is
    /// recorded explicitly so we don't accidentally accept zero-stamp
    /// licenses.
    BadTimestamp,
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyError::Empty => write!(f, "no license provided"),
            VerifyError::Malformed(s) => write!(f, "malformed license blob: {s}"),
            VerifyError::BadSignature => {
                write!(
                    f,
                    "license signature did not verify (wrong key or tampered)"
                )
            }
            VerifyError::UnsupportedFormat => write!(
                f,
                "license is in the v1 format, which this version of Stackpit no longer \
                 accepts; request a new license key"
            ),
            VerifyError::WrongProduct => write!(f, "license is for a different product"),
            VerifyError::BadTimestamp => write!(f, "license carries an invalid timestamp"),
        }
    }
}

impl std::error::Error for VerifyError {}

impl From<DecodeError> for VerifyError {
    fn from(e: DecodeError) -> Self {
        match e {
            DecodeError::Malformed(s) => VerifyError::Malformed(s),
            DecodeError::BadSignature
            | DecodeError::UnknownKey
            | DecodeError::AlgorithmMismatch => VerifyError::BadSignature,
            // The only v1 outcome without a legacy allowlist.
            DecodeError::NotAllowlisted => VerifyError::UnsupportedFormat,
        }
    }
}

/// Flash key for the activate page. A key rather than English text because the
/// activate handler redirects and the banner is resolved against the request
/// locale on the other side; the detailed `Display` form goes into
/// `tracing::warn` for the operator.
pub fn user_message(err: &VerifyError) -> &'static str {
    match err {
        VerifyError::Empty => crate::html::flash::LICENSE_EMPTY,
        VerifyError::BadSignature => crate::html::flash::LICENSE_BAD_SIGNATURE,
        VerifyError::UnsupportedFormat => crate::html::flash::LICENSE_UNSUPPORTED_FORMAT,
        VerifyError::WrongProduct => crate::html::flash::LICENSE_WRONG_PRODUCT,
        _ => crate::html::flash::LICENSE_UNREADABLE,
    }
}

/// Decode a base64 license blob, verify its signature against `verifier`'s
/// trusted keys, and convert it into the typed [`License`].
pub fn decode_and_verify(verifier: &Verifier, b64: &str) -> Result<License, VerifyError> {
    let trimmed = b64.trim();
    if trimmed.is_empty() {
        return Err(VerifyError::Empty);
    }

    let claims = verifier.verify(trimmed)?;

    if !claims.product.is_empty() && claims.product != EXPECTED_PRODUCT {
        return Err(VerifyError::WrongProduct);
    }

    into_license(claims)
}

fn into_license(claims: signetlib::claims::Claims) -> Result<License, VerifyError> {
    let issued_at = unix_to_utc(claims.issued_at)?;
    let expires_at = match claims.expires_at {
        Some(ts) => Some(unix_to_utc(ts)?),
        None => None,
    };
    let features = claims
        .features
        .iter()
        .filter_map(|s| Feature::from_wire(s))
        .collect();
    Ok(License {
        license_id: claims.license_id,
        customer: claims.customer,
        email: claims.email,
        issued_at,
        expires_at,
        features,
        max_orgs: claims.max_orgs,
        tier: claims.tier,
        product: claims.product,
    })
}

fn unix_to_utc(ts: i64) -> Result<DateTime<Utc>, VerifyError> {
    match Utc.timestamp_opt(ts, 0).single() {
        Some(dt) => Ok(dt),
        None => Err(VerifyError::BadTimestamp),
    }
}

/// Issue licences against a throwaway composite key.
#[cfg(test)]
pub(crate) mod test_issuer {
    use signetlib::{IssueParams, IssuerKey, Verifier};

    /// A real v1 (Ed25519-only) blob for product=stackpit, as older releases accepted.
    pub(crate) const V1_BLOB: &str = "T1BMQgGiYWNYxKxhdgFqbGljZW5zZV9pZHggZTg0NjQ3MzAwNTAzYmU4Nzc5MmM3OGMxZmM5YjZkMzFoY3VzdG9tZXJtU3RhY2twaXQgVGVzdGVlbWFpbHJ0ZXN0QHN0YWNrcGl0LnRlc3RkdGllcmhidXNpbmVzc2dwcm9kdWN0aHN0YWNrcGl0aWlzc3VlZF9hdBpqSpSiamV4cGlyZXNfYXQacr0L/2hmZWF0dXJlc4BobWF4X29yZ3P2aW1heF9zZWF0c/Zkbm90ZWBhc1hAr9JqsTMXdMOfBt5J+uB5zSitJG3wwVyaTy66Cb7d8HrVqKt0oqhX9ygkaoroJBgNo7ZlHMRN486SIBq7tuyGCA==";

    pub(crate) struct TestIssuer {
        key: IssuerKey,
    }

    impl TestIssuer {
        pub(crate) fn new() -> Self {
            Self {
                key: IssuerKey::generate().expect("generate test issuer key"),
            }
        }

        pub(crate) fn verifier(&self) -> Verifier {
            Verifier::new(vec![self.key.trusted_key().clone()])
        }

        pub(crate) fn issue(
            &self,
            product: &str,
            tier: &str,
            expires_at: Option<i64>,
            features: &[&str],
        ) -> String {
            let params = IssueParams {
                product: product.into(),
                customer: "Stackpit Test".into(),
                email: "test@stackpit.test".into(),
                tier: tier.into(),
                expires_at,
                features: features.iter().map(|f| (*f).to_string()).collect(),
                max_orgs: None,
                max_seats: None,
                note: String::new(),
            };
            signetlib::issue(params, chrono::Utc::now().timestamp(), &self.key)
                .expect("issue test license")
                .blob
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_issuer::TestIssuer;
    use super::test_issuer::V1_BLOB;
    use super::*;
    use crate::commercial::license::{classify, evaluate_feature, FeatureStatus, LicenseStatus};
    use crate::commercial::GRACE_DAYS;

    fn in_a_year() -> Option<i64> {
        Some(Utc::now().timestamp() + 365 * 86_400)
    }

    #[test]
    fn empty_input_rejected() {
        assert!(matches!(
            decode_and_verify(&embedded_verifier(), ""),
            Err(VerifyError::Empty)
        ));
    }

    #[test]
    fn garbage_rejected() {
        assert!(matches!(
            decode_and_verify(&embedded_verifier(), "not-a-license"),
            Err(VerifyError::Malformed(_))
        ));
    }

    #[test]
    fn valid_license_verifies() {
        let issuer = TestIssuer::new();
        let blob = issuer.issue("stackpit", "pro", in_a_year(), &["observability"]);
        let license = decode_and_verify(&issuer.verifier(), &format!("  {blob}\n"))
            .expect("issued blob verifies");
        assert_eq!(license.customer, "Stackpit Test");
        assert_eq!(license.email, "test@stackpit.test");
        assert_eq!(license.tier, "pro");
        assert_eq!(license.product, "stackpit");
        assert!(license.expires_at.is_some());
    }

    #[test]
    fn tampered_license_rejected() {
        let issuer = TestIssuer::new();
        let blob = issuer.issue("stackpit", "pro", in_a_year(), &[]);
        let mut bytes = base64_decode(&blob);
        // Flip a byte inside the signature, which ends the envelope.
        let last = bytes.len() - 10;
        bytes[last] ^= 0x01;
        let tampered = base64_encode(&bytes);
        assert!(matches!(
            decode_and_verify(&issuer.verifier(), &tampered),
            Err(VerifyError::BadSignature)
        ));
    }

    #[test]
    fn license_from_another_key_rejected() {
        let blob = TestIssuer::new().issue("stackpit", "pro", in_a_year(), &[]);
        let other = TestIssuer::new();
        let err = decode_and_verify(&other.verifier(), &blob).unwrap_err();
        assert!(matches!(err, VerifyError::BadSignature));
        assert_eq!(
            user_message(&err),
            crate::html::flash::LICENSE_BAD_SIGNATURE
        );
        assert!(matches!(
            decode_and_verify(&embedded_verifier(), &blob),
            Err(VerifyError::BadSignature)
        ));
    }

    #[test]
    fn expired_license_verifies_then_classifies_as_grace_or_expired() {
        let issuer = TestIssuer::new();
        let ten_days_ago = Utc::now().timestamp() - 10 * 86_400;
        let blob = issuer.issue("stackpit", "pro", Some(ten_days_ago), &["observability"]);
        let license = decode_and_verify(&issuer.verifier(), &blob).expect("expired still verifies");
        let now = Utc::now();
        assert!(matches!(
            classify(license.clone(), GRACE_DAYS, now),
            LicenseStatus::Grace(_)
        ));
        assert!(matches!(
            classify(
                license,
                GRACE_DAYS,
                now + chrono::Duration::days(GRACE_DAYS)
            ),
            LicenseStatus::Expired(_)
        ));
    }

    #[test]
    fn v1_license_rejected_as_unsupported_format() {
        let err = decode_and_verify(&embedded_verifier(), V1_BLOB).unwrap_err();
        assert!(matches!(err, VerifyError::UnsupportedFormat), "{err:?}");
        assert_eq!(
            user_message(&err),
            crate::html::flash::LICENSE_UNSUPPORTED_FORMAT
        );
        assert!(err.to_string().contains("request a new license key"));
    }

    #[test]
    fn other_product_rejected() {
        let issuer = TestIssuer::new();
        let blob = issuer.issue("forseti", "pro", in_a_year(), &[]);
        assert!(matches!(
            decode_and_verify(&issuer.verifier(), &blob),
            Err(VerifyError::WrongProduct)
        ));
    }

    #[test]
    fn features_gate_as_before() {
        let issuer = TestIssuer::new();
        let blob = issuer.issue(
            "stackpit",
            "pro",
            in_a_year(),
            &["observability", "not-a-stackpit-feature"],
        );
        let license = decode_and_verify(&issuer.verifier(), &blob).expect("verifies");
        assert_eq!(license.features, vec![Feature::Observability]);
        let status = classify(license, GRACE_DAYS, Utc::now());
        assert!(matches!(
            evaluate_feature(&status, Feature::Observability),
            FeatureStatus::Allowed
        ));
        assert!(matches!(
            evaluate_feature(&status, Feature::Integrations),
            FeatureStatus::Locked
        ));
    }

    /// A truncated file, or web-pubkey.der holding a copy of the root key,
    /// would silently collapse this back to single-key verification.
    #[test]
    fn both_embedded_keys_parse_and_differ() {
        let root = TrustedKey::from_spki_der(PUBLIC_KEY_DER).expect("root pubkey parses");
        let web = TrustedKey::from_spki_der(WEB_PUBLIC_KEY_DER).expect("web pubkey parses");
        assert_ne!(
            root.key_id(),
            web.key_id(),
            "web-pubkey.der must not be a copy of pubkey.der"
        );
        let _ = embedded_verifier();
    }

    fn base64_decode(s: &str) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(s)
            .expect("test blob is base64")
    }

    fn base64_encode(b: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(b)
    }
}
