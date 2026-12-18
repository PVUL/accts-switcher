//! ChatGPT (pi `openai-codex`) accounts on the [`Manager`].
//!
//! Mirrors the Claude operations — add (via sign-in), adopt, switch, rename,
//! remove — but the "profile dir" is a pi auth file and the active symlink is
//! `~/.pi/agent/auth.json`. See [`crate::codex`] for why that works.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use super::Manager;
use crate::codex::{self, CodexPaths, Credential, FileLock};
use crate::error::{Error, Result};
use crate::metadata::CodexProfileMeta;
use crate::profile::{validate_name, Profile, Provider};
use crate::symlink;

/// Backup name for a pre-existing, credential-free auth.json we replace with
/// our symlink on the first switch.
const PRE_EXISTING_BACKUP: &str = "auth.json.pre-accts-switcher";

/// What a sign-in did, for the caller to report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginOutcome {
    pub created: bool,
    pub activated: bool,
    pub email: Option<String>,
    /// `(signed_in, bound)` when the login landed on a different account than
    /// the one this profile is bound to. The binding is kept.
    pub mismatch: Option<(String, String)>,
}

impl Manager {
    pub fn codex_paths(&self) -> CodexPaths {
        CodexPaths::new(&self.paths.home, &self.paths.config_dir)
    }

    /// The account pi's auth.json currently points at, matched by file.
    pub(super) fn codex_active_from_link(&self) -> Option<String> {
        let cp = self.codex_paths();
        let target = symlink::read_link(&cp.auth_link())?;
        let name = cp.name_for_file(&target)?;
        self.meta.codex.contains(&name).then_some(name)
    }

    /// Register any `<name>.auth.json` in the accounts dir that holds a ChatGPT
    /// login but has no metadata entry. In memory only; it's persisted with
    /// the next save.
    pub(super) fn adopt_orphan_codex_files(&mut self) {
        let cp = self.codex_paths();
        let Ok(entries) = fs::read_dir(&cp.accounts_dir) else {
            return;
        };
        let mut found: Vec<CodexProfileMeta> = entries
            .flatten()
            .filter_map(|e| {
                let name = cp.name_for_file(&e.path())?;
                if validate_name(&name).is_err() || self.meta.codex.contains(&name) {
                    return None;
                }
                let cred = codex::read_credential(&e.path())?;
                Some(CodexProfileMeta { name, email: cred.identity().email })
            })
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        self.meta.codex.profiles.extend(found);
    }

    /// ChatGPT accounts, display-ordered like Claude's: active first, then most
    /// recently used.
    pub fn codex_profiles(&self) -> Vec<Profile> {
        let cp = self.codex_paths();
        let active = self.meta.codex.active.as_deref();
        let primary = self.primary() == Provider::Codex;
        let default = self.default_name(Provider::Codex, primary);
        let mut out: Vec<Profile> = self
            .meta
            .codex
            .profiles
            .iter()
            .map(|m| {
                let path = cp.account_file(&m.name);
                let cred = codex::read_credential(&path);
                let id = cred.as_ref().map(Credential::identity).unwrap_or_default();
                Profile {
                    provider: Provider::Codex,
                    name: m.name.clone(),
                    raw_path: self.paths.contract(&path),
                    last_used: codex::last_modified(&path),
                    email: id.email.clone().or_else(|| m.email.clone()),
                    expected_email: m.email.clone(),
                    plan: id.plan(),
                    exists: path.is_file(),
                    authenticated: cred.is_some(),
                    linked: active == Some(m.name.as_str()),
                    is_default: default == Some(m.name.as_str()),
                    active: primary && active == Some(m.name.as_str()),
                    path,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            b.linked.cmp(&a.linked).then_with(|| match (a.last_used, b.last_used) {
                (Some(x), Some(y)) => y.cmp(&x),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.name.cmp(&b.name),
            })
        });
        out
    }

    /// The ChatGPT account pi's auth.json points at (primary or not).
    pub fn codex_active(&self) -> Option<Profile> {
        self.codex_profiles().into_iter().find(|p| p.linked)
    }

    /// Store a fresh sign-in under `name`, creating the account if it's new.
    /// The write takes pi's lock on the file so it can't interleave with a pi
    /// token refresh. The first ChatGPT account becomes active automatically.
    pub fn codex_save_login(&mut self, name: &str, cred: Credential) -> Result<LoginOutcome> {
        validate_name(name)?;
        self.sync_from_disk()?;
        let cp = self.codex_paths();
        let file = cp.account_file(name);
        let created = !self.meta.codex.contains(name);
        let signed_in = cred.identity().email;

        if !file.exists() {
            codex::write_auth_doc(&file, &serde_json::Map::new())?;
        }
        {
            let _lock = FileLock::acquire(&file, Duration::from_secs(5))?;
            let mut doc = codex::read_auth_doc(&file)?;
            doc.insert(
                codex::PROVIDER_ID.to_string(),
                serde_json::to_value(&cred).expect("credential serializes"),
            );
            codex::write_auth_doc(&file, &doc)?;
        }

        let mut mismatch = None;
        if created {
            self.meta.codex.profiles.push(CodexProfileMeta {
                name: name.to_string(),
                email: signed_in.clone(),
            });
        } else if let Some(m) = self.meta.codex.find_mut(name) {
            match (&m.email, &signed_in) {
                (Some(bound), Some(now)) if bound != now => mismatch = Some((now.clone(), bound.clone())),
                (None, Some(now)) => m.email = Some(now.clone()),
                _ => {}
            }
        }
        self.save()?;

        let activated = self.meta.codex.active.is_none();
        if activated {
            self.codex_link(name)?;
        }
        Ok(LoginOutcome {
            created,
            activated,
            email: signed_in,
            mismatch,
        })
    }

    /// Make `name` the account pi uses, by pointing auth.json at its file.
    ///
    /// A pre-existing *regular* auth.json is only replaced when it holds nothing
    /// (it's backed up regardless); if it holds a ChatGPT login or any other
    /// provider's credential we refuse and point at `codex adopt`, so nothing a
    /// user set up by hand is ever silently dropped.
    ///
    /// Also makes ChatGPT the primary provider, so this becomes the one active
    /// account (the linked Claude profile stays usable by subagents).
    pub fn codex_switch(&mut self, name: &str) -> Result<()> {
        self.codex_link(name)?;
        self.set_primary(Provider::Codex)
    }

    /// Point pi's auth.json at `name` without changing the primary provider.
    pub(super) fn codex_link(&mut self, name: &str) -> Result<()> {
        self.sync_from_disk()?;
        if !self.meta.codex.contains(name) {
            return Err(Error::UnknownProfile(name.to_string()));
        }
        let cp = self.codex_paths();
        let file = cp.account_file(name);
        if !file.exists() {
            codex::write_auth_doc(&file, &serde_json::Map::new())?;
        }
        let link = cp.auth_link();
        self.make_room_for_link(&cp)?;
        codex::create_private_dir(&cp.agent_dir)?;
        symlink::atomic_symlink(&file, &link)?;
        self.meta.codex.active = Some(name.to_string());
        self.save()
    }

    /// Ensure auth.json is absent or a symlink (ours to replace).
    fn make_room_for_link(&self, cp: &CodexPaths) -> Result<()> {
        let link = cp.auth_link();
        let Ok(md) = fs::symlink_metadata(&link) else {
            return Ok(()); // absent
        };
        if md.file_type().is_symlink() {
            return Ok(());
        }
        let doc = codex::read_auth_doc(&link)?;
        if !doc.is_empty() {
            let what = if doc.contains_key(codex::PROVIDER_ID) {
                "a ChatGPT login".to_string()
            } else {
                format!("credentials for {}", doc.keys().cloned().collect::<Vec<_>>().join(", "))
            };
            return Err(Error::Codex(format!(
                "{} holds {what} that accts-switcher doesn't manage yet. Adopt it as an account first:\n  \
                 accts-switcher codex adopt <name>",
                self.paths.contract(&link)
            )));
        }
        fs::rename(&link, cp.agent_dir.join(PRE_EXISTING_BACKUP))?;
        Ok(())
    }

    /// Adopt pi's current *regular* auth.json as account `name`: move it (a
    /// rename, never a copy) into the accounts dir, then symlink it back. Keeps
    /// whatever it holds — a ChatGPT login and any other providers' keys.
    pub fn codex_adopt(&mut self, name: &str) -> Result<Profile> {
        validate_name(name)?;
        self.sync_from_disk()?;
        if self.meta.codex.contains(name) {
            return Err(Error::DuplicateProfile(name.to_string()));
        }
        let cp = self.codex_paths();
        let link = cp.auth_link();
        match fs::symlink_metadata(&link) {
            Ok(md) if md.file_type().is_file() => {}
            Ok(_) => {
                return Err(Error::Codex(format!(
                    "{} is already a symlink — nothing to adopt",
                    self.paths.contract(&link)
                )))
            }
            Err(_) => {
                return Err(Error::Codex(format!(
                    "{} doesn't exist — sign in instead: accts-switcher codex login {name}",
                    self.paths.contract(&link)
                )))
            }
        }
        let file = cp.account_file(name);
        if file.exists() {
            return Err(Error::Codex(format!("{} already exists", self.paths.contract(&file))));
        }
        codex::create_private_dir(&cp.accounts_dir)?;
        fs::rename(&link, &file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&file, fs::Permissions::from_mode(0o600));
        }
        let email = codex::read_credential(&file).and_then(|c| c.identity().email);
        self.meta.codex.profiles.push(CodexProfileMeta {
            name: name.to_string(),
            email,
        });
        self.save()?;
        self.codex_switch(name)?;
        Ok(self
            .codex_profiles()
            .into_iter()
            .find(|p| p.name == name)
            .expect("just adopted"))
    }

    /// Rename an account (moves its file; re-points pi if it was active).
    pub fn codex_rename(&mut self, old: &str, new: &str) -> Result<()> {
        validate_name(new)?;
        self.sync_from_disk()?;
        if !self.meta.codex.contains(old) {
            return Err(Error::UnknownProfile(old.to_string()));
        }
        if old == new {
            return Ok(());
        }
        if self.meta.codex.contains(new) {
            return Err(Error::DuplicateProfile(new.to_string()));
        }
        let cp = self.codex_paths();
        let (from, to) = (cp.account_file(old), cp.account_file(new));
        if to.exists() {
            return Err(Error::Codex(format!("{} already exists", self.paths.contract(&to))));
        }
        let was_active = self.meta.codex.active.as_deref() == Some(old);
        if from.exists() {
            // Hold pi's lock across the move so a refresh can't write the old path.
            let _lock = FileLock::acquire(&from, Duration::from_secs(5))?;
            fs::rename(&from, &to)?;
            if was_active {
                symlink::atomic_symlink(&to, &cp.auth_link())?;
            }
        }
        self.meta.codex.find_mut(old).expect("checked").name = new.to_string();
        self.rename_default(Provider::Codex, old, Some(new));
        if was_active {
            self.meta.codex.active = Some(new.to_string());
        }
        self.save()
    }

    /// Stop managing an account. Without `purge` its login is kept on disk but
    /// moved aside to `<name>.auth.json.removed` — left in place it would be
    /// recovered as an account again (see `adopt_orphan_codex_files`). Removing
    /// the active account first re-points pi at another one; the last active
    /// account can't be removed, matching Claude profiles.
    pub fn codex_remove(&mut self, name: &str, purge: bool) -> Result<()> {
        self.sync_from_disk()?;
        if !self.meta.codex.contains(name) {
            return Err(Error::UnknownProfile(name.to_string()));
        }
        let was_active = self.meta.codex.active.as_deref() == Some(name);
        if was_active && self.meta.codex.profiles.len() == 1 {
            return Err(Error::CannotDeleteLastActive);
        }
        self.meta.codex.profiles.retain(|p| p.name != name);
        self.rename_default(Provider::Codex, name, None);
        let cp = self.codex_paths();
        if was_active {
            // Move pi off this file before it goes anywhere.
            let next = self.meta.codex.profiles[0].name.clone();
            let next_file = cp.account_file(&next);
            if !next_file.exists() {
                codex::write_auth_doc(&next_file, &serde_json::Map::new())?;
            }
            symlink::atomic_symlink(&next_file, &cp.auth_link())?;
            self.meta.codex.active = Some(next);
        }
        let file = cp.account_file(name);
        if file.exists() {
            let _lock = FileLock::acquire(&file, Duration::from_secs(5))?;
            if purge {
                fs::remove_file(&file)?;
            } else {
                fs::rename(&file, removed_file(&file))?;
            }
        }
        self.save()
    }

    /// A usable (unexpired) credential for `name`, refreshing it if needed.
    ///
    /// The refresh runs under pi's lock and re-reads the file first, so if pi
    /// already refreshed (single-use tokens!) we use its result instead of
    /// spending a stale refresh token. Returns `None` when there's no login or
    /// the refresh fails (e.g. the account was signed out elsewhere).
    pub fn codex_fresh_credential(&self, name: &str) -> Option<Credential> {
        fresh_credential_at(&self.codex_paths().account_file(name))
    }

    /// The account file for `name` (whether or not it exists yet).
    pub fn codex_account_file(&self, name: &str) -> PathBuf {
        self.codex_paths().account_file(name)
    }
}

/// Where a removed (not purged) account's login is kept.
pub fn removed_file(account_file: &std::path::Path) -> PathBuf {
    let mut name = account_file.file_name().unwrap_or_default().to_os_string();
    name.push(".removed");
    account_file.with_file_name(name)
}

/// [`Manager::codex_fresh_credential`] for a known file — callable from a
/// background thread without borrowing the manager.
pub fn fresh_credential_at(file: &std::path::Path) -> Option<Credential> {
    const MARGIN: Duration = Duration::from_secs(120);
    let cred = codex::read_credential(file)?;
    if cred.fresh_for(MARGIN) {
        return Some(cred);
    }
    let _lock = FileLock::acquire(file, Duration::from_secs(5)).ok()?;
    let mut doc = codex::read_auth_doc(file).ok()?;
    let current = codex::credential_in(&doc)?;
    if current.fresh_for(MARGIN) {
        return Some(current); // pi beat us to it
    }
    let mut next = crate::codex_oauth::refresh(&current.refresh).ok()?;
    next.extra = current.extra;
    doc.insert(codex::PROVIDER_ID.to_string(), serde_json::to_value(&next).ok()?);
    codex::write_auth_doc(file, &doc).ok()?;
    Some(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codex::tests::fake_credential;
    use crate::paths::Paths;

    fn mgr(home: &std::path::Path) -> Manager {
        std::env::remove_var("PI_CODING_AGENT_DIR");
        Manager::load(Paths::with_roots(home, home.join(".config/accts-switcher"))).unwrap()
    }

    fn link(home: &std::path::Path) -> PathBuf {
        home.join(".pi/agent/auth.json")
    }

    #[test]
    fn first_login_creates_activates_and_symlinks() {
        let home = tempfile::tempdir().unwrap();
        let mut m = mgr(home.path());
        let out = m.codex_save_login("plus", fake_credential("a@b.co", "plus")).unwrap();
        assert!(out.created && out.activated);
        assert_eq!(out.email.as_deref(), Some("a@b.co"));

        let target = fs::read_link(link(home.path())).unwrap();
        assert_eq!(target, m.codex_account_file("plus"));
        // pi reading through the link sees the credential.
        let doc = codex::read_auth_doc(&link(home.path())).unwrap();
        assert!(codex::credential_in(&doc).is_some());

        let p = m.codex_active().unwrap();
        assert_eq!((p.name.as_str(), p.plan.as_deref()), ("plus", Some("Plus")));
        // A separate process (the next CLI call) sees it too.
        let reloaded = mgr(home.path());
        assert_eq!(reloaded.codex_profiles().len(), 1, "persisted to profiles.json");
        assert_eq!(reloaded.codex_active().unwrap().name, "plus");
        assert!(p.authenticated && p.provider == Provider::Codex);
        assert_eq!(p.key(), "openai-codex/plus");
    }

    #[test]
    fn switch_flips_the_link_and_survives_reload() {
        let home = tempfile::tempdir().unwrap();
        let mut m = mgr(home.path());
        m.codex_save_login("a", fake_credential("a@x.co", "plus")).unwrap();
        let out = m.codex_save_login("b", fake_credential("b@x.co", "pro")).unwrap();
        assert!(out.created && !out.activated, "second account doesn't steal active");

        m.codex_switch("b").unwrap();
        assert_eq!(fs::read_link(link(home.path())).unwrap(), m.codex_account_file("b"));
        let m2 = mgr(home.path());
        assert_eq!(m2.codex_active().unwrap().name, "b");
        // The symlink wins over the cached name.
        symlink::atomic_symlink(&m2.codex_account_file("a"), &link(home.path())).unwrap();
        assert_eq!(mgr(home.path()).codex_active().unwrap().name, "a");
    }

    #[test]
    fn pi_writes_through_the_link_land_in_the_active_account() {
        let home = tempfile::tempdir().unwrap();
        let mut m = mgr(home.path());
        m.codex_save_login("a", fake_credential("a@x.co", "plus")).unwrap();
        // Simulate pi refreshing: it writes the path auth.json (following the link).
        let mut doc = codex::read_auth_doc(&link(home.path())).unwrap();
        let mut c = codex::credential_in(&doc).unwrap();
        c.refresh = "rotated".into();
        doc.insert(codex::PROVIDER_ID.into(), serde_json::to_value(&c).unwrap());
        fs::write(link(home.path()), serde_json::to_string(&doc).unwrap()).unwrap();
        assert!(fs::symlink_metadata(link(home.path())).unwrap().file_type().is_symlink());
        assert_eq!(codex::read_credential(&m.codex_account_file("a")).unwrap().refresh, "rotated");
    }

    #[test]
    fn relogin_as_someone_else_keeps_the_binding() {
        let home = tempfile::tempdir().unwrap();
        let mut m = mgr(home.path());
        m.codex_save_login("a", fake_credential("a@x.co", "plus")).unwrap();
        let out = m.codex_save_login("a", fake_credential("wrong@x.co", "plus")).unwrap();
        assert_eq!(out.mismatch, Some(("wrong@x.co".into(), "a@x.co".into())));
        let p = m.codex_active().unwrap();
        assert_eq!(p.email_mismatch(), Some(("wrong@x.co", "a@x.co")));
    }

    #[test]
    fn empty_preexisting_auth_json_is_backed_up_but_real_content_is_protected() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".pi/agent")).unwrap();
        fs::write(link(home.path()), "{}").unwrap();
        let mut m = mgr(home.path());
        m.codex_save_login("a", fake_credential("a@x.co", "plus")).unwrap();
        assert!(home.path().join(".pi/agent").join(PRE_EXISTING_BACKUP).is_file());
        assert!(fs::symlink_metadata(link(home.path())).unwrap().file_type().is_symlink());

        // A hand-made auth.json with a real login must not be clobbered.
        let home2 = tempfile::tempdir().unwrap();
        fs::create_dir_all(home2.path().join(".pi/agent")).unwrap();
        let doc = serde_json::json!({ "openai-codex": fake_credential("me@x.co", "pro"), "anthropic": { "type": "api_key", "key": "k" } });
        fs::write(link(home2.path()), doc.to_string()).unwrap();
        let mut m2 = mgr(home2.path());
        let err = m2.codex_save_login("a", fake_credential("a@x.co", "plus")).unwrap_err();
        assert!(err.to_string().contains("codex adopt"), "{err}");
        assert!(fs::symlink_metadata(link(home2.path())).unwrap().file_type().is_file());

        // Adopting moves it in whole (other providers included) and links it back.
        let p = m2.codex_adopt("mine").unwrap();
        assert_eq!(p.email.as_deref(), Some("me@x.co"));
        assert!(p.active);
        let through_link = codex::read_auth_doc(&link(home2.path())).unwrap();
        assert!(through_link.contains_key("anthropic"));
        assert_eq!(fs::read_link(link(home2.path())).unwrap(), m2.codex_account_file("mine"));
    }

    #[test]
    fn rename_and_remove() {
        let home = tempfile::tempdir().unwrap();
        let mut m = mgr(home.path());
        m.codex_save_login("a", fake_credential("a@x.co", "plus")).unwrap();
        m.codex_save_login("b", fake_credential("b@x.co", "plus")).unwrap();

        m.codex_rename("a", "alpha").unwrap();
        assert_eq!(fs::read_link(link(home.path())).unwrap(), m.codex_account_file("alpha"));
        assert!(m.codex_account_file("alpha").is_file() && !m.codex_account_file("a").exists());
        assert_eq!(m.codex_active().unwrap().name, "alpha");

        // Removing the active one hands pi to the other account.
        m.codex_remove("alpha", true).unwrap();
        assert_eq!(m.codex_active().unwrap().name, "b");
        assert!(!m.codex_account_file("alpha").exists(), "purged");
        assert!(matches!(m.codex_remove("b", false), Err(Error::CannotDeleteLastActive)));

        // A plain remove keeps the login aside, and it isn't resurrected.
        m.codex_save_login("c", fake_credential("c@x.co", "plus")).unwrap();
        m.codex_remove("c", false).unwrap();
        assert!(removed_file(&m.codex_account_file("c")).is_file());
        assert!(!mgr(home.path()).codex_profiles().iter().any(|p| p.name == "c"));
    }

    #[test]
    fn fresh_credential_skips_refresh_when_unexpired() {
        let home = tempfile::tempdir().unwrap();
        let mut m = mgr(home.path());
        let c = fake_credential("a@x.co", "plus");
        m.codex_save_login("a", c.clone()).unwrap();
        assert_eq!(m.codex_fresh_credential("a").unwrap().access, c.access);
        assert!(m.codex_fresh_credential("missing").is_none());
    }

    #[test]
    fn codex_section_is_invisible_to_claude_profiles() {
        let home = tempfile::tempdir().unwrap();
        let mut m = mgr(home.path());
        m.codex_save_login("work", fake_credential("a@x.co", "plus")).unwrap();
        m.add("work", None).unwrap(); // a Claude profile with the same name is fine
        assert_eq!(m.profiles().len(), 1);
        assert_eq!(m.codex_profiles().len(), 1);
        let raw = fs::read_to_string(home.path().join(".config/accts-switcher/profiles.json")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["profiles"].as_array().unwrap().len(), 1, "Claude list untouched");
        assert!(v.get("openaiCodex").is_none(), "ChatGPT list lives in its own file");
        let codex = fs::read_to_string(home.path().join(".config/accts-switcher/openai-codex/accounts.json")).unwrap();
        assert!(codex.contains("\"work\""));
    }

    #[test]
    fn a_stale_manager_cannot_clobber_a_concurrent_sign_in() {
        // The bug this guards: pi's footer runs `usage`, which loads
        // profiles.json, spends seconds on the network, then saves — wiping a
        // ChatGPT account signed in meanwhile.
        let home = tempfile::tempdir().unwrap();
        let mut stale = mgr(home.path()); // loaded before the sign-in
        let mut other = mgr(home.path());
        other.codex_save_login("a", fake_credential("a@x.co", "plus")).unwrap();

        stale
            .save_usage_cache(crate::usage::UsageCache { fetched_at: chrono::Utc::now(), profiles: Default::default() })
            .unwrap();
        stale.set_compact(true).unwrap();
        stale.add("work", None).unwrap();

        let fresh = mgr(home.path());
        assert_eq!(fresh.codex_profiles().len(), 1, "sign-in survived the stale writers");
        assert_eq!(fresh.profiles().len(), 1);
        assert!(fresh.settings().compact);
        assert_eq!(stale.codex_profiles().len(), 1, "the stale manager caught up too");
    }

    #[test]
    fn signed_in_account_files_without_metadata_are_recovered() {
        let home = tempfile::tempdir().unwrap();
        let mut m = mgr(home.path());
        m.codex_save_login("gpt", fake_credential("a@x.co", "plus")).unwrap();
        // Lose the metadata entirely; keep the account file + pi's symlink.
        fs::remove_file(home.path().join(".config/accts-switcher/openai-codex/accounts.json")).unwrap();
        // A file with no login isn't an account.
        fs::write(home.path().join(".config/accts-switcher/openai-codex/empty.auth.json"), "{}").unwrap();

        let m = mgr(home.path());
        let names: Vec<String> = m.codex_profiles().into_iter().map(|p| p.name).collect();
        assert_eq!(names, vec!["gpt".to_string()]);
        let p = m.codex_active().expect("active again, from the symlink");
        assert_eq!(p.expected_email.as_deref(), Some("a@x.co"), "binding recovered from the token");
    }
}
