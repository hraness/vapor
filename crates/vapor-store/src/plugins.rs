//! Ed25519 `.vpkg` bundle signature verification and capability permission-diff approval checker.

use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use vapor_proto::PluginPermissions;

/// Newly requested capability scopes requiring explicit user approval on plugin install or upgrade.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PermissionDiff {
    pub added_storage: bool,
    pub added_facets_read: Vec<String>,
    pub added_facets_write: Vec<String>,
    pub added_ml: Vec<String>,
    pub added_network: Vec<String>,
    pub added_ui_slots: Vec<String>,
}

impl PermissionDiff {
    /// Returns `true` when any new capability scope is requested beyond `previous`.
    #[must_use]
    pub fn requires_approval(&self) -> bool {
        self.added_storage
            || !self.added_facets_read.is_empty()
            || !self.added_facets_write.is_empty()
            || !self.added_ml.is_empty()
            || !self.added_network.is_empty()
            || !self.added_ui_slots.is_empty()
    }
}

/// Computes newly requested scopes in `requested` relative to `approved` (`None` on fresh install).
#[must_use]
pub fn diff_plugin_permissions(
    approved: Option<&PluginPermissions>,
    requested: &PluginPermissions,
) -> PermissionDiff {
    let empty = PluginPermissions::default();
    let prev = approved.unwrap_or(&empty);

    let diff_list = |old: &[String], new: &[String]| -> Vec<String> {
        let mut added: Vec<String> = new
            .iter()
            .filter(|item| !old.iter().any(|o| o == *item || o == "*"))
            .cloned()
            .collect();
        added.sort();
        added.dedup();
        added
    };

    PermissionDiff {
        added_storage: requested.storage && !prev.storage,
        added_facets_read: diff_list(&prev.facets_read, &requested.facets_read),
        added_facets_write: diff_list(&prev.facets_write, &requested.facets_write),
        added_ml: diff_list(&prev.ml, &requested.ml),
        added_network: diff_list(&prev.network, &requested.network),
        added_ui_slots: diff_list(&prev.ui_slots, &requested.ui_slots),
    }
}

/// Generates a new Ed25519 keypair returning `(pkcs8_bytes, public_key_hex)`.
pub fn generate_ed25519_keypair() -> Result<(Vec<u8>, String), String> {
    let rng = SystemRandom::new();
    let doc = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| "failed generating Ed25519 PKCS#8 keypair".to_string())?;
    let pair = Ed25519KeyPair::from_pkcs8(doc.as_ref())
        .map_err(|_| "failed parsing generated Ed25519 keypair".to_string())?;
    Ok((
        doc.as_ref().to_vec(),
        hex_encode(pair.public_key().as_ref()),
    ))
}

pub fn publisher_from_key(private_key: &[u8]) -> Result<String, String> {
    Ed25519KeyPair::from_pkcs8(private_key)
        .map(|key| hex_encode(key.public_key().as_ref()))
        .map_err(|_| "invalid local plugin author key".into())
}

/// The signed identity of an ejected built-in is owned by its editing device.
pub fn personal_lens_parent(id: &str) -> Option<(&str, &'static str)> {
    let (publisher, name) = id.strip_prefix("local/")?.split_once('-')?;
    if publisher.len() != 64
        || !publisher
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    match name {
        "bonsai-namer" => Some((publisher, "@vapor/bonsai-namer")),
        "forum" => Some((publisher, "@vapor/forum")),
        _ => None,
    }
}

/// Signs canonical plugin bundle bytes (`plugin_id\0version\0payload`) using an Ed25519 PKCS#8 key.
pub fn sign_plugin_bundle(
    pkcs8_key: &[u8],
    plugin_id: &str,
    version: &str,
    payload: &[u8],
    permissions: &PluginPermissions,
) -> Result<String, String> {
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8_key)
        .map_err(|_| "invalid Ed25519 PKCS#8 key".to_string())?;
    let msg = canonical_signing_message(plugin_id, version, payload, permissions)?;
    let sig = pair.sign(&msg);
    Ok(hex_encode(sig.as_ref()))
}

/// Verifies an Ed25519 signature (`64-byte` hex) against a `32-byte` hex public key.
pub fn verify_plugin_bundle_ed25519(
    pubkey_hex: &str,
    signature_hex: &str,
    plugin_id: &str,
    version: &str,
    payload: &[u8],
    permissions: &PluginPermissions,
) -> Result<(), String> {
    let pubkey_bytes = hex_decode(pubkey_hex)?;
    if pubkey_bytes.len() != 32 {
        return Err(format!(
            "Ed25519 public key must be 32 bytes, got {}",
            pubkey_bytes.len()
        ));
    }
    let sig_bytes = hex_decode(signature_hex)?;
    if sig_bytes.len() != 64 {
        return Err(format!(
            "Ed25519 signature must be 64 bytes, got {}",
            sig_bytes.len()
        ));
    }
    let msg = canonical_signing_message(plugin_id, version, payload, permissions)?;
    let verifier = UnparsedPublicKey::new(&ED25519, &pubkey_bytes);
    verifier
        .verify(&msg, &sig_bytes)
        .map_err(|_| "Ed25519 plugin signature verification failed".to_string())
}

fn canonical_signing_message(
    id: &str,
    version: &str,
    payload: &[u8],
    permissions: &PluginPermissions,
) -> Result<Vec<u8>, String> {
    let source = std::str::from_utf8(payload).map_err(|e| e.to_string())?;
    serde_json::to_vec(&("vapor-vpkg-v1", id, version, permissions, source))
        .map_err(|e| e.to_string())
}

pub const FIRST_PARTY_PUBLISHER: &str = include_str!("../../../registry/publisher.pub");

#[derive(Serialize, Deserialize, Debug)]
pub struct RegistryPreview {
    pub id: String,
    pub version: String,
    pub sha256: String,
    pub publisher: String,
    pub requested_permissions: PluginPermissions,
    pub added_permissions: PermissionDiff,
    pub approval_token: String,
}

/// Registered plugin row persisted in `_vapor_plugins`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredPluginRecord {
    pub plugin_id: String,
    pub version: String,
    pub signer_pubkey_hex: String,
    pub signature_hex: String,
    pub permissions: PluginPermissions,
    pub approved_permissions: PluginPermissions,
    pub source_ts: Option<String>,
    pub enabled: bool,
    pub installed_at_secs: u64,
}

#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub fn hex_decode(raw: &str) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    if !trimmed.len().is_multiple_of(2) {
        return Err("hex string must have even length".to_string());
    }
    let mut out = Vec::with_capacity(trimmed.len() / 2);
    let bytes = trimmed.as_bytes();
    for chunk in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(chunk[0]).ok_or_else(|| "invalid hex digit".to_string())?;
        let lo = hex_nibble(chunk[1]).ok_or_else(|| "invalid hex digit".to_string())?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
