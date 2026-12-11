//! Note file encryption: Argon2id key derivation + AES-256-GCM.
//! Session holds the file-encryption password in memory (may differ from app unlock).

use crate::error::{AppError, AppResult};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use argon2::{Algorithm, Argon2, Params, Version};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::sync::Mutex;

pub const CRYPTO_META_FILE: &str = ".nw-crypto.json";
/// Tab/settings sentinel: workspace uses wrapped DEK (not a SHA-256 password hash).
pub const V2_TAB_SALT: &str = "v2";
pub const V2_TAB_HASH: &str = "wrapped-dek";
const MAGIC: &[u8; 3] = b"NW1";
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const SALT_LEN: usize = 16;
/// Argon2id memory in KiB (64 MiB) — wrapping the data key, not a fast SHA-256 check.
const KDF_M_KIB: u32 = 65536;
const KDF_T: u32 = 2;
const KDF_P: u32 = 1;
/// Legacy v1 files used these params to derive the file key directly.
const V1_KDF_M_KIB: u32 = 19456;
const V1_KDF_T: u32 = 2;
const MIN_PASSWORD_CHARS: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CryptoMeta {
    pub version: u32,
    /// v1: Argon2 salt for the file key. Unused once `wrappedKey` is present.
    #[serde(default)]
    pub salt: String,
    /// Legacy v1 SHA-256(verify_salt || password). Cleared on v2 migrate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_salt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_hash: Option<String>,
    /// v2: "argon2id"
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kdf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kdf_salt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kdf_m: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kdf_t: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kdf_p: Option<u32>,
    /// v2: hex(AES-GCM(KEK, DEK)) where KEK = Argon2id(password).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapped_key: Option<String>,
}

impl CryptoMeta {
    pub fn new_random() -> AppResult<Self> {
        let mut salt = [0u8; SALT_LEN];
        rand::thread_rng().fill_bytes(&mut salt);
        Ok(Self {
            version: 1,
            salt: hex::encode(salt),
            verify_salt: None,
            verify_hash: None,
            kdf: None,
            kdf_salt: None,
            kdf_m: None,
            kdf_t: None,
            kdf_p: None,
            wrapped_key: None,
        })
    }

    pub fn salt_bytes(&self) -> AppResult<Vec<u8>> {
        hex::decode(self.salt.trim())
            .map_err(|_| AppError::new("CRYPTO_ERROR", "invalid crypto salt"))
    }

    pub fn has_verify(&self) -> bool {
        matches!(
            (&self.verify_salt, &self.verify_hash),
            (Some(s), Some(h)) if !s.is_empty() && !h.is_empty()
        )
    }

    pub fn has_wrapped_key(&self) -> bool {
        self.wrapped_key
            .as_deref()
            .map(|s| !s.is_empty())
            .unwrap_or(false)
    }
}

#[derive(Default)]
pub struct CryptoSession {
    /// File-encryption password kept only for this process (may differ from app unlock).
    password: Option<String>,
    /// Argon2 is expensive; reuse the derived key until password/vault changes.
    derived_key: Option<[u8; KEY_LEN]>,
    derived_vault: Option<std::path::PathBuf>,
}

impl CryptoSession {
    pub fn set_password(&mut self, password: String) {
        self.password = Some(password);
        self.clear_derived();
    }

    pub fn clear(&mut self) {
        self.password = None;
        self.clear_derived();
    }

    pub fn clear_derived(&mut self) {
        self.derived_key = None;
        self.derived_vault = None;
    }

    pub fn has_password(&self) -> bool {
        self.password.as_ref().map(|p| !p.is_empty()).unwrap_or(false)
    }

    pub fn password(&self) -> AppResult<&str> {
        self.password
            .as_deref()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                AppError::new(
                    "LOCK_REQUIRED",
                    "请先设置并解锁笔记加密密码，才能加解密笔记",
                )
            })
    }
}

pub type SharedCryptoSession = Mutex<CryptoSession>;

pub fn require_session_password(session: &SharedCryptoSession) -> AppResult<String> {
    let guard = session
        .lock()
        .map_err(|_| AppError::new("INTERNAL", "crypto session lock poisoned"))?;
    Ok(guard.password()?.to_string())
}

pub fn ensure_workspace_password(password: &str) -> AppResult<()> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(AppError::new(
            "INVALID_ARGUMENT",
            format!("加密密码至少 {MIN_PASSWORD_CHARS} 个字符"),
        ));
    }
    Ok(())
}

pub fn derive_key(password: &str, salt: &[u8]) -> AppResult<[u8; KEY_LEN]> {
    derive_key_params(password, salt, V1_KDF_M_KIB, V1_KDF_T, KDF_P)
}

fn derive_key_params(
    password: &str,
    salt: &[u8],
    m_kib: u32,
    t: u32,
    p: u32,
) -> AppResult<[u8; KEY_LEN]> {
    let params = Params::new(m_kib, t, p, Some(KEY_LEN))
        .map_err(|e| AppError::new("CRYPTO_ERROR", format!("argon2 params: {e}")))?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut key = [0u8; KEY_LEN];
    argon2
        .hash_password_into(password.as_bytes(), salt, &mut key)
        .map_err(|e| AppError::new("CRYPTO_ERROR", format!("key derive failed: {e}")))?;
    Ok(key)
}

pub fn encrypt_bytes(key: &[u8; KEY_LEN], plaintext: &[u8]) -> AppResult<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| AppError::new("CRYPTO_ERROR", format!("cipher init: {e}")))?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rand::thread_rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext)
        .map_err(|_| AppError::new("CRYPTO_ERROR", "encrypt failed"))?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_LEN + ciphertext.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

pub fn decrypt_bytes(key: &[u8; KEY_LEN], data: &[u8]) -> AppResult<Vec<u8>> {
    if data.len() < MAGIC.len() + NONCE_LEN + 16 {
        return Err(AppError::new("CRYPTO_ERROR", "ciphertext too short"));
    }
    if &data[..MAGIC.len()] != MAGIC {
        return Err(AppError::new(
            "CRYPTO_ERROR",
            "not an encrypted Lax1024 Tools file",
        ));
    }
    let nonce_start = MAGIC.len();
    let nonce_end = nonce_start + NONCE_LEN;
    let nonce = Nonce::from_slice(&data[nonce_start..nonce_end]);
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| AppError::new("CRYPTO_ERROR", format!("cipher init: {e}")))?;
    cipher
        .decrypt(nonce, &data[nonce_end..])
        .map_err(|_| AppError::new("CRYPTO_ERROR", "decrypt failed（密码或密文不正确）"))
}

pub fn meta_path(vault: &Path) -> std::path::PathBuf {
    vault.join(CRYPTO_META_FILE)
}

pub fn load_meta(vault: &Path) -> AppResult<Option<CryptoMeta>> {
    let path = meta_path(vault);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path)?;
    let meta: CryptoMeta = serde_json::from_str(&raw)?;
    Ok(Some(meta))
}

pub fn save_meta(vault: &Path, meta: &CryptoMeta) -> AppResult<()> {
    if !vault.exists() {
        fs::create_dir_all(vault)?;
    }
    let path = meta_path(vault);
    let raw = serde_json::to_string_pretty(meta)?;
    fs::write(path, raw)?;
    Ok(())
}

/// Load existing vault meta or create a new salt file.
pub fn load_or_create_meta(vault: &Path) -> AppResult<CryptoMeta> {
    if let Some(meta) = load_meta(vault)? {
        return Ok(meta);
    }
    let meta = CryptoMeta::new_random()?;
    save_meta(vault, &meta)?;
    Ok(meta)
}

fn kek_for_meta(password: &str, meta: &CryptoMeta) -> AppResult<[u8; KEY_LEN]> {
    let salt_hex = meta
        .kdf_salt
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::new("CRYPTO_ERROR", "missing kdf salt"))?;
    let salt = hex::decode(salt_hex.trim())
        .map_err(|_| AppError::new("CRYPTO_ERROR", "invalid kdf salt"))?;
    let m = meta.kdf_m.unwrap_or(KDF_M_KIB);
    let t = meta.kdf_t.unwrap_or(KDF_T);
    let p = meta.kdf_p.unwrap_or(KDF_P);
    derive_key_params(password, &salt, m, t, p)
}

fn wrap_dek(password: &str, dek: &[u8; KEY_LEN]) -> AppResult<CryptoMeta> {
    let mut salt = [0u8; SALT_LEN];
    rand::thread_rng().fill_bytes(&mut salt);
    let kek = derive_key_params(password, &salt, KDF_M_KIB, KDF_T, KDF_P)?;
    let wrapped = encrypt_bytes(&kek, dek)?;
    Ok(CryptoMeta {
        version: 2,
        salt: String::new(),
        verify_salt: None,
        verify_hash: None,
        kdf: Some("argon2id".into()),
        kdf_salt: Some(hex::encode(salt)),
        kdf_m: Some(KDF_M_KIB),
        kdf_t: Some(KDF_T),
        kdf_p: Some(KDF_P),
        wrapped_key: Some(hex::encode(wrapped)),
    })
}

fn unwrap_dek(password: &str, meta: &CryptoMeta) -> AppResult<[u8; KEY_LEN]> {
    let wrapped_hex = meta
        .wrapped_key
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::new("CRYPTO_ERROR", "missing wrapped key"))?;
    let wrapped = hex::decode(wrapped_hex.trim())
        .map_err(|_| AppError::new("CRYPTO_ERROR", "invalid wrapped key"))?;
    let kek = kek_for_meta(password, meta)?;
    let dek = decrypt_bytes(&kek, &wrapped)
        .map_err(|_| AppError::new("CRYPTO_ERROR", "密码不正确或密钥文件已损坏"))?;
    if dek.len() != KEY_LEN {
        return Err(AppError::new("CRYPTO_ERROR", "wrapped key length invalid"));
    }
    let mut out = [0u8; KEY_LEN];
    out.copy_from_slice(&dek);
    Ok(out)
}

fn migrate_v1_to_wrapped(password: &str, vault: &Path, dek: [u8; KEY_LEN]) -> AppResult<()> {
    let meta = wrap_dek(password, &dek)?;
    save_meta(vault, &meta)
}

/// Persist a v2 wrapped DEK for `password`. Returns the data-encryption key.
pub fn bind_password(password: &str, vault: &Path, dek: [u8; KEY_LEN]) -> AppResult<[u8; KEY_LEN]> {
    ensure_workspace_password(password)?;
    let meta = wrap_dek(password, &dek)?;
    save_meta(vault, &meta)?;
    Ok(dek)
}

pub fn key_for_vault(password: &str, vault: &Path) -> AppResult<[u8; KEY_LEN]> {
    let meta = load_or_create_meta(vault)?;
    if meta.has_wrapped_key() {
        return unwrap_dek(password, &meta);
    }
    if meta.salt.trim().is_empty() {
        return Err(AppError::new(
            "LOCK_REQUIRED",
            "请先设置工作区加密密码",
        ));
    }
    let salt = meta.salt_bytes()?;
    let dek = derive_key_params(password, &salt, V1_KDF_M_KIB, V1_KDF_T, KDF_P)?;
    // Upgrade: wrap the existing file key; notes stay encrypted with the same DEK.
    let _ = migrate_v1_to_wrapped(password, vault, dek);
    Ok(dek)
}

/// Same as `key_for_vault`, but caches the Argon2 result on the session.
pub fn key_for_vault_cached(
    session: &SharedCryptoSession,
    vault: &Path,
) -> AppResult<[u8; KEY_LEN]> {
    let password = require_session_password(session)?;
    let ident = vault.canonicalize().unwrap_or_else(|_| vault.to_path_buf());
    {
        let guard = session
            .lock()
            .map_err(|_| AppError::new("INTERNAL", "crypto session lock poisoned"))?;
        if let (Some(key), Some(cached_vault)) = (guard.derived_key, guard.derived_vault.as_ref()) {
            if cached_vault == &ident {
                return Ok(key);
            }
        }
    }
    let key = key_for_vault(&password, vault)?;
    if let Ok(mut guard) = session.lock() {
        if guard.password.as_deref() == Some(password.as_str()) {
            guard.derived_key = Some(key);
            guard.derived_vault = Some(ident);
        }
    }
    Ok(key)
}

/// Rewrap DEK from `old_password` to `new_password` without re-encrypting notes.
pub fn rewrap_dek(
    old_password: &str,
    new_password: &str,
    vault: &Path,
) -> AppResult<[u8; KEY_LEN]> {
    ensure_workspace_password(new_password)?;
    let dek = match load_meta(vault)? {
        Some(meta) if meta.has_wrapped_key() => unwrap_dek(old_password, &meta)?,
        Some(_) | None => key_for_vault(old_password, vault)?,
    };
    bind_password(new_password, vault, dek)
}

pub fn set_meta_verify(vault: &Path, verify_salt: String, verify_hash: String) -> AppResult<()> {
    let mut meta = load_or_create_meta(vault)?;
    if meta.has_wrapped_key() {
        // v2 already authenticates by unwrapping the DEK; do not store a fast hash.
        return Ok(());
    }
    if verify_salt == V2_TAB_SALT || verify_hash == V2_TAB_HASH {
        return Ok(());
    }
    meta.verify_salt = Some(verify_salt);
    meta.verify_hash = Some(verify_hash);
    save_meta(vault, &meta)
}

pub fn clear_meta_verify(vault: &Path) -> AppResult<()> {
    let Some(mut meta) = load_meta(vault)? else {
        return Ok(());
    };
    if meta.has_wrapped_key() {
        return Ok(());
    }
    meta.verify_salt = None;
    meta.verify_hash = None;
    save_meta(vault, &meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let key = derive_key("secret-password", b"0123456789abcdef").unwrap();
        let plain = b"# Hello\nworld";
        let enc = encrypt_bytes(&key, plain).unwrap();
        assert!(enc.starts_with(MAGIC));
        let dec = decrypt_bytes(&key, &enc).unwrap();
        assert_eq!(dec, plain);
    }

    #[test]
    fn wrong_key_fails() {
        let key1 = derive_key("a", b"0123456789abcdef").unwrap();
        let key2 = derive_key("b", b"0123456789abcdef").unwrap();
        let enc = encrypt_bytes(&key1, b"data").unwrap();
        assert!(decrypt_bytes(&key2, &enc).is_err());
    }

    #[test]
    fn cached_key_matches_fresh_derive() {
        let dir = tempfile::tempdir().unwrap();
        let session: SharedCryptoSession = Mutex::new(CryptoSession::default());
        session.lock().unwrap().set_password("secret-password".into());
        let a = key_for_vault_cached(&session, dir.path()).unwrap();
        let b = key_for_vault_cached(&session, dir.path()).unwrap();
        let fresh = key_for_vault("secret-password", dir.path()).unwrap();
        assert_eq!(a, b);
        assert_eq!(a, fresh);
    }

    #[test]
    fn wrapped_dek_roundtrip_and_wrong_password() {
        let dir = tempfile::tempdir().unwrap();
        let mut dek = [0u8; KEY_LEN];
        rand::thread_rng().fill_bytes(&mut dek);
        bind_password("correct-pass", dir.path(), dek).unwrap();
        let opened = key_for_vault("correct-pass", dir.path()).unwrap();
        assert_eq!(opened, dek);
        assert!(key_for_vault("wrong-password", dir.path()).is_err());
        let rewrapped = rewrap_dek("correct-pass", "newer-pass1", dir.path()).unwrap();
        assert_eq!(rewrapped, dek);
        assert_eq!(key_for_vault("newer-pass1", dir.path()).unwrap(), dek);
        assert!(key_for_vault("correct-pass", dir.path()).is_err());
    }

    #[test]
    fn v1_file_key_migrates_to_wrapped() {
        let dir = tempfile::tempdir().unwrap();
        let salt = b"0123456789abcdef";
        let meta = CryptoMeta {
            version: 1,
            salt: hex::encode(salt),
            verify_salt: Some(hex::encode(b"verify-salt-16b.")),
            verify_hash: Some("deadbeef".into()),
            kdf: None,
            kdf_salt: None,
            kdf_m: None,
            kdf_t: None,
            kdf_p: None,
            wrapped_key: None,
        };
        save_meta(dir.path(), &meta).unwrap();
        let expected = derive_key("secret-password", salt).unwrap();
        let got = key_for_vault("secret-password", dir.path()).unwrap();
        assert_eq!(got, expected);
        let stored = load_meta(dir.path()).unwrap().unwrap();
        assert!(stored.has_wrapped_key());
        assert!(stored.verify_hash.is_none());
        assert_eq!(key_for_vault("secret-password", dir.path()).unwrap(), expected);
    }
}
