//! Generic-password storage, behind a trait so tests never reach the real Keychain.
//!
//! The macOS implementation shells out to `/usr/bin/security` (added with the
//! credential store port). It does not use the Security framework directly:
//! items cswap writes must stay readable by Claude Code, which itself goes
//! through `security`, without an access-control prompt naming cswap.

use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::Result;

pub trait Keychain: Send + Sync {
    /// The stored value, or `None` when no item exists.
    fn get(&self, service: &str, account: &str) -> Result<Option<String>>;
    /// [`Keychain::get`] that may wait up to `timeout` for an answer, for a
    /// read a person may have to approve in a Keychain permission window.
    /// Implementations without a bound simply read.
    fn get_waiting(
        &self,
        service: &str,
        account: &str,
        timeout: std::time::Duration,
    ) -> Result<Option<String>> {
        let _ = timeout;
        self.get(service, account)
    }
    /// Whether an item exists, without decrypting it.
    fn exists(&self, service: &str, account: &str) -> bool;
    /// Create or replace an item.
    fn set(&self, service: &str, account: &str, value: &str) -> Result<()>;
    /// Delete an item. Deleting a missing item succeeds.
    fn delete(&self, service: &str, account: &str) -> Result<()>;
}

/// An in-memory Keychain for tests, and the stand-in on platforms without one.
#[derive(Debug, Default)]
pub struct MemoryKeychain(Mutex<BTreeMap<(String, String), String>>);

impl MemoryKeychain {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every (service, account) pair held, for assertions.
    pub fn items(&self) -> Vec<(String, String)> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
}

impl Keychain for MemoryKeychain {
    fn get(&self, service: &str, account: &str) -> Result<Option<String>> {
        let key = (service.to_owned(), account.to_owned());
        Ok(self.0.lock().unwrap().get(&key).cloned())
    }
    fn exists(&self, service: &str, account: &str) -> bool {
        let key = (service.to_owned(), account.to_owned());
        self.0.lock().unwrap().contains_key(&key)
    }
    fn set(&self, service: &str, account: &str, value: &str) -> Result<()> {
        let key = (service.to_owned(), account.to_owned());
        self.0.lock().unwrap().insert(key, value.to_owned());
        Ok(())
    }
    fn delete(&self, service: &str, account: &str) -> Result<()> {
        let key = (service.to_owned(), account.to_owned());
        self.0.lock().unwrap().remove(&key);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_keychain_round_trip_and_idempotent_delete() {
        let k = MemoryKeychain::new();
        assert_eq!(k.get("svc", "acct").unwrap(), None);
        k.set("svc", "acct", "v1").unwrap();
        k.set("svc", "acct", "v2").unwrap();
        assert!(k.exists("svc", "acct"));
        assert_eq!(k.get("svc", "acct").unwrap().as_deref(), Some("v2"));
        k.delete("svc", "acct").unwrap();
        k.delete("svc", "acct").unwrap();
        assert!(!k.exists("svc", "acct"));
    }
}
