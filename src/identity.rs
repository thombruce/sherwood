//! Who an SSH visitor is, from the public key they authenticate with.

use std::any::Any;
use std::fmt::{self, Display};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use russh::keys::{HashAlg, PublicKey};

/// An SSH public key, as a site stores and compares it: the OpenSSH form
/// without its comment (`ssh-ed25519 AAAA…`), plus its SHA256 fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshKey {
    openssh: String,
    fingerprint: String,
}

impl SshKey {
    /// Parse a public key as a visitor pastes it (a line of
    /// `~/.ssh/id_ed25519.pub`, comment optional).
    ///
    /// # Errors
    /// The text isn't an OpenSSH public key.
    pub fn parse(line: &str) -> Result<Self, String> {
        let line = line.trim();
        // One key at a time: a second line would otherwise be read as the
        // first key's comment and silently dropped.
        if line.contains(['\n', '\r']) {
            return Err("Paste one key at a time.".to_owned());
        }
        PublicKey::from_openssh(line)
            .map_err(|_| "That isn't an SSH public key.".to_owned())
            .and_then(|key| Self::from_public(&key))
    }

    pub(crate) fn from_public(key: &PublicKey) -> Result<Self, String> {
        // Without its comment, so the same key always compares equal.
        let bare = PublicKey::new(key.key_data().clone(), "");
        let openssh = bare.to_openssh().map_err(|err| err.to_string())?;
        Ok(Self {
            openssh: openssh.trim_end().to_owned(),
            fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
        })
    }

    /// `algorithm base64`, the form to store and look up.
    #[must_use]
    pub fn openssh(&self) -> &str {
        &self.openssh
    }

    /// `SHA256:…`, as `ssh-keygen -l` shows it: for listing keys.
    #[must_use]
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

// Who an SSH visitor is: the name they're known by, and, with accounts
// (`Site::ssh_keys`), their account, for `ScreenContext::account`.
#[derive(Clone)]
pub struct Identified {
    pub name: String,
    pub account: Option<Arc<dyn Any + Send + Sync>>,
}

type Found = Result<Option<Identified>, String>;

// The site's lookup from its state and a verified key to who holds it, boxed.
pub type IdentityFn<S> =
    Arc<dyn Fn(S, SshKey) -> Pin<Box<dyn Future<Output = Found> + Send>> + Send + Sync>;

// What linking a key over SSH did (`Site::ssh_keys`): linked, and who it
// signs in; the code wrong or expired; or the key linked to an account
// already.
#[cfg_attr(not(feature = "accounts"), allow(dead_code))]
pub enum Linked {
    Signed(Identified),
    WrongCode,
    Taken,
}

// Links a verified key to the account a code from the keys page names.
pub type LinkFn<S> = Arc<
    dyn Fn(S, String, SshKey) -> Pin<Box<dyn Future<Output = Result<Linked, String>> + Send>>
        + Send
        + Sync,
>;

// `Site::ssh_identity`'s: a lookup to a name.
pub fn boxed<S, F, Fut, E>(identify: F) -> IdentityFn<S>
where
    F: Fn(S, SshKey) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<String>, E>> + Send + 'static,
    E: Display,
{
    Arc::new(move |state, key| {
        let finding = identify(state, key);
        Box::pin(async move {
            let name = finding.await.map_err(|err| err.to_string())?;
            Ok(name.map(|name| Identified {
                name,
                account: None,
            }))
        })
    })
}

// Longest a lookup may take before the visitor carries on anonymously. Each
// key a client tries waits up to this, so keep it short.
const TIMEOUT: Duration = Duration::from_secs(2);

// Who holds `key`, per the site; None if no one (or the lookup failed, which
// is logged), so the visitor carries on anonymously.
pub async fn identify<S>(lookup: &IdentityFn<S>, state: S, key: &PublicKey) -> Option<Identified> {
    let key = match SshKey::from_public(key) {
        Ok(key) => key,
        Err(err) => {
            tracing::warn!("ssh identity: unreadable key: {err}");
            return None;
        }
    };
    let fingerprint = key.fingerprint.clone();
    match tokio::time::timeout(TIMEOUT, lookup(state, key)).await {
        Ok(Ok(found)) => found,
        Ok(Err(err)) => {
            tracing::error!("ssh identity for {fingerprint}: {err}");
            None
        }
        Err(_) => {
            tracing::error!("ssh identity for {fingerprint}: timed out");
            None
        }
    }
}

impl Display for SshKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.openssh)
    }
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::SshKey;
    use russh::keys::{PrivateKey, ssh_key::Algorithm};

    // A fresh ed25519 public key, as `ssh-keygen` would write it (no comment).
    fn key() -> Result<String, String> {
        let private = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
            .map_err(|err| err.to_string())?;
        private
            .public_key()
            .to_openssh()
            .map(|line| line.trim_end().to_owned())
            .map_err(|err| err.to_string())
    }

    #[test]
    fn keys_parse_without_their_comment() -> Result<(), String> {
        let key = key()?;
        let bare = SshKey::parse(&key)?;
        let commented = SshKey::parse(&format!("  {key} ada@laptop\n"))?;
        assert_eq!(bare, commented, "the comment and whitespace don't matter");
        assert_eq!(bare.openssh(), key);
        assert!(
            bare.fingerprint().starts_with("SHA256:"),
            "{}",
            bare.fingerprint()
        );
        assert!(SshKey::parse("not a key").is_err());
        assert_eq!(
            SshKey::parse(&format!("{key}\n{key}")),
            Err("Paste one key at a time.".to_owned())
        );
        assert!(SshKey::parse("").is_err());
        Ok(())
    }
}
