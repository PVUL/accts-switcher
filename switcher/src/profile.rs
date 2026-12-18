//! The runtime view of a profile, enriched with live filesystem state.

use std::path::PathBuf;

use chrono::{DateTime, Utc};

use crate::error::{Error, Result};

/// Which subscription a profile belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Provider {
    /// A Claude Code config dir, selected by the `~/.claude-switcher` symlink.
    #[default]
    Claude,
    /// A ChatGPT account for pi's `openai-codex` provider, selected by the
    /// `~/.pi/agent/auth.json` symlink.
    Codex,
}

impl Provider {
    /// Parse a machine id (see [`id`](Self::id)).
    pub fn from_id(id: &str) -> Option<Self> {
        match id.trim() {
            "claude" => Some(Provider::Claude),
            s if s == crate::codex::PROVIDER_ID => Some(Provider::Codex),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Codex => crate::codex::PROVIDER_LABEL,
        }
    }

    /// Machine id used in JSON output and usage-cache keys.
    pub fn id(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Codex => crate::codex::PROVIDER_ID,
        }
    }
}

/// A profile as presented to the user: metadata merged with what we can detect
/// live from disk (existence, authentication, email, active flag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub provider: Provider,
    pub name: String,
    /// Absolute, tilde-expanded path.
    pub path: PathBuf,
    /// Portable, `~`-relative path as stored in metadata.
    pub raw_path: String,
    pub last_used: Option<DateTime<Utc>>,
    /// The account signed into the directory right now (live from `.claude.json`),
    /// falling back to the bound `expected_email` when nothing is detected.
    pub email: Option<String>,
    /// The account this profile is *bound* to — its stored identity, set once
    /// (at add/adopt/first sign-in) and never silently rebound. Diverges from
    /// `email` only when the directory has been signed into the wrong account.
    pub expected_email: Option<String>,
    /// Brief plan label, e.g. "Pro", "Max 5x", "Team".
    pub plan: Option<String>,
    pub exists: bool,
    pub authenticated: bool,
    /// The account its provider's symlink points at — what that provider's
    /// tools (and subagents running on it) use right now. One per provider.
    pub linked: bool,
    /// Preferred account when this provider isn't active.
    pub is_default: bool,
    /// The single account you're "on": the linked account of the *primary*
    /// provider. At most one profile across all providers is active; the other
    /// provider's linked account stays usable (e.g. by subagents) but isn't it.
    pub active: bool,
}

impl Profile {
    /// Unique across providers — names are per-provider, so a Claude `work`
    /// and a ChatGPT `work` can coexist. Claude keeps the bare name so existing
    /// usage-cache entries stay valid.
    pub fn key(&self) -> String {
        profile_key(self.provider, &self.name)
    }

    /// TUI label. Keep the provider visible even when the plan is unknown.
    pub fn display_name(&self) -> String {
        let provider = self.provider.label();
        match &self.plan {
            Some(plan) => format!("{} ({provider} {plan})", self.name),
            None => format!("{} ({provider})", self.name),
        }
    }

    /// The parenthetical identity shown after the name: "email · Plan".
    pub fn identity(&self) -> Option<String> {
        match (&self.email, &self.plan) {
            (Some(e), Some(p)) => Some(format!("{e} · {p}")),
            (Some(e), None) => Some(e.clone()),
            (None, Some(p)) => Some(p.clone()),
            (None, None) => None,
        }
    }

    /// Detects a wrong login: the directory is signed into a *different* account
    /// than the one this profile is bound to. Returns `(signed_in, expected)` —
    /// e.g. signing into the `takeyoung` profile as `paul@nhost.io` yields
    /// `("paul@nhost.io", "takeyoung@gmail.com")`. `None` when they match, or when
    /// the profile isn't bound yet, or nothing is signed in.
    pub fn email_mismatch(&self) -> Option<(&str, &str)> {
        match (self.email.as_deref(), self.expected_email.as_deref()) {
            (Some(cur), Some(exp)) if cur != exp => Some((cur, exp)),
            _ => None,
        }
    }
}

/// See [`Profile::key`].
pub fn profile_key(provider: Provider, name: &str) -> String {
    match provider {
        Provider::Claude => name.to_string(),
        Provider::Codex => format!("{}/{name}", provider.id()),
    }
}

/// Validate a profile name. Names become part of a directory name and a
/// symlink comparison, so we keep them to a safe, portable character set.
pub fn validate_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && name != crate::paths::reserved_name(); // would collide with the active symlink
    if valid {
        Ok(())
    } else {
        Err(Error::InvalidName(name.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_reasonable_names() {
        for name in ["work", "personal", "client-1", "acme_inc", "a"] {
            assert!(validate_name(name).is_ok(), "{name} should be valid");
        }
    }

    #[test]
    fn rejects_bad_names() {
        for name in ["", "has space", "with/slash", "dot.name", crate::paths::reserved_name(), &"x".repeat(65)] {
            assert!(validate_name(name).is_err(), "{name:?} should be invalid");
        }
    }
}
