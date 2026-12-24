#![forbid(unsafe_code)]

//! Encrypted secret storage via the OS keystore.
//!
//! On Windows: Windows Credential Manager (backed by DPAPI in CurrentUser scope).
//! On macOS:   Keychain (via the keyring crate's native Keychain backend).
//!
//! Credentials are stored under the service name `"modelmeter"` with one
//! keystore *account name* per provider row. The account name is stored on the
//! row (`providers.keystore_account`) so several accounts of the same provider
//! type can coexist:
//!
//! - Rows created before multi-account support keep the legacy account name,
//!   which equals the provider type string (e.g. `"openai"`). Their secrets
//!   were never moved.
//! - Rows created since get a unique name from [`new_keystore_account`]
//!   (e.g. `"openai-3f9c2a1b7d4e5f60"`).
//!
//! # Just-in-time access
//!
//! The `accessor_for` method returns a closure that decrypts the secret at
//! the moment it is called — not before. Provider impls hold this closure and
//! call it once per outbound HTTP request to build the Authorization header,
//! then immediately drop the returned string. This limits the window during
//! which plaintext credentials are in memory.
//!
//! # Test seam
//!
//! [`SecretStore::in_memory`] returns a store backed by a process-local map
//! instead of the OS keystore. Every test uses it; tests must never read,
//! write or delete real keystore entries.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use keyring::Entry;
use zeroize::Zeroizing;

const SERVICE: &str = "modelmeter";

// Keyring account name for the SQLCipher database encryption key.
// Uses a leading/trailing double-underscore to ensure it can never collide
// with a provider account name (plain words like "openai", or
// "<slug>-<hex>" for accounts created by `new_keystore_account`).
const DB_KEY_ACCOUNT: &str = "__db__";

/// Message used by the in-memory backend for a missing entry. Mirrors the
/// keyring crate's `NoEntry` wording so `providers::is_keyring_missing`
/// classifies both backends the same way.
const MEMORY_NO_ENTRY: &str = "No matching entry found in secure storage";

/// Generates a 256-bit (32-byte) encryption key from the OS CSPRNG,
/// returned as a 64-character lowercase hex string.
fn generate_db_key() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("getrandom failed: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{:02x}", b)).collect())
}

/// Returns a fresh, unique keystore account name for a new provider row of the
/// given type: `"<provider_type>-<16 hex chars>"` (64 random bits from the OS
/// CSPRNG).
///
/// The suffix guarantees the name can never equal a legacy account name (the
/// bare provider type) or the database-key account, so a new row can never
/// read, overwrite or delete another row's secret.
pub fn new_keystore_account(provider_type: &str) -> Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("getrandom failed: {e}"))?;
    let suffix: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    Ok(format!("{provider_type}-{suffix}"))
}

/// Derives the short, non-secret display hint for a key: its last four
/// characters (shown in the UI as e.g. `••••4f2a`).
///
/// Returns `None` for keys shorter than 12 characters, where four characters
/// would reveal too large a share of the secret.
pub fn key_hint(secret: &str) -> Option<String> {
    let chars: Vec<char> = secret.trim().chars().collect();
    if chars.len() < 12 {
        return None;
    }
    Some(chars[chars.len() - 4..].iter().collect())
}

#[derive(Debug, Clone)]
enum Backend {
    /// The real OS keystore.
    Os,
    /// Process-local map; nothing touches the OS keystore.
    Memory(Arc<Mutex<HashMap<String, String>>>),
}

/// Handle to the secret store.
///
/// All methods are synchronous because keyring operations are fast
/// (< 1 ms on typical hardware) and do not block the async runtime in a
/// harmful way. Cloning is cheap; clones of an in-memory store share the same
/// map.
#[derive(Debug, Clone)]
pub struct SecretStore {
    backend: Backend,
}

impl SecretStore {
    /// Store backed by the OS keystore. Used by the application.
    pub fn new() -> Self {
        Self { backend: Backend::Os }
    }

    /// Store backed by a process-local map. Used by every test so that no
    /// test ever touches the real OS keystore.
    pub fn in_memory() -> Self {
        Self { backend: Backend::Memory(Arc::new(Mutex::new(HashMap::new()))) }
    }

    fn entry(account: &str) -> Result<Entry> {
        Entry::new(SERVICE, account)
            .with_context(|| format!("failed to create keyring entry for {account}"))
    }

    /// Stores `secret` in the keystore under the given account name.
    ///
    /// Any previous value for the same account is overwritten — this is the
    /// correct behaviour for key rotation.
    pub fn set(&self, account: &str, secret: &str) -> Result<()> {
        match &self.backend {
            Backend::Os => Self::entry(account)?
                .set_password(secret)
                .with_context(|| format!("failed to store secret for account {account}")),
            Backend::Memory(map) => {
                map.lock()
                    .expect("in-memory secret store poisoned")
                    .insert(account.to_string(), secret.to_string());
                Ok(())
            }
        }
    }

    /// Retrieves the plaintext secret for the given account, wrapped in
    /// `Zeroizing` so the buffer is overwritten when the value is dropped.
    pub fn get(&self, account: &str) -> Result<Zeroizing<String>> {
        match &self.backend {
            Backend::Os => {
                let password = Self::entry(account)?
                    .get_password()
                    .with_context(|| format!("failed to retrieve secret for account {account}"))?;
                Ok(Zeroizing::new(password))
            }
            Backend::Memory(map) => memory_get(map, account),
        }
    }

    /// Returns `true` if a secret is stored under the given account name.
    /// Only meaningful for the in-memory backend's tests and for diagnostics;
    /// the application never needs to probe for existence.
    pub fn contains(&self, account: &str) -> bool {
        self.get(account).is_ok()
    }

    /// Removes the secret stored under the given account name. Safe to call
    /// if the entry does not exist (that is not an error).
    pub fn delete(&self, account: &str) -> Result<()> {
        match &self.backend {
            Backend::Os => match Self::entry(account)?.delete_credential() {
                Ok(()) => Ok(()),
                // "NoEntry" means it was already gone — that's fine.
                Err(keyring::Error::NoEntry) => Ok(()),
                Err(e) => Err(anyhow::anyhow!(
                    "failed to delete secret for account {account}: {e}"
                )),
            },
            Backend::Memory(map) => {
                map.lock().expect("in-memory secret store poisoned").remove(account);
                Ok(())
            }
        }
    }

    /// Returns the SQLCipher database encryption key, generating and persisting
    /// a new one if it does not yet exist in the keystore.
    ///
    /// The second return value is `true` when the key was freshly generated
    /// (i.e. it was not found in the keystore). The caller uses this flag to
    /// decide whether to migrate an existing plaintext database via
    /// `sqlcipher_export()` or open an already-encrypted database with
    /// `PRAGMA key`.
    pub fn get_or_generate_db_key(&self) -> Result<(Zeroizing<String>, bool)> {
        match &self.backend {
            Backend::Os => match Self::entry(DB_KEY_ACCOUNT)?.get_password() {
                Ok(key) => Ok((Zeroizing::new(key), false)),
                Err(keyring::Error::NoEntry) => {
                    let key =
                        generate_db_key().context("failed to generate database encryption key")?;
                    Self::entry(DB_KEY_ACCOUNT)?
                        .set_password(&key)
                        .context("failed to store database encryption key in keystore")?;
                    Ok((Zeroizing::new(key), true))
                }
                Err(e) => Err(anyhow::anyhow!("failed to retrieve database encryption key: {e}")),
            },
            Backend::Memory(map) => {
                let mut guard = map.lock().expect("in-memory secret store poisoned");
                if let Some(key) = guard.get(DB_KEY_ACCOUNT) {
                    return Ok((Zeroizing::new(key.clone()), false));
                }
                let key =
                    generate_db_key().context("failed to generate database encryption key")?;
                guard.insert(DB_KEY_ACCOUNT.to_string(), key.clone());
                Ok((Zeroizing::new(key), true))
            }
        }
    }

    /// Returns a closure that retrieves the secret just-in-time.
    ///
    /// The returned closure is `Send + Sync + 'static` so it can be held
    /// inside a provider struct that is itself `Send + Sync`. The closure
    /// creates a fresh keyring `Entry` on every call, decrypts, and drops the
    /// entry immediately — no plaintext is retained between calls.
    pub fn accessor_for(
        &self,
        account: &str,
    ) -> impl Fn() -> Result<Zeroizing<String>> + Send + Sync + 'static {
        let account = account.to_string();
        let backend = self.backend.clone();
        move || match &backend {
            Backend::Os => {
                let password = Entry::new(SERVICE, &account)
                    .context("failed to create keyring entry")?
                    .get_password()
                    .with_context(|| {
                        format!("failed to retrieve secret for account {account}")
                    })?;
                Ok(Zeroizing::new(password))
            }
            Backend::Memory(map) => memory_get(map, &account),
        }
    }
}

fn memory_get(
    map: &Arc<Mutex<HashMap<String, String>>>,
    account: &str,
) -> Result<Zeroizing<String>> {
    map.lock()
        .expect("in-memory secret store poisoned")
        .get(account)
        .map(|s| Zeroizing::new(s.clone()))
        .ok_or_else(|| anyhow::anyhow!("{MEMORY_NO_ENTRY}"))
        .with_context(|| format!("failed to retrieve secret for account {account}"))
}

impl Default for SecretStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires live OS keyring; run manually with `cargo test -- --ignored`"]
    fn set_get_delete_roundtrip() {
        let store = SecretStore::new();
        let secret = "test-secret-value-12345";
        let provider_type = "openai-test";

        let set_result = store.set(provider_type, secret);
        if let Err(e) = &set_result {
            let msg = format!("{e}");
            if msg.contains("No keyring service") || msg.contains("Failed to store") {
                eprintln!("skipping keyring test: no OS keyring available");
                return;
            }
        }
        set_result.unwrap();

        let got = store.get(provider_type).unwrap();
        assert_eq!(got.as_str(), secret);

        store.delete(provider_type).unwrap();
        assert!(store.get(provider_type).is_err());
    }

    #[test]
    fn in_memory_set_get_delete_roundtrip() {
        let store = SecretStore::in_memory();
        store.set("openai", "sk-test-secret-value").unwrap();
        assert_eq!(store.get("openai").unwrap().as_str(), "sk-test-secret-value");
        assert!(store.contains("openai"));

        store.delete("openai").unwrap();
        assert!(store.get("openai").is_err());
        assert!(!store.contains("openai"));
    }

    #[test]
    fn delete_nonexistent_is_ok() {
        let store = SecretStore::in_memory();
        store.delete("nonexistent-account-xyz").unwrap();
    }

    #[test]
    fn in_memory_clones_share_state_but_stores_are_isolated() {
        let a = SecretStore::in_memory();
        let a2 = a.clone();
        let b = SecretStore::in_memory();
        a.set("openai", "one").unwrap();
        assert_eq!(a2.get("openai").unwrap().as_str(), "one");
        assert!(b.get("openai").is_err());
    }

    #[test]
    fn in_memory_missing_entry_is_classified_as_missing() {
        let store = SecretStore::in_memory();
        let err = store.get("openai").unwrap_err();
        assert!(crate::providers::is_keyring_missing(&format!("{err:#}")));
    }

    #[test]
    fn accessor_closure_is_send_sync() {
        let store = SecretStore::in_memory();
        let accessor = store.accessor_for("openai");
        fn assert_send_sync<T: Send + Sync>(_: T) {}
        assert_send_sync(accessor);
    }

    #[test]
    fn accessor_reads_just_in_time() {
        let store = SecretStore::in_memory();
        let accessor = store.accessor_for("openai");
        assert!(accessor().is_err(), "nothing stored yet");
        store.set("openai", "sk-later").unwrap();
        assert_eq!(accessor().unwrap().as_str(), "sk-later");
    }

    #[test]
    fn new_keystore_account_is_unique_and_never_a_legacy_name() {
        let a = new_keystore_account("openai").unwrap();
        let b = new_keystore_account("openai").unwrap();
        assert_ne!(a, b);
        assert!(a.starts_with("openai-"));
        assert_eq!(a.len(), "openai-".len() + 16);
        assert_ne!(a, "openai");
        assert_ne!(a, DB_KEY_ACCOUNT);
    }

    #[test]
    fn key_hint_is_last_four_chars() {
        assert_eq!(key_hint("sk-admin-abcdefgh4f2a").as_deref(), Some("4f2a"));
        assert_eq!(key_hint("  sk-admin-abcdefgh4f2a\n").as_deref(), Some("4f2a"));
    }

    #[test]
    fn key_hint_withheld_for_short_keys() {
        assert_eq!(key_hint(""), None);
        assert_eq!(key_hint("short-key"), None);
    }
}
