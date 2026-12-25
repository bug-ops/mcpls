//! Trust the user places in the analyzed workspace.
//!
//! Language servers run workspace code (build scripts, procedural macros,
//! tsconfig plugins). [`WorkspaceTrust::Untrusted`] makes mcpls start only the
//! servers the user named, so an unvetted checkout cannot reach the rest.

use std::path::PathBuf;

use super::ServerId;

/// The current user's home directory as the account database records it,
/// canonicalized; `None` when it cannot be determined.
///
/// Deliberately not `$HOME`: a checkout's tooling can set that, which would
/// let it name itself "the home directory" and so exempt itself from the
/// untrusted-mode workspace boundary.
pub fn login_home_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    let home = nix::unistd::User::from_uid(nix::unistd::Uid::current())
        .ok()
        .flatten()
        .map(|user| user.dir);
    #[cfg(not(unix))]
    let home = dirs::home_dir();
    home.and_then(|home| dunce::canonicalize(home).ok())
}

/// Whether the analyzed workspace is trusted to be handed to language servers.
///
/// Distinct from [`ProjectConfigTrust`](super::ProjectConfigTrust), which
/// governs only a project-local `./mcpls.toml` and defaults to untrusted.
/// This value defaults to [`Trusted`](Self::Trusted), the behavior of every
/// earlier release. It is never read from a config file: consent to start a
/// server comes from the command line of the user who launches mcpls, so a
/// planted `mcpls.toml` cannot grant it.
///
/// Untrusted mode is not a sandbox. A server the user allows still runs the
/// workspace code it would run in a trusted workspace.
///
/// # Examples
///
/// ```
/// use mcpls_core::config::{ServerId, WorkspaceTrust};
///
/// let rust = ServerId::from_static("rust");
/// assert!(WorkspaceTrust::default().allows(&rust));
///
/// let untrusted = WorkspaceTrust::untrusted([rust.clone()]);
/// assert!(untrusted.allows(&rust));
/// assert!(!untrusted.allows(&ServerId::from_static("python")));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum WorkspaceTrust {
    /// Every applicable server is started.
    #[default]
    Trusted,
    /// Only the servers in the allowlist are started.
    Untrusted(ServerAllowlist),
}

impl WorkspaceTrust {
    /// Untrusted mode that starts exactly the servers in `allowed`.
    #[must_use]
    pub fn untrusted(allowed: impl IntoIterator<Item = ServerId>) -> Self {
        Self::Untrusted(ServerAllowlist::new(allowed))
    }

    /// Whether the server `id` may be started.
    #[must_use]
    pub fn allows(&self, id: &ServerId) -> bool {
        match self {
            Self::Trusted => true,
            Self::Untrusted(allowlist) => allowlist.contains(id),
        }
    }
}

/// Whether an allowed server is given `rootUri` in an untrusted workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RootConsent {
    /// It gets no `rootUri`.
    #[default]
    Withhold,
    /// The user consented with `--allow-root-uri`, so an entry that asks for
    /// `rootUri` gets it.
    Send,
}

/// Root consent was given for a server that is not allowed to start.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[error("`{0}` is not an allowed server")]
pub struct ServerNotAllowed(pub ServerId);

/// The servers a user explicitly allowed in an untrusted workspace, each with
/// its [`RootConsent`].
///
/// Duplicates are dropped, keeping the first occurrence, so the order the user
/// gave is preserved for error messages.
///
/// # Examples
///
/// ```
/// use mcpls_core::config::{ServerAllowlist, ServerId};
///
/// let list = ServerAllowlist::new(["rust", "rust", "go"].map(ServerId::from_static));
/// assert_eq!(list.ids().len(), 2);
/// assert!(list.contains(&ServerId::from_static("go")));
/// assert!(!ServerAllowlist::default().contains(&ServerId::from_static("go")));
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerAllowlist(Vec<AllowedServer>);

/// One server the user allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AllowedServer {
    id: ServerId,
    root_uri: RootConsent,
}

impl ServerAllowlist {
    /// Collects `allowed`, dropping repeated ids.
    #[must_use]
    pub fn new(allowed: impl IntoIterator<Item = ServerId>) -> Self {
        let mut servers: Vec<AllowedServer> = Vec::new();
        for id in allowed {
            if !servers.iter().any(|server| server.id == id) {
                servers.push(AllowedServer {
                    id,
                    root_uri: RootConsent::Withhold,
                });
            }
        }
        Self(servers)
    }

    /// The list with `rootUri` consented for the allowed server `id`.
    ///
    /// # Errors
    ///
    /// [`ServerNotAllowed`] when `id` is not in the list.
    ///
    /// # Examples
    ///
    /// ```
    /// use mcpls_core::config::{RootConsent, ServerAllowlist, ServerId};
    ///
    /// let php = ServerId::from_static("php");
    /// let list = ServerAllowlist::new([php.clone()]);
    /// assert_eq!(list.root_consent(&php), RootConsent::Withhold);
    /// let list = list.allow_root_uri(&php).unwrap();
    /// assert_eq!(list.root_consent(&php), RootConsent::Send);
    /// assert!(list.allow_root_uri(&ServerId::from_static("go")).is_err());
    /// ```
    pub fn allow_root_uri(mut self, id: &ServerId) -> Result<Self, ServerNotAllowed> {
        let server = self
            .0
            .iter_mut()
            .find(|server| server.id == *id)
            .ok_or_else(|| ServerNotAllowed(id.clone()))?;
        server.root_uri = RootConsent::Send;
        Ok(self)
    }

    /// The consent given for `id`; [`RootConsent::Withhold`] when not allowed.
    #[must_use]
    pub fn root_consent(&self, id: &ServerId) -> RootConsent {
        self.0
            .iter()
            .find(|server| server.id == *id)
            .map_or_default(|server| server.root_uri)
    }

    /// Whether `id` was allowed.
    #[must_use]
    pub fn contains(&self, id: &ServerId) -> bool {
        self.ids().any(|allowed| allowed == id)
    }

    /// The allowed ids, in the order they were first given.
    pub fn ids(&self) -> impl ExactSizeIterator<Item = &ServerId> {
        self.0.iter().map(|server| &server.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_is_trusted_and_allows_everything() {
        assert_eq!(WorkspaceTrust::default(), WorkspaceTrust::Trusted);
        assert!(WorkspaceTrust::Trusted.allows(&ServerId::from_static("anything")));
    }

    #[test]
    fn test_untrusted_allows_only_listed_ids() {
        let trust = WorkspaceTrust::untrusted([ServerId::from_static("rust")]);
        assert!(trust.allows(&ServerId::from_static("rust")));
        assert!(!trust.allows(&ServerId::from_static("python")));
        assert!(!WorkspaceTrust::untrusted([]).allows(&ServerId::from_static("rust")));
    }

    #[test]
    fn test_allowlist_deduplicates_keeping_first_occurrence() {
        let list = ServerAllowlist::new(["b", "a", "b", "a"].map(ServerId::from_static));
        assert!(list.ids().eq(&["b", "a"].map(ServerId::from_static)));
    }
}
