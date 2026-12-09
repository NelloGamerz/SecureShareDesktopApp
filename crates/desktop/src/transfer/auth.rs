//! Offline verification of the server-minted device-to-device transfer token.
//!
//! On ACCEPT/RESUME the backend mints a short-lived RS256 JWT and hands it to
//! the *sender*. The sender presents it on the direct-connection handshake; the
//! receiver verifies it against the backend's public key without calling the
//! backend. The token names both devices and the transfer, so a valid signature
//! alone is not enough: every claim is checked against what the receiver was
//! told to expect.
//!
//! The token is a credential. It is never logged, and it is not part of the
//! transfer manifest.

use std::{
    collections::HashMap,
    sync::RwLock,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rsa::{
    pkcs1v15::{Signature, VerifyingKey},
    pkcs8::DecodePublicKey,
    signature::Verifier,
    RsaPublicKey,
};
use serde::Deserialize;
use sha2::Sha256;
use uuid::Uuid;

/// The header the sender presents the token under.
///
/// Separate from `Authorization`, which already carries the transfer token on
/// the same handshake.
pub const DEVICE_AUTH_HEADER: &str = "x-vilsend-device-auth";

/// The only value the `purpose` claim may hold for a transfer token.
pub const DEVICE_AUTH_PURPOSE: &str = "device-to-device-transfer";

/// How far the receiver's clock may trail the minter's before `exp` counts as
/// passed.
const CLOCK_SKEW_SECS: i64 = 30;

/// The claims a sender's transfer token carries.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TransferTokenClaims {
    /// The transfer this token authorises.
    pub sub: String,
    /// The minting backend.
    pub iss: String,
    /// Unix seconds after which the token is dead.
    pub exp: i64,
    /// Always [`DEVICE_AUTH_PURPOSE`].
    pub purpose: String,
    #[serde(alias = "senderDeviceId")]
    pub sender_device_id: Uuid,
    #[serde(alias = "receiverDeviceId")]
    pub receiver_device_id: Uuid,
    #[serde(alias = "senderUserId")]
    pub sender_user_id: String,
    #[serde(alias = "receiverUserId")]
    pub receiver_user_id: String,
}

/// Why a presented token was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("token signature is not valid")]
    SignatureInvalid,
    #[error("token was issued by an unexpected issuer")]
    IssuerMismatch,
    #[error("token has expired")]
    Expired,
    #[error("token has the wrong purpose")]
    WrongPurpose,
    #[error("token is for a different transfer")]
    WrongTransfer,
    #[error("token is for a different sender device")]
    WrongSenderDevice,
    #[error("token is for a different receiver device")]
    WrongReceiverDevice,
    #[error("could not decode token: {0}")]
    Decode(String),
}

/// A backend signing key, parsed from its PEM encoding.
#[derive(Clone)]
pub struct PublicKey {
    inner: RsaPublicKey,
}

impl PublicKey {
    /// Parse an RS256 public key from PEM (SPKI or PKCS#1).
    pub fn from_pem(pem: &str) -> Result<Self, AuthError> {
        RsaPublicKey::from_public_key_pem(pem)
            .map(|inner| Self { inner })
            .map_err(|error| AuthError::Decode(format!("public key: {error}")))
    }
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PublicKey(<rsa>)")
    }
}

/// Where the backend's signing keys come from, by `serverKeyId`.
///
/// A trait so the key source can be a bundled resource, a JWKS fetch or the
/// webview handing the key over after ACCEPT — the verification below does not
/// care which, and no key is compiled in.
pub trait PublicKeyStore: Send + Sync {
    /// The key for `key_id`, or `None` when this store has never seen that id.
    fn public_key(&self, key_id: &str) -> Option<PublicKey>;
}

/// In-memory key store, populated at runtime.
#[derive(Default)]
pub struct MemoryPublicKeyStore {
    keys: RwLock<HashMap<String, PublicKey>>,
}

impl MemoryPublicKeyStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or replace the key published as `key_id`.
    pub fn insert(&self, key_id: impl Into<String>, public_key: PublicKey) {
        if let Ok(mut keys) = self.keys.write() {
            keys.insert(key_id.into(), public_key);
        }
    }
}

impl PublicKeyStore for MemoryPublicKeyStore {
    fn public_key(&self, key_id: &str) -> Option<PublicKey> {
        self.keys.read().ok()?.get(key_id).cloned()
    }
}

/// What the receiver holds the token to on this transfer.
pub struct VerifyExpectations<'a> {
    /// The transfer being received.
    pub transfer_id: Uuid,
    /// The device id the backend said the sender will use.
    pub expected_sender_device_id: Uuid,
    /// This receiver's own device id.
    pub my_receiver_device_id: Uuid,
    /// The backend's issuer, from config.
    pub expected_issuer: &'a str,
    /// Always [`DEVICE_AUTH_PURPOSE`].
    pub expected_purpose: &'static str,
}

/// The header pair the handshake should attach for `token`.
pub fn encode_presentation_header(token: &str) -> (String, String) {
    (DEVICE_AUTH_HEADER.to_owned(), format!("Bearer {token}"))
}

/// The token out of a presented header value, or `None` if it is not a bearer.
pub fn presented_bearer(value: &str) -> Option<&str> {
    value
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

/// Verify a presented token and every claim the receiver expects.
///
/// Checks run in a fixed order so the reported failure is the first thing
/// wrong: signature, issuer, expiry, purpose, transfer, sender device, receiver
/// device.
pub fn verify_sender_token(
    token: &str,
    public_key: &PublicKey,
    expected: &VerifyExpectations<'_>,
) -> Result<TransferTokenClaims, AuthError> {
    let mut segments = token.split('.');
    let (Some(header_b64), Some(claims_b64), Some(signature_b64), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return Err(AuthError::Decode(
            "token is not three dot-separated segments".into(),
        ));
    };

    let header_bytes = URL_SAFE_NO_PAD
        .decode(header_b64)
        .map_err(|error| AuthError::Decode(format!("header: {error}")))?;
    let header: JwtHeader = serde_json::from_slice(&header_bytes)
        .map_err(|error| AuthError::Decode(format!("header: {error}")))?;

    // RS256 only. Accepting the header's own `alg` is how `alg: none` and
    // algorithm-confusion attacks work, so anything else is an invalid signature.
    if header.alg != "RS256" {
        return Err(AuthError::SignatureInvalid);
    }

    let signature_bytes = URL_SAFE_NO_PAD
        .decode(signature_b64)
        .map_err(|_| AuthError::SignatureInvalid)?;
    let signature =
        Signature::try_from(signature_bytes.as_slice()).map_err(|_| AuthError::SignatureInvalid)?;
    let signed = format!("{header_b64}.{claims_b64}");

    VerifyingKey::<Sha256>::new(public_key.inner.clone())
        .verify(signed.as_bytes(), &signature)
        .map_err(|_| AuthError::SignatureInvalid)?;

    let claims_bytes = URL_SAFE_NO_PAD
        .decode(claims_b64)
        .map_err(|error| AuthError::Decode(format!("claims: {error}")))?;
    let claims: TransferTokenClaims = serde_json::from_slice(&claims_bytes)
        .map_err(|error| AuthError::Decode(format!("claims: {error}")))?;

    if claims.iss != expected.expected_issuer {
        return Err(AuthError::IssuerMismatch);
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(i64::MAX);

    if now > claims.exp.saturating_add(CLOCK_SKEW_SECS) {
        return Err(AuthError::Expired);
    }

    if claims.purpose != expected.expected_purpose {
        return Err(AuthError::WrongPurpose);
    }

    if claims.sub != expected.transfer_id.to_string() {
        return Err(AuthError::WrongTransfer);
    }

    if claims.sender_device_id != expected.expected_sender_device_id {
        return Err(AuthError::WrongSenderDevice);
    }

    if claims.receiver_device_id != expected.my_receiver_device_id {
        return Err(AuthError::WrongReceiverDevice);
    }

    Ok(claims)
}

#[derive(Deserialize)]
struct JwtHeader {
    alg: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::{
        pkcs1v15::SigningKey,
        signature::{SignatureEncoding, Signer},
        RsaPrivateKey,
    };
    use serde_json::json;
    use std::sync::OnceLock;

    fn fixture() -> &'static (SigningKey<Sha256>, PublicKey) {
        static FIXTURE: OnceLock<(SigningKey<Sha256>, PublicKey)> = OnceLock::new();

        FIXTURE.get_or_init(|| {
            let private =
                RsaPrivateKey::new(&mut rand::rngs::OsRng, 2048).expect("test key generation");
            let public = PublicKey {
                inner: RsaPublicKey::from(&private),
            };

            (SigningKey::<Sha256>::new(private), public)
        })
    }

    fn sign(claims: &serde_json::Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims).unwrap());
        let signed = format!("{header}.{payload}");
        let signature = fixture().0.sign(signed.as_bytes());

        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes()))
    }

    fn ids() -> (Uuid, Uuid, Uuid) {
        (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3))
    }

    fn claims() -> serde_json::Value {
        let (transfer, sender, receiver) = ids();

        json!({
            "sub": transfer.to_string(),
            "iss": "https://api.vilsend.test",
            "exp": now() + 3600,
            "purpose": DEVICE_AUTH_PURPOSE,
            "sender_device_id": sender.to_string(),
            "receiver_device_id": receiver.to_string(),
            "sender_user_id": "user-a",
            "receiver_user_id": "user-b",
        })
    }

    fn now() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn verify(claims: &serde_json::Value) -> Result<TransferTokenClaims, AuthError> {
        let (transfer, sender, receiver) = ids();
        let expectations = VerifyExpectations {
            transfer_id: transfer,
            expected_sender_device_id: sender,
            my_receiver_device_id: receiver,
            expected_issuer: "https://api.vilsend.test",
            expected_purpose: DEVICE_AUTH_PURPOSE,
        };

        verify_sender_token(&sign(claims), &fixture().1, &expectations)
    }

    #[test]
    fn a_valid_token_passes_and_yields_its_claims() {
        let claims = verify(&claims()).expect("valid token");

        assert_eq!(claims.sub, ids().0.to_string());
        assert_eq!(claims.sender_device_id, ids().1);
        assert_eq!(claims.receiver_device_id, ids().2);
        assert_eq!(claims.purpose, DEVICE_AUTH_PURPOSE);
    }

    #[test]
    fn a_token_for_another_issuer_is_rejected() {
        let mut claims = claims();
        claims["iss"] = json!("https://attacker.test");

        assert!(matches!(verify(&claims), Err(AuthError::IssuerMismatch)));
    }

    #[test]
    fn an_expired_token_is_rejected_beyond_the_skew() {
        let mut claims = claims();
        claims["exp"] = json!(now() - CLOCK_SKEW_SECS - 1);

        assert!(matches!(verify(&claims), Err(AuthError::Expired)));
    }

    #[test]
    fn a_token_for_another_purpose_is_rejected() {
        let mut claims = claims();
        claims["purpose"] = json!("login");

        assert!(matches!(verify(&claims), Err(AuthError::WrongPurpose)));
    }

    #[test]
    fn a_token_for_another_transfer_is_rejected() {
        let mut claims = claims();
        claims["sub"] = json!(Uuid::from_u128(99).to_string());

        assert!(matches!(verify(&claims), Err(AuthError::WrongTransfer)));
    }

    #[test]
    fn a_token_for_another_sender_device_is_rejected() {
        let mut claims = claims();
        claims["sender_device_id"] = json!(Uuid::from_u128(99).to_string());

        assert!(matches!(verify(&claims), Err(AuthError::WrongSenderDevice)));
    }

    #[test]
    fn a_token_for_another_receiver_device_is_rejected() {
        let mut claims = claims();
        claims["receiver_device_id"] = json!(Uuid::from_u128(99).to_string());

        assert!(matches!(
            verify(&claims),
            Err(AuthError::WrongReceiverDevice)
        ));
    }

    #[test]
    fn a_tampered_signature_is_rejected() {
        let token = sign(&claims());
        let (body, signature) = token.rsplit_once('.').unwrap();

        let mut bytes = URL_SAFE_NO_PAD.decode(signature).unwrap();
        bytes[0] ^= 0xff;
        let tampered = format!("{body}.{}", URL_SAFE_NO_PAD.encode(bytes));

        let (transfer, sender, receiver) = ids();
        let expectations = VerifyExpectations {
            transfer_id: transfer,
            expected_sender_device_id: sender,
            my_receiver_device_id: receiver,
            expected_issuer: "https://api.vilsend.test",
            expected_purpose: DEVICE_AUTH_PURPOSE,
        };

        assert!(matches!(
            verify_sender_token(&tampered, &fixture().1, &expectations),
            Err(AuthError::SignatureInvalid)
        ));
    }

    #[test]
    fn a_non_rs256_algorithm_is_rejected() {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims()).unwrap());
        let token = format!("{header}.{payload}.");

        let (transfer, sender, receiver) = ids();
        let expectations = VerifyExpectations {
            transfer_id: transfer,
            expected_sender_device_id: sender,
            my_receiver_device_id: receiver,
            expected_issuer: "https://api.vilsend.test",
            expected_purpose: DEVICE_AUTH_PURPOSE,
        };

        assert!(matches!(
            verify_sender_token(&token, &fixture().1, &expectations),
            Err(AuthError::SignatureInvalid)
        ));
    }

    #[test]
    fn the_presentation_header_is_named_and_bearer_encoded() {
        assert_eq!(
            encode_presentation_header("abc"),
            (DEVICE_AUTH_HEADER.to_owned(), "Bearer abc".to_owned())
        );
        assert_eq!(presented_bearer("Bearer abc"), Some("abc"));
        assert_eq!(presented_bearer("Basic abc"), None);
    }
}
