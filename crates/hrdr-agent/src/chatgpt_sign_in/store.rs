//! The credential file: one record per issued client id.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{
    Context,
    Result,
    anyhow,
};
use serde::{
    Deserialize,
    Serialize,
};

use super::PLAN_SCOPE;
use super::secret::Secret;

/// The format this build reads and writes.
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
pub(super) struct CredentialFile {
    version: u32,
    /// The client id of the account in use.
    pub(super) active: Option<String>,
    /// Issued client id to account.
    pub(super) accounts: BTreeMap<String, Account>,
    /// The welcome notice for plan use has been shown.
    #[serde(default)]
    pub(super) plan_notice_shown: bool,
}

/// One registration. It exists as soon as the id is issued, before any token.
#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Account {
    /// The validated ID token's subject.
    pub(super) sub: Option<String>,
    pub(super) email: Option<String>,
    /// Kept for `id_token_hint` until sign-out.
    pub(super) id_token: Option<Secret>,
    pub(super) tokens: Option<Tokens>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Tokens {
    pub(super) access: Secret,
    pub(super) refresh: Option<Secret>,
    pub(super) expires_at_ms: u64,
    pub(super) earliest_refresh_at_ms: Option<u64>,
    pub(super) scopes: Vec<String>,
}

impl Tokens {
    pub(super) fn plan_use(&self) -> bool {
        self.scopes.iter().any(|scope| scope == PLAN_SCOPE)
    }
}

/// What a saved account can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountStatus {
    /// Registered, with no tokens: sign in with it again.
    SignedOut,
    /// Signed in. `plan_use` is false when the user declined the ChatGPT plan
    /// permission, so inference needs another way to pay.
    SignedIn { plan_use: bool },
}

impl AccountStatus {
    /// Whether a signed-in account may use the ChatGPT plan; `None` when it is
    /// not signed in.
    pub fn plan_use(self) -> Option<bool> {
        match self {
            Self::SignedIn { plan_use } => Some(plan_use),
            Self::SignedOut => None,
        }
    }
}

/// A saved account, without its secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountSummary {
    pub client_id: String,
    pub sub: Option<String>,
    pub email: Option<String>,
    pub status: AccountStatus,
    pub active: bool,
}

impl CredentialFile {
    pub(super) fn summary(&self, client_id: &str, account: &Account) -> AccountSummary {
        AccountSummary {
            client_id: client_id.to_string(),
            sub: account.sub.clone(),
            email: account.email.clone(),
            status: match &account.tokens {
                Some(tokens) => AccountStatus::SignedIn {
                    plan_use: tokens.plan_use(),
                },
                None => AccountStatus::SignedOut,
            },
            active: self.active.as_deref() == Some(client_id),
        }
    }

    pub(super) fn summaries(&self) -> Vec<AccountSummary> {
        self.accounts
            .iter()
            .map(|(client_id, account)| self.summary(client_id, account))
            .collect()
    }
}

/// Read the file; a missing one is empty.
///
/// One that cannot be understood is an error, so that no caller goes on to
/// write over it. The parser's own message is dropped: it can quote a value.
pub(super) fn load(path: &Path) -> Result<CredentialFile> {
    #[derive(Deserialize)]
    struct Versioned {
        version: u32,
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(CredentialFile {
                version: VERSION,
                active: None,
                accounts: BTreeMap::new(),
                plan_notice_shown: false,
            });
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let corrupt = |e: serde_json::Error| {
        anyhow!(
            "{} is not a valid credential file (line {}, column {}); it was left as it is",
            path.display(),
            e.line(),
            e.column()
        )
    };
    let Versioned { version } = serde_json::from_str(&text).map_err(corrupt)?;
    if version != VERSION {
        return Err(anyhow!(
            "{} has format {version}, which this hrdr does not know; it was left as it is",
            path.display()
        ));
    }
    serde_json::from_str(&text).map_err(corrupt)
}

/// Replace the file atomically, owner-only. Call with the lock held.
pub(super) fn save(path: &Path, file: &CredentialFile) -> Result<()> {
    let json = serde_json::to_vec_pretty(file).context("serializing the ChatGPT credentials")?;
    crate::write_atomic(path, &json).with_context(|| format!("writing {}", path.display()))
}
