//! Minimal, auditable WebAuthn (passkey) verification for approval gates.
//!
//! Scope: register a passkey, then verify assertions with it. That is all
//! an approval gate needs, and keeping it small keeps it reviewable:
//!
//! - **Registration** checks the client data (type, challenge, origin),
//!   the RP ID hash, the user-present and user-verified flags, and
//!   extracts the credential id and its COSE public key. The attestation
//!   *statement* is not verified (we request `attestation: "none"`): we
//!   only need to bind a key to this install, not to prove which
//!   authenticator model made it.
//! - **Assertion** checks the client data, RP ID hash, UP + UV flags, the
//!   signature over `authenticatorData || SHA-256(clientDataJSON)`, and the
//!   signature counter (a counter that goes backwards means a cloned key).
//!
//! Algorithms: ES256 (P-256, COSE -7) and EdDSA (Ed25519, COSE -8): the
//! two every platform and roaming authenticator supports. Pure Rust.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64URL;
use ciborium::value::Value as Cbor;
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// COSE algorithm ids we accept, in preference order (sent to browsers).
pub const COSE_ES256: i64 = -7;
pub const COSE_EDDSA: i64 = -8;

const FLAG_UP: u8 = 0x01;
const FLAG_UV: u8 = 0x04;
const FLAG_AT: u8 = 0x40;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WebAuthnError {
    #[error("malformed {0}")]
    Malformed(&'static str),
    #[error("client data type is {0:?}, expected {1:?}")]
    WrongType(String, &'static str),
    #[error("challenge does not match")]
    ChallengeMismatch,
    #[error("origin {0:?} is not allowed")]
    OriginNotAllowed(String),
    #[error("credential is for a different site (RP ID hash mismatch)")]
    RpIdMismatch,
    #[error("user presence was not confirmed")]
    UserNotPresent,
    #[error("user verification (PIN or biometric) was not performed")]
    UserNotVerified,
    #[error("unsupported key algorithm {0}")]
    UnsupportedAlgorithm(i64),
    #[error("signature is invalid")]
    BadSignature,
    #[error("signature counter went backwards ({stored} -> {got}); the passkey may be cloned")]
    CounterRegressed { stored: u32, got: u32 },
}

/// A freshly registered credential, ready to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCredential {
    pub credential_id: Vec<u8>,
    /// The COSE_Key bytes exactly as the authenticator sent them.
    pub cose_key: Vec<u8>,
    pub algorithm: i64,
    pub sign_count: u32,
}

/// What the server knows about one registered passkey.
#[derive(Debug, Clone)]
pub struct StoredCredential<'a> {
    pub cose_key: &'a [u8],
    pub sign_count: u32,
}

#[derive(Deserialize)]
struct ClientData {
    #[serde(rename = "type")]
    kind: String,
    challenge: String,
    origin: String,
    #[serde(rename = "crossOrigin", default)]
    cross_origin: bool,
}

fn check_client_data(
    client_data_json: &[u8],
    expected_type: &'static str,
    challenge: &[u8],
    origin_allowed: &dyn Fn(&str) -> bool,
) -> Result<(), WebAuthnError> {
    let cd: ClientData = serde_json::from_slice(client_data_json)
        .map_err(|_| WebAuthnError::Malformed("clientDataJSON"))?;
    if cd.kind != expected_type {
        return Err(WebAuthnError::WrongType(cd.kind, expected_type));
    }
    let got = B64URL
        .decode(cd.challenge.trim_end_matches('='))
        .map_err(|_| WebAuthnError::Malformed("challenge"))?;
    // Constant-time compare: the challenge is a secret until used.
    if got.len() != challenge.len()
        || got
            .iter()
            .zip(challenge)
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            != 0
    {
        return Err(WebAuthnError::ChallengeMismatch);
    }
    if cd.cross_origin || !origin_allowed(&cd.origin) {
        return Err(WebAuthnError::OriginNotAllowed(cd.origin));
    }
    Ok(())
}

struct AuthData<'a> {
    rp_id_hash: &'a [u8],
    flags: u8,
    sign_count: u32,
    /// Present only when the AT flag is set (registration).
    attested: Option<(Vec<u8>, Vec<u8>)>,
}

fn parse_auth_data(data: &[u8]) -> Result<AuthData<'_>, WebAuthnError> {
    if data.len() < 37 {
        return Err(WebAuthnError::Malformed("authenticatorData"));
    }
    let flags = data[32];
    let sign_count = u32::from_be_bytes(data[33..37].try_into().expect("4 bytes"));
    let mut attested = None;
    if flags & FLAG_AT != 0 {
        // aaguid(16) | credIdLen(2) | credId | COSE_Key (CBOR) | [extensions]
        let rest = &data[37..];
        if rest.len() < 18 {
            return Err(WebAuthnError::Malformed("attestedCredentialData"));
        }
        let id_len = u16::from_be_bytes([rest[16], rest[17]]) as usize;
        let id_end = 18 + id_len;
        if rest.len() < id_end || id_len == 0 {
            return Err(WebAuthnError::Malformed("credentialId"));
        }
        let cred_id = rest[18..id_end].to_vec();
        // Decode exactly one CBOR item to find where the key ends.
        let mut cursor = std::io::Cursor::new(&rest[id_end..]);
        let _key: Cbor = ciborium::de::from_reader(&mut cursor)
            .map_err(|_| WebAuthnError::Malformed("COSE key"))?;
        let key_len = cursor.position() as usize;
        attested = Some((cred_id, rest[id_end..id_end + key_len].to_vec()));
    }
    Ok(AuthData {
        rp_id_hash: &data[..32],
        flags,
        sign_count,
        attested,
    })
}

fn check_flags_and_rp(auth: &AuthData<'_>, rp_id: &str) -> Result<(), WebAuthnError> {
    if auth.rp_id_hash != Sha256::digest(rp_id.as_bytes()).as_slice() {
        return Err(WebAuthnError::RpIdMismatch);
    }
    if auth.flags & FLAG_UP == 0 {
        return Err(WebAuthnError::UserNotPresent);
    }
    if auth.flags & FLAG_UV == 0 {
        return Err(WebAuthnError::UserNotVerified);
    }
    Ok(())
}

fn cbor_map_get(map: &[(Cbor, Cbor)], key: i64) -> Option<&Cbor> {
    map.iter()
        .find(|(k, _)| matches!(k, Cbor::Integer(i) if i128::from(*i) == i128::from(key)))
        .map(|(_, v)| v)
}

fn cbor_int(v: Option<&Cbor>) -> Option<i64> {
    match v {
        Some(Cbor::Integer(i)) => i64::try_from(i128::from(*i)).ok(),
        _ => None,
    }
}

fn cbor_bytes(v: Option<&Cbor>) -> Option<&[u8]> {
    match v {
        Some(Cbor::Bytes(b)) => Some(b),
        _ => None,
    }
}

/// The COSE algorithm of a stored key (and a check that we can use it).
pub fn cose_algorithm(cose_key: &[u8]) -> Result<i64, WebAuthnError> {
    let key: Cbor =
        ciborium::de::from_reader(cose_key).map_err(|_| WebAuthnError::Malformed("COSE key"))?;
    let Cbor::Map(map) = key else {
        return Err(WebAuthnError::Malformed("COSE key"));
    };
    let alg = cbor_int(cbor_map_get(&map, 3)).ok_or(WebAuthnError::Malformed("COSE alg"))?;
    match alg {
        COSE_ES256 | COSE_EDDSA => Ok(alg),
        other => Err(WebAuthnError::UnsupportedAlgorithm(other)),
    }
}

fn verify_signature(
    cose_key: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), WebAuthnError> {
    let key: Cbor =
        ciborium::de::from_reader(cose_key).map_err(|_| WebAuthnError::Malformed("COSE key"))?;
    let Cbor::Map(map) = key else {
        return Err(WebAuthnError::Malformed("COSE key"));
    };
    let kty = cbor_int(cbor_map_get(&map, 1));
    let alg = cbor_int(cbor_map_get(&map, 3)).ok_or(WebAuthnError::Malformed("COSE alg"))?;
    let crv = cbor_int(cbor_map_get(&map, -1));
    let x = cbor_bytes(cbor_map_get(&map, -2)).ok_or(WebAuthnError::Malformed("COSE x"))?;
    match (alg, kty, crv) {
        (COSE_ES256, Some(2), Some(1)) => {
            use p256::ecdsa::signature::Verifier;
            let y = cbor_bytes(cbor_map_get(&map, -3)).ok_or(WebAuthnError::Malformed("COSE y"))?;
            if x.len() != 32 || y.len() != 32 {
                return Err(WebAuthnError::Malformed("P-256 point"));
            }
            let mut point = Vec::with_capacity(65);
            point.push(0x04);
            point.extend_from_slice(x);
            point.extend_from_slice(y);
            let vk = p256::ecdsa::VerifyingKey::from_sec1_bytes(&point)
                .map_err(|_| WebAuthnError::Malformed("P-256 point"))?;
            let sig = p256::ecdsa::Signature::from_der(signature)
                .map_err(|_| WebAuthnError::BadSignature)?;
            vk.verify(message, &sig)
                .map_err(|_| WebAuthnError::BadSignature)
        }
        (COSE_EDDSA, Some(1), Some(6)) => {
            let key: [u8; 32] = x
                .try_into()
                .map_err(|_| WebAuthnError::Malformed("Ed25519 key"))?;
            let vk = ed25519_dalek::VerifyingKey::from_bytes(&key)
                .map_err(|_| WebAuthnError::Malformed("Ed25519 key"))?;
            let sig: [u8; 64] = signature
                .try_into()
                .map_err(|_| WebAuthnError::BadSignature)?;
            vk.verify_strict(message, &ed25519_dalek::Signature::from_bytes(&sig))
                .map_err(|_| WebAuthnError::BadSignature)
        }
        (other, _, _) => Err(WebAuthnError::UnsupportedAlgorithm(other)),
    }
}

/// Verify `navigator.credentials.create()` output for `challenge`.
pub fn verify_registration(
    rp_id: &str,
    origin_allowed: &dyn Fn(&str) -> bool,
    challenge: &[u8],
    client_data_json: &[u8],
    attestation_object: &[u8],
) -> Result<NewCredential, WebAuthnError> {
    check_client_data(
        client_data_json,
        "webauthn.create",
        challenge,
        origin_allowed,
    )?;
    let att: Cbor = ciborium::de::from_reader(attestation_object)
        .map_err(|_| WebAuthnError::Malformed("attestationObject"))?;
    let Cbor::Map(entries) = att else {
        return Err(WebAuthnError::Malformed("attestationObject"));
    };
    let auth_data = entries
        .iter()
        .find(|(k, _)| matches!(k, Cbor::Text(t) if t == "authData"))
        .and_then(|(_, v)| match v {
            Cbor::Bytes(b) => Some(b.as_slice()),
            _ => None,
        })
        .ok_or(WebAuthnError::Malformed("authData"))?;
    let auth = parse_auth_data(auth_data)?;
    check_flags_and_rp(&auth, rp_id)?;
    let (credential_id, cose_key) = auth
        .attested
        .ok_or(WebAuthnError::Malformed("attestedCredentialData"))?;
    let algorithm = cose_algorithm(&cose_key)?;
    Ok(NewCredential {
        credential_id,
        cose_key,
        algorithm,
        sign_count: auth.sign_count,
    })
}

/// Verify `navigator.credentials.get()` output for `challenge` against a
/// stored credential. Returns the new signature counter to store.
pub fn verify_assertion(
    rp_id: &str,
    origin_allowed: &dyn Fn(&str) -> bool,
    challenge: &[u8],
    stored: &StoredCredential<'_>,
    client_data_json: &[u8],
    authenticator_data: &[u8],
    signature: &[u8],
) -> Result<u32, WebAuthnError> {
    check_client_data(client_data_json, "webauthn.get", challenge, origin_allowed)?;
    let auth = parse_auth_data(authenticator_data)?;
    check_flags_and_rp(&auth, rp_id)?;
    let mut message = authenticator_data.to_vec();
    message.extend_from_slice(&Sha256::digest(client_data_json));
    verify_signature(stored.cose_key, &message, signature)?;
    // Counters are optional (many platform passkeys always send 0). When
    // either side is non-zero the new value must strictly increase.
    if (auth.sign_count != 0 || stored.sign_count != 0) && auth.sign_count <= stored.sign_count {
        return Err(WebAuthnError::CounterRegressed {
            stored: stored.sign_count,
            got: auth.sign_count,
        });
    }
    Ok(auth.sign_count)
}

#[cfg(test)]
pub(crate) mod testkit {
    //! A software authenticator for tests: produces exactly what a browser
    //! hands the server, so the verifier is exercised end to end.
    use super::*;
    use p256::ecdsa::{SigningKey, signature::Signer};

    pub struct SoftKey {
        pub signing: SigningKey,
        pub credential_id: Vec<u8>,
        pub counter: u32,
    }

    impl SoftKey {
        pub fn new(seed: u8) -> Self {
            let signing = SigningKey::from_slice(&[seed.max(1); 32]).expect("valid scalar");
            Self {
                signing,
                credential_id: vec![seed; 16],
                counter: 0,
            }
        }

        pub fn cose_key(&self) -> Vec<u8> {
            let point = self.signing.verifying_key().to_sec1_point(false);
            let key = Cbor::Map(vec![
                (Cbor::Integer(1.into()), Cbor::Integer(2.into())),
                (Cbor::Integer(3.into()), Cbor::Integer((-7).into())),
                (Cbor::Integer((-1).into()), Cbor::Integer(1.into())),
                (
                    Cbor::Integer((-2).into()),
                    Cbor::Bytes(point.x().unwrap().to_vec()),
                ),
                (
                    Cbor::Integer((-3).into()),
                    Cbor::Bytes(point.y().unwrap().to_vec()),
                ),
            ]);
            let mut out = Vec::new();
            ciborium::ser::into_writer(&key, &mut out).unwrap();
            out
        }

        pub fn client_data(kind: &str, challenge: &[u8], origin: &str) -> Vec<u8> {
            serde_json::to_vec(&serde_json::json!({
                "type": kind,
                "challenge": B64URL.encode(challenge),
                "origin": origin,
                "crossOrigin": false,
            }))
            .unwrap()
        }

        fn auth_data(&self, rp_id: &str, flags: u8, attested: bool) -> Vec<u8> {
            let mut d = Sha256::digest(rp_id.as_bytes()).to_vec();
            d.push(flags | if attested { FLAG_AT } else { 0 });
            d.extend_from_slice(&self.counter.to_be_bytes());
            if attested {
                d.extend_from_slice(&[0u8; 16]);
                d.extend_from_slice(&(self.credential_id.len() as u16).to_be_bytes());
                d.extend_from_slice(&self.credential_id);
                d.extend_from_slice(&self.cose_key());
            }
            d
        }

        /// `(clientDataJSON, attestationObject)` for registration.
        pub fn register(
            &self,
            rp_id: &str,
            origin: &str,
            challenge: &[u8],
            flags: u8,
        ) -> (Vec<u8>, Vec<u8>) {
            let att = Cbor::Map(vec![
                (Cbor::Text("fmt".into()), Cbor::Text("none".into())),
                (Cbor::Text("attStmt".into()), Cbor::Map(vec![])),
                (
                    Cbor::Text("authData".into()),
                    Cbor::Bytes(self.auth_data(rp_id, flags, true)),
                ),
            ]);
            let mut att_bytes = Vec::new();
            ciborium::ser::into_writer(&att, &mut att_bytes).unwrap();
            (
                Self::client_data("webauthn.create", challenge, origin),
                att_bytes,
            )
        }

        /// `(clientDataJSON, authenticatorData, signature)` for an assertion.
        pub fn assert(
            &mut self,
            rp_id: &str,
            origin: &str,
            challenge: &[u8],
            flags: u8,
        ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
            self.counter += 1;
            let cd = Self::client_data("webauthn.get", challenge, origin);
            let ad = self.auth_data(rp_id, flags, false);
            let mut msg = ad.clone();
            msg.extend_from_slice(&Sha256::digest(&cd));
            let sig: p256::ecdsa::Signature = self.signing.sign(&msg);
            (cd, ad, sig.to_der().as_bytes().to_vec())
        }
    }

    pub const UP_UV: u8 = FLAG_UP | FLAG_UV;
}

#[cfg(test)]
mod tests {
    use super::testkit::{SoftKey, UP_UV};
    use super::*;

    const RP: &str = "localhost";
    const ORIGIN: &str = "http://localhost:7480";

    fn allow(o: &str) -> bool {
        o == ORIGIN
    }

    fn registered(key: &SoftKey) -> NewCredential {
        let (cd, att) = key.register(RP, ORIGIN, b"reg-challenge-123", UP_UV);
        verify_registration(RP, &allow, b"reg-challenge-123", &cd, &att).unwrap()
    }

    #[test]
    fn registration_extracts_the_credential() {
        let key = SoftKey::new(7);
        let cred = registered(&key);
        assert_eq!(cred.credential_id, key.credential_id);
        assert_eq!(cred.algorithm, COSE_ES256);
        assert_eq!(cred.cose_key, key.cose_key());
    }

    #[test]
    fn registration_rejects_wrong_challenge_origin_rp_and_flags() {
        let key = SoftKey::new(7);
        let (cd, att) = key.register(RP, ORIGIN, b"right", UP_UV);
        assert_eq!(
            verify_registration(RP, &allow, b"wrong", &cd, &att),
            Err(WebAuthnError::ChallengeMismatch)
        );
        let (cd, att) = key.register(RP, "http://evil.test", b"c", UP_UV);
        assert!(matches!(
            verify_registration(RP, &allow, b"c", &cd, &att),
            Err(WebAuthnError::OriginNotAllowed(_))
        ));
        let (cd, att) = key.register("evil.test", ORIGIN, b"c", UP_UV);
        assert_eq!(
            verify_registration(RP, &allow, b"c", &cd, &att),
            Err(WebAuthnError::RpIdMismatch)
        );
        let (cd, att) = key.register(RP, ORIGIN, b"c", FLAG_UP);
        assert_eq!(
            verify_registration(RP, &allow, b"c", &cd, &att),
            Err(WebAuthnError::UserNotVerified)
        );
        let (cd, att) = key.register(RP, ORIGIN, b"c", FLAG_UV);
        assert_eq!(
            verify_registration(RP, &allow, b"c", &cd, &att),
            Err(WebAuthnError::UserNotPresent)
        );
    }

    #[test]
    fn assertion_verifies_and_advances_the_counter() {
        let mut key = SoftKey::new(9);
        let cred = registered(&key);
        let stored = StoredCredential {
            cose_key: &cred.cose_key,
            sign_count: cred.sign_count,
        };
        let (cd, ad, sig) = key.assert(RP, ORIGIN, b"approve-job-42", UP_UV);
        assert_eq!(
            verify_assertion(RP, &allow, b"approve-job-42", &stored, &cd, &ad, &sig),
            Ok(1)
        );
    }

    #[test]
    fn assertion_rejects_forgery_replay_and_other_keys() {
        let mut key = SoftKey::new(9);
        let cred = registered(&key);
        let stored = StoredCredential {
            cose_key: &cred.cose_key,
            sign_count: 0,
        };
        let (cd, ad, mut sig) = key.assert(RP, ORIGIN, b"c1", UP_UV);
        // Signed for a different challenge: a replayed approval.
        assert_eq!(
            verify_assertion(RP, &allow, b"c2", &stored, &cd, &ad, &sig),
            Err(WebAuthnError::ChallengeMismatch)
        );
        // Tampered signature.
        let last = sig.len() - 1;
        sig[last] ^= 0xff;
        assert_eq!(
            verify_assertion(RP, &allow, b"c1", &stored, &cd, &ad, &sig),
            Err(WebAuthnError::BadSignature)
        );
        // A different key signing for the same challenge.
        let mut other = SoftKey::new(3);
        let (cd, ad, sig) = other.assert(RP, ORIGIN, b"c1", UP_UV);
        assert_eq!(
            verify_assertion(RP, &allow, b"c1", &stored, &cd, &ad, &sig),
            Err(WebAuthnError::BadSignature)
        );
        // Wrong ceremony type: a registration response can't approve.
        let (cd, att) = key.register(RP, ORIGIN, b"c1", UP_UV);
        let _ = att;
        let (_, ad, sig) = key.assert(RP, ORIGIN, b"c1", UP_UV);
        assert!(matches!(
            verify_assertion(RP, &allow, b"c1", &stored, &cd, &ad, &sig),
            Err(WebAuthnError::WrongType(..))
        ));
    }

    #[test]
    fn assertion_requires_presence_and_verification() {
        let mut key = SoftKey::new(5);
        let cred = registered(&key);
        let stored = StoredCredential {
            cose_key: &cred.cose_key,
            sign_count: 0,
        };
        let (cd, ad, sig) = key.assert(RP, ORIGIN, b"c", FLAG_UP);
        assert_eq!(
            verify_assertion(RP, &allow, b"c", &stored, &cd, &ad, &sig),
            Err(WebAuthnError::UserNotVerified)
        );
    }

    #[test]
    fn counter_regression_is_rejected() {
        let mut key = SoftKey::new(4);
        let cred = registered(&key);
        let stored = StoredCredential {
            cose_key: &cred.cose_key,
            sign_count: 10,
        };
        let (cd, ad, sig) = key.assert(RP, ORIGIN, b"c", UP_UV);
        assert_eq!(
            verify_assertion(RP, &allow, b"c", &stored, &cd, &ad, &sig),
            Err(WebAuthnError::CounterRegressed { stored: 10, got: 1 })
        );
    }

    #[test]
    fn ed25519_assertions_verify_too() {
        use ed25519_dalek::Signer as _;
        let sk = ed25519_dalek::SigningKey::from_bytes(&[11u8; 32]);
        let cose = Cbor::Map(vec![
            (Cbor::Integer(1.into()), Cbor::Integer(1.into())),
            (Cbor::Integer(3.into()), Cbor::Integer((-8).into())),
            (Cbor::Integer((-1).into()), Cbor::Integer(6.into())),
            (
                Cbor::Integer((-2).into()),
                Cbor::Bytes(sk.verifying_key().to_bytes().to_vec()),
            ),
        ]);
        let mut cose_key = Vec::new();
        ciborium::ser::into_writer(&cose, &mut cose_key).unwrap();
        assert_eq!(cose_algorithm(&cose_key), Ok(COSE_EDDSA));
        let cd = SoftKey::client_data("webauthn.get", b"c", ORIGIN);
        let mut ad = Sha256::digest(RP.as_bytes()).to_vec();
        ad.push(UP_UV);
        ad.extend_from_slice(&0u32.to_be_bytes());
        let mut msg = ad.clone();
        msg.extend_from_slice(&Sha256::digest(&cd));
        let sig = sk.sign(&msg).to_bytes();
        let stored = StoredCredential {
            cose_key: &cose_key,
            sign_count: 0,
        };
        assert_eq!(
            verify_assertion(RP, &allow, b"c", &stored, &cd, &ad, &sig),
            Ok(0)
        );
        let mut bad = sig;
        bad[0] ^= 1;
        assert_eq!(
            verify_assertion(RP, &allow, b"c", &stored, &cd, &ad, &bad),
            Err(WebAuthnError::BadSignature)
        );
    }

    #[test]
    fn malformed_inputs_never_panic() {
        let stored = StoredCredential {
            cose_key: &[0xa0],
            sign_count: 0,
        };
        for junk in [&b""[..], b"{}", b"\x00\x01", &[0xffu8; 64]] {
            let _ = verify_registration(RP, &allow, b"c", junk, junk);
            let _ = verify_assertion(RP, &allow, b"c", &stored, junk, junk, junk);
        }
    }
}
