//! Signatures that prove who made a release.

use std::fmt;
use std::str::FromStr;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};
use serde::{Deserialize, Serialize};

use crate::{ReleaseError, ReleaseManifest};

const PUBLIC_KEY_LEN: usize = 32;
const KEY_ID_LEN: usize = 8;

/// Private Ed25519 key that signs releases. Whoever has it can replace the application on every
/// computer, so it belongs on the release server and nowhere else.
pub struct SigningKey {
    pair: Ed25519KeyPair,
}

impl SigningKey {
    /// Creates a new private key and returns it as text for [`Self::from_base64`].
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::InvalidKey`] if the system has no random numbers.
    pub fn generate() -> Result<String, ReleaseError> {
        let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| ReleaseError::InvalidKey("signing"))?;
        Ok(BASE64.encode(document))
    }

    /// Reads a private key in PKCS#8 format, written as Base64. Spaces and line breaks are fine.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::InvalidKey`] if the text is something else.
    pub fn from_base64(text: &str) -> Result<Self, ReleaseError> {
        let text: String = text.split_whitespace().collect();
        let document = BASE64.decode(text).ok();
        document
            .and_then(|document| Ed25519KeyPair::from_pkcs8(&document).ok())
            .map(|pair| Self { pair })
            .ok_or(ReleaseError::InvalidKey("signing"))
    }

    /// Returns the public key that applications need to check signatures of this key.
    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        let mut bytes = [0; PUBLIC_KEY_LEN];
        bytes.copy_from_slice(self.pair.public_key().as_ref());
        PublicKey(bytes)
    }

    /// Signs a manifest.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest is not valid, see [`ReleaseManifest::validate`].
    pub fn sign(&self, manifest: &ReleaseManifest) -> Result<SignedManifest, ReleaseError> {
        manifest.validate()?;
        let manifest_json = serde_json::to_string(manifest)?;
        let signature = self.pair.sign(manifest_json.as_bytes());
        Ok(SignedManifest {
            manifest_json,
            signature_hex: hex::encode(signature),
            key_id: Some(self.public_key().id()),
        })
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Only the public half, because this may end up in a log.
        formatter
            .debug_struct("SigningKey")
            .field("public_key", &self.public_key())
            .finish_non_exhaustive()
    }
}

/// Public key that belongs to a [`SigningKey`]. Applications contain the ones they trust.
///
/// The text form is 64 hexadecimal digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicKey([u8; PUBLIC_KEY_LEN]);

impl PublicKey {
    /// Returns a short name for the key: its first 16 hexadecimal digits.
    #[must_use]
    pub fn id(&self) -> String {
        hex::encode(&self.0[..KEY_ID_LEN])
    }
}

impl FromStr for PublicKey {
    type Err = ReleaseError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut bytes = [0; PUBLIC_KEY_LEN];
        hex::decode_to_slice(text.trim(), &mut bytes)
            .map_err(|_| ReleaseError::InvalidKey("public"))?;
        // Zero and one look like a placeholder that somebody forgot to replace. Both are valid
        // keys, but everybody can sign for them without knowing any secret.
        if bytes[0] <= 1 && bytes[1..].iter().all(|&byte| byte == 0) {
            return Err(ReleaseError::InvalidKey("public"));
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "PublicKey({self})")
    }
}

/// A [`ReleaseManifest`] with its signature, as it is sent and stored.
///
/// The manifest stays text because the signature covers exactly these bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedManifest {
    /// The manifest as JSON.
    pub manifest_json: String,
    /// Ed25519 signature of [`Self::manifest_json`] in hexadecimal digits.
    pub signature_hex: String,
    /// Which key was used, see [`PublicKey::id`]. Only a hint for people, because it is not
    /// signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
}

impl SignedManifest {
    /// Returns the manifest if one of the `trusted` keys signed it for this application.
    ///
    /// One server may sign the releases of several applications with the same key, so the
    /// signature alone does not tell that a release is meant for this one.
    ///
    /// # Errors
    ///
    /// Returns [`ReleaseError::InvalidSignature`], [`ReleaseError::WrongApp`], or why the
    /// manifest cannot be read.
    pub fn verify(
        &self,
        app_id: &str,
        trusted: &[PublicKey],
    ) -> Result<ReleaseManifest, ReleaseError> {
        let signature =
            hex::decode(&self.signature_hex).map_err(|_| ReleaseError::InvalidSignature)?;
        let is_signed = trusted.iter().any(|key| {
            UnparsedPublicKey::new(&ED25519, key.0)
                .verify(self.manifest_json.as_bytes(), &signature)
                .is_ok()
        });
        // Nobody knows who wrote the text before this, so nothing reads it.
        if !is_signed {
            return Err(ReleaseError::InvalidSignature);
        }
        let manifest = ReleaseManifest::from_json(&self.manifest_json)?;
        if manifest.app_id != app_id {
            return Err(ReleaseError::WrongApp(manifest.app_id));
        }
        Ok(manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> SigningKey {
        SigningKey::from_base64(&SigningKey::generate().expect("generate")).expect("read")
    }

    fn manifest() -> ReleaseManifest {
        ReleaseManifest::new("sample-app", "1.2.0", "2026-01-31T12:00:00Z")
    }

    #[test]
    fn only_untouched_manifests_from_a_trusted_key_are_accepted() {
        let (key, other_key) = (key(), key());
        let signed = key.sign(&manifest()).expect("sign");
        let trusted = [other_key.public_key(), key.public_key()];
        assert_eq!(signed.verify("sample-app", &trusted).unwrap(), manifest());

        let is_refused = |signed: &SignedManifest, trusted: &[PublicKey]| {
            matches!(
                signed.verify("sample-app", trusted),
                Err(ReleaseError::InvalidSignature)
            )
        };
        assert!(is_refused(&signed, &[other_key.public_key()]));
        assert!(is_refused(&signed, &[]));
        let mut changed = signed.clone();
        changed.manifest_json = changed.manifest_json.replace("1.2.0", "6.6.6");
        assert!(is_refused(&changed, &trusted));
        for signature in ["", "zz", &signed.signature_hex[2..]] {
            let mut changed = signed.clone();
            signature.clone_into(&mut changed.signature_hex);
            assert!(is_refused(&changed, &trusted), "{signature}");
        }
    }

    #[test]
    fn a_signature_counts_for_one_application_only() {
        let key = key();
        let signed = key.sign(&manifest()).expect("sign");
        let error = signed.verify("other-app", &[key.public_key()]).unwrap_err();
        assert!(matches!(error, ReleaseError::WrongApp(app) if app == "sample-app"));
    }

    #[test]
    fn invalid_manifests_are_not_signed() {
        let manifest = ReleaseManifest::new("sample-app", "", "2026-01-31T12:00:00Z");
        assert!(key().sign(&manifest).is_err());
    }

    /// Checks the format with nothing but the signature library, so that other programs can use
    /// it as well.
    #[test]
    fn the_signature_is_plain_ed25519_over_the_text() {
        let document = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).expect("generate");
        let pair = Ed25519KeyPair::from_pkcs8(document.as_ref()).expect("pair");
        let public_hex = hex::encode(pair.public_key());

        let text = BASE64.encode(&document);
        let (first, second) = text.split_at(40);
        let key = SigningKey::from_base64(&format!("{first}\r\n{second}\n")).expect("read");
        assert_eq!(key.public_key().to_string(), public_hex);
        assert_eq!(public_hex.parse::<PublicKey>().unwrap(), key.public_key());

        let signed = key.sign(&manifest()).expect("sign");
        let signature = pair.sign(signed.manifest_json.as_bytes());
        assert_eq!(signed.signature_hex, hex::encode(signature));

        // An envelope from elsewhere: other spacing, no key id.
        let manifest_json = serde_json::to_string_pretty(&manifest()).unwrap();
        let signature_hex = hex::encode(pair.sign(manifest_json.as_bytes())).to_uppercase();
        let envelope = serde_json::json!({
            "manifest_json": manifest_json, "signature_hex": signature_hex
        });
        let envelope: SignedManifest = serde_json::from_value(envelope).expect("envelope");
        assert!(envelope.verify("sample-app", &[key.public_key()]).is_ok());
    }

    #[test]
    fn placeholders_are_not_accepted_as_keys() {
        // A signature that nobody needed a secret for.
        let mut signature = [0; 64];
        signature[0] = 1;
        for first in [0, 1] {
            let mut key = [0; PUBLIC_KEY_LEN];
            key[0] = first;
            let is_valid = |message: u8| {
                let key = UnparsedPublicKey::new(&ED25519, key);
                key.verify(&[message], &signature).is_ok()
            };
            assert!((0..100).any(is_valid), "{first}");
            assert!(hex::encode(key).parse::<PublicKey>().is_err(), "{first}");
        }
    }

    #[test]
    fn keys_do_not_show_their_secret() {
        let secret = SigningKey::generate().expect("generate");
        let key = SigningKey::from_base64(&secret).expect("read");
        let seed = &BASE64.decode(&secret).unwrap()[16..48];
        let shown = format!("{key:?}");
        assert!(shown.contains(&key.public_key().to_string()), "{shown}");
        assert!(!shown.contains(&hex::encode(seed)), "{shown}");

        let error = SigningKey::from_base64(&secret[4..]).unwrap_err();
        assert!(!error.to_string().contains(&secret[4..12]), "{error}");
        for text in ["", "abc", &"0".repeat(62), &"g".repeat(64)] {
            assert!(text.parse::<PublicKey>().is_err(), "{text}");
        }
    }
}
