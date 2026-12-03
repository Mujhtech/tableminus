use std::{collections::HashMap, sync::Mutex};

use anyhow::Result;

/// Where connection passwords are kept, keyed by an account name such as
/// `connection-42` (the database password) or `connection-42-ssh`.
pub trait Secrets: Send + Sync {
    fn get(&self, account: &str) -> Option<String>;
    fn set(&self, account: &str, password: &str) -> Result<()>;
    fn delete(&self, account: &str);
}

/// The system credential store: Keychain on macOS, Credential Manager on
/// Windows, the Secret Service on Linux.
pub struct Keychain {
    service: String,
}

impl Keychain {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }

    fn entry(&self, account: &str) -> Option<keyring::Entry> {
        keyring::Entry::new(&self.service, account).ok()
    }
}

impl Secrets for Keychain {
    fn get(&self, account: &str) -> Option<String> {
        self.entry(account)?.get_password().ok()
    }

    fn set(&self, account: &str, password: &str) -> Result<()> {
        let entry = self
            .entry(account)
            .ok_or_else(|| anyhow::anyhow!("keychain unavailable"))?;
        entry.set_password(password)?;
        Ok(())
    }

    fn delete(&self, account: &str) {
        if let Some(entry) = self.entry(account) {
            entry.delete_credential().ok();
        }
    }
}

/// Secrets kept in memory, for tests.
#[derive(Default)]
pub struct MemorySecrets(Mutex<HashMap<String, String>>);

impl Secrets for MemorySecrets {
    fn get(&self, account: &str) -> Option<String> {
        self.0.lock().unwrap().get(account).cloned()
    }

    fn set(&self, account: &str, password: &str) -> Result<()> {
        self.0.lock().unwrap().insert(account.to_string(), password.to_string());
        Ok(())
    }

    fn delete(&self, account: &str) {
        self.0.lock().unwrap().remove(account);
    }
}
