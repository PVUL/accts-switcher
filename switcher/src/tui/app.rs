//! TUI state machine, kept free of any rendering or terminal I/O so it can be
//! unit-tested in isolation.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use chrono::{DateTime, Local, Utc};

use crate::manager::Manager;
use crate::profile::{Profile, Provider};
use crate::usage::{Usage, UsageCache};

/// Per-profile usage-fetch state, updated as background lookups complete.
#[derive(Debug, Clone)]
pub enum UsageState {
    Loading,
    Ready(Usage),
    /// Live fetch failed, but we have last-known windows still valid until their
    /// reset — shown instead of "unavailable" (rendered the same as `Ready`).
    Cached(Usage),
    Unavailable,
}

/// What the user is currently doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    /// The settings menu, reached with `s`. Guards the destructive add / edit /
    /// delete actions behind an explicit step so they can't be hit by accident.
    Settings,
    /// Text entry for adding or renaming.
    Input { action: InputAction, buffer: String },
    /// Awaiting y/n confirmation for a delete.
    ConfirmDelete { name: String, provider: Provider },
    /// Awaiting y/n confirmation for re-running the sign-in on a profile.
    ConfirmRelogin { name: String, provider: Provider },
    /// A new account's name was entered; which subscription is it for?
    ChooseProvider { name: String },
    /// Shown right after adding an account: offer to launch `claude` so the
    /// user can sign the (empty) new profile in. Enter proceeds, Esc skips.
    PostAdd { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputAction {
    Add,
    Rename { from: String, provider: Provider },
}

/// A sign-in the TUI has queued to run once it has torn down and given the
/// terminal back — the OAuth flow needs the raw terminal (and a browser).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginLaunch {
    pub provider: Provider,
    pub name: String,
    /// The profile's own config dir, which `CLAUDE_CONFIG_DIR` is pinned to so
    /// the token lands in this account's slot rather than the active one's.
    pub dir: PathBuf,
    /// The account the profile is bound to, used to pre-populate the login page
    /// and to check afterwards that the right account signed in.
    pub email: Option<String>,
    pub kind: LoginKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginKind {
    /// A just-added, empty profile: a plain `claude` run walks through
    /// onboarding and the sign-in together.
    NewProfile,
    /// An existing profile: `claude auth login` — the same OAuth flow `/login`
    /// runs inside Claude Code — without starting a session first. For ChatGPT
    /// both kinds run accts-switcher's own sign-in.
    Relogin,
}

pub struct App<'m> {
    manager: &'m mut Manager,
    profiles: Vec<Profile>,
    /// Display order (profile names), fixed for the session so switching does
    /// not shuffle the list. New profiles append; removed ones drop out.
    order: Vec<String>,
    /// Selected row. Row 0 is the header "Refresh" control; profile `i` is at
    /// row `i + 1`.
    pub selected: usize,
    pub mode: Mode,
    pub status: Option<String>,
    pub should_quit: bool,
    // Background usage lookups.
    home: PathBuf,
    active_link: PathBuf,
    usage: HashMap<String, UsageState>,
    usage_tx: Sender<(String, UsageState)>,
    usage_rx: Receiver<(String, UsageState)>,
    /// When usage was last (re)fetched — drives the header timestamp, the
    /// once-per-minute manual-refresh debounce, and the auto-refresh timer.
    last_updated: DateTime<Local>,
    /// Whether usage is polled on a timer (persisted).
    auto_refresh: bool,
    /// Whether the compact, one-line-per-profile view is active (persisted).
    compact: bool,
    /// Set when the view mode changes, so the event loop can rebuild the inline
    /// viewport at the new per-profile height (its height is fixed at creation).
    view_dirty: bool,
    /// Auto-refresh interval, in seconds (from config).
    poll_interval_secs: u64,
    /// Set when a fetch batch is in progress; drives persisting the snapshot
    /// once every lookup has resolved.
    usage_persist_pending: bool,
    /// A sign-in to run after the TUI is torn down, from adding an account or
    /// from the settings menu's re-login.
    launch_login: Option<LoginLaunch>,
}

/// Minimum gap between manual usage refreshes.
const REFRESH_COOLDOWN_SECS: i64 = 30;

/// Human phrasing of an interval in seconds, e.g. 600 -> "10 min".
fn format_interval(secs: u64) -> String {
    if secs >= 3600 && secs % 3600 == 0 {
        format!("{} hr", secs / 3600)
    } else if secs >= 60 && secs % 60 == 0 {
        format!("{} min", secs / 60)
    } else if secs >= 60 {
        format!("{} min {} sec", secs / 60, secs % 60)
    } else {
        format!("{secs} sec")
    }
}

impl<'m> App<'m> {
    pub fn new(manager: &'m mut Manager) -> Self {
        let profiles = all_profiles(manager);
        let order = profiles.iter().map(Profile::key).collect();
        let home = manager.paths().home.clone();
        let active_link = manager.paths().active_link();
        let auto_refresh = manager.settings().auto_refresh;
        let compact = manager.settings().compact;
        let poll_interval_secs = manager.settings().poll_interval_secs;
        // Start on the active profile's row (profile `i` is at row `i + 1`) so
        // the cursor lands on the account in use; fall back to the Refresh
        // control at row 0 when nothing is active.
        let selected = profiles
            .iter()
            .position(|p| p.active)
            .map_or(0, |i| i + 1);
        let (usage_tx, usage_rx) = mpsc::channel();
        let mut app = App {
            manager,
            profiles,
            order,
            selected,
            mode: Mode::Normal,
            status: None,
            should_quit: false,
            home,
            active_link,
            usage: HashMap::new(),
            usage_tx,
            usage_rx,
            last_updated: Local::now(),
            auto_refresh,
            compact,
            view_dirty: false,
            poll_interval_secs,
            usage_persist_pending: false,
            launch_login: None,
        };
        app.seed_usage();
        app
    }

    /// Reuse the persisted usage snapshot if it's still within the poll window;
    /// otherwise fetch fresh. When reused, `last_updated` is set to the cached
    /// fetch time so the next auto-refresh lands exactly at the interval mark
    /// (e.g. a 9-minute-old snapshot refreshes in 1 minute for a 10-min poll).
    fn seed_usage(&mut self) {
        let fresh = self.manager.usage_cache().and_then(|c| {
            let age = Utc::now().signed_duration_since(c.fetched_at).num_seconds();
            (age >= 0 && age < self.poll_interval_secs as i64).then(|| c.clone())
        });
        match fresh {
            Some(cache) => {
                self.last_updated = cache.fetched_at.with_timezone(&Local);
                let keys: Vec<String> = self.profiles.iter().map(Profile::key).collect();
                for key in keys {
                    let state = match cache.profiles.get(&key) {
                        Some(u) => UsageState::Ready(u.clone()),
                        None => UsageState::Unavailable,
                    };
                    self.usage.insert(key, state);
                }
            }
            None => {
                let profiles = self.profiles.clone();
                for p in &profiles {
                    self.begin_usage_fetch(p);
                }
                self.usage_persist_pending = true;
            }
        }
    }

    /// Kick off a background usage lookup for a profile, if not already tracked.
    fn begin_usage_fetch(&mut self, profile: &Profile) {
        let key = profile.key();
        if self.usage.contains_key(&key) {
            return;
        }
        if !profile.exists {
            self.usage.insert(key, UsageState::Unavailable);
            return;
        }
        self.usage.insert(key.clone(), UsageState::Loading);
        let tx = self.usage_tx.clone();
        let path = profile.path.clone();
        if profile.provider == Provider::Codex {
            // The account file *is* the credential store; refresh it under pi's
            // lock if expired, then ask chatgpt.com.
            thread::spawn(move || {
                let state = crate::manager::fresh_credential_at(&path)
                    .and_then(|c| crate::codex::fetch_usage(&c))
                    .map_or(UsageState::Unavailable, UsageState::Ready);
                let _ = tx.send((key, state));
            });
            return;
        }
        let name = key;
        let home = self.home.clone();
        let link = if profile.linked {
            Some(self.active_link.clone())
        } else {
            None
        };
        thread::spawn(move || {
            let state = match crate::usage::fetch(&path, &home, link.as_deref()) {
                Some(u) => UsageState::Ready(u),
                None => UsageState::Unavailable,
            };
            let _ = tx.send((name, state));
        });
    }

    /// Drain completed usage lookups into state. Call once per UI tick. Once a
    /// fetch batch fully resolves, persist the snapshot for later sessions.
    /// Last-known windows for a profile that haven't reset yet (deterministic reset
    /// time ⇒ still accurate), for the offline / not-recently-used fallback.
    fn cached_unexpired(&self, name: &str) -> Option<crate::usage::Usage> {
        self.manager
            .usage_cache()
            .and_then(|c| c.profiles.get(name).cloned())
            .and_then(|u| u.keep_unexpired())
    }

    pub fn pump_usage(&mut self) {
        let mut changed = false;
        while let Ok((name, state)) = self.usage_rx.try_recv() {
            let state = if matches!(state, UsageState::Unavailable) {
                self.cached_unexpired(&name).map(UsageState::Cached).unwrap_or(UsageState::Unavailable)
            } else {
                state
            };
            self.usage.insert(name, state);
            changed = true;
        }
        if changed && self.usage_persist_pending && !self.is_refreshing() {
            self.persist_usage_cache();
            self.usage_persist_pending = false;
        }
    }

    fn persist_usage_cache(&mut self) {
        let profiles = self
            .usage
            .iter()
            .filter_map(|(name, st)| match st {
                UsageState::Ready(u) | UsageState::Cached(u) => Some((name.clone(), u.clone())),
                _ => None,
            })
            .collect();
        let cache = UsageCache {
            fetched_at: self.last_updated.with_timezone(&Utc),
            profiles,
        };
        let _ = self.manager.save_usage_cache(cache);
    }

    /// Usage for a profile, by [`Profile::key`].
    pub fn usage(&self, key: &str) -> Option<&UsageState> {
        self.usage.get(key)
    }

    pub fn has_multiple_accounts(&self, provider: Provider) -> bool {
        self.profiles.iter().filter(|p| p.provider == provider).nth(1).is_some()
    }

    pub fn can_set_default(&self) -> bool {
        self.selected_profile().is_some_and(|p| self.has_multiple_accounts(p.provider))
    }

    /// True while any usage lookup is still in flight.
    pub fn is_refreshing(&self) -> bool {
        self.usage.values().any(|s| matches!(s, UsageState::Loading))
    }

    /// True when at least one profile has no usable usage on screen — either the
    /// lookup failed (`Unavailable`) or it came back with no windows, which the
    /// UI shows as an empty 0% bar for both the 5h and 7d rows. Lifts the
    /// manual-refresh debounce so the user can retry right away instead of
    /// waiting a minute for data that isn't showing anyway.
    fn usage_unavailable(&self) -> bool {
        self.usage.values().any(|s| match s {
            UsageState::Unavailable => true,
            UsageState::Ready(u) | UsageState::Cached(u) => u.five_hour.is_none() && u.seven_day.is_none(),
            UsageState::Loading => false,
        })
    }

    /// Header label: "updating…" while fetching, else "updated 3:49pm".
    pub fn updated_label(&self) -> String {
        if self.is_refreshing() {
            "updating…".to_string()
        } else {
            // Show seconds so "updated" reflects the exact refresh moment rather
            // than a minute that looks up to ~1 min behind the wall clock.
            format!("updated {}", self.last_updated.format("%-I:%M:%S%P"))
        }
    }

    /// Header toggle label, e.g. "auto-refresh: on".
    pub fn auto_refresh_label(&self) -> String {
        format!("auto-refresh: {}", if self.auto_refresh { "on" } else { "off" })
    }

    /// Whether the compact, one-line-per-profile view is active.
    pub fn compact(&self) -> bool {
        self.compact
    }

    /// Toggle and persist the compact view, flagging the viewport for a rebuild
    /// at the new per-profile height.
    pub fn toggle_compact(&mut self) {
        self.compact = !self.compact;
        let _ = self.manager.set_compact(self.compact);
        self.view_dirty = true;
    }

    /// Consume the pending view-rebuild flag (set when the view mode toggles).
    pub fn take_view_dirty(&mut self) -> bool {
        std::mem::take(&mut self.view_dirty)
    }

    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    /// Whether the header control (the auto-refresh toggle) is focused.
    pub fn header_focused(&self) -> bool {
        self.selected == 0
    }

    /// Index into `profiles()` of the selected row, or `None` when the Refresh
    /// control is focused.
    pub fn selected_profile_index(&self) -> Option<usize> {
        self.selected.checked_sub(1)
    }

    pub fn selected_profile(&self) -> Option<&Profile> {
        self.selected_profile_index().and_then(|i| self.profiles.get(i))
    }

    /// Total selectable rows: the Refresh control plus every profile.
    fn row_count(&self) -> usize {
        self.profiles.len() + 1
    }

    /// Re-read profile metadata from disk (email, plan, auth, and `last_used`)
    /// while preserving the session's display order so the list doesn't
    /// reshuffle when the active profile changes or a profile is added/removed.
    fn rebuild_profiles(&mut self) {
        let fresh = all_profiles(self.manager);
        let mut ordered: Vec<Profile> = Vec::with_capacity(fresh.len());
        for key in &self.order {
            if let Some(p) = fresh.iter().find(|p| &p.key() == key) {
                ordered.push(p.clone());
            }
        }
        // Append profiles added since the session started (in manager order).
        for p in &fresh {
            if !self.order.contains(&p.key()) {
                ordered.push(p.clone());
            }
        }
        // Keep each provider's accounts together (Claude first) even when one
        // was added mid-session.
        ordered.sort_by_key(|p| p.provider != Provider::Claude);
        self.order = ordered.iter().map(Profile::key).collect();
        self.profiles = ordered;
        // Rows are 0..=profiles.len() (row 0 is Refresh); clamp if a profile
        // was removed.
        if self.selected > self.profiles.len() {
            self.selected = self.profiles.len();
        }
    }

    /// Reload after a mutation (switch/add/rename/delete): refresh metadata and
    /// start usage lookups for any profile added since the session began
    /// (`begin_usage_fetch` skips profiles already in the usage map).
    fn reload(&mut self) {
        self.rebuild_profiles();
        let profiles = self.profiles.clone();
        for p in &profiles {
            self.begin_usage_fetch(p);
        }
    }

    pub fn select_next(&mut self) {
        // Moving dismisses any transient status (e.g. the post-switch caveat).
        self.status = None;
        self.selected = (self.selected + 1) % self.row_count();
    }

    pub fn select_prev(&mut self) {
        self.status = None;
        let n = self.row_count();
        self.selected = (self.selected + n - 1) % n;
    }

    /// Enter behavior, depending on focus:
    /// - the header control: toggle auto-refresh;
    /// - a non-active profile: switch to it;
    /// - the already-active profile (e.g. a second Enter right after switching
    ///   to it): confirm and close the TUI.
    pub fn activate(&mut self) {
        if self.header_focused() {
            self.toggle_auto_refresh();
        } else if self.selected_profile().is_some_and(|p| p.active) {
            self.should_quit = true;
        } else {
            self.switch_selected();
        }
    }

    /// Toggle and persist the auto-refresh preference.
    pub fn toggle_auto_refresh(&mut self) {
        self.auto_refresh = !self.auto_refresh;
        let _ = self.manager.set_auto_refresh(self.auto_refresh);
        self.status = Some(if self.auto_refresh {
            let config = {
                let paths = self.manager.paths();
                paths.contract(&paths.metadata_file())
            };
            format!(
                "Every {} · see pollIntervalSecs in {}",
                format_interval(self.poll_interval_secs),
                config
            )
        } else {
            "Auto-refresh off".to_string()
        });
    }

    /// Manual refresh ('r'): re-fetch usage. Debounced to once every 30s while
    /// data is on screen, but the debounce is lifted whenever a profile's usage
    /// is currently unavailable (e.g. offline) so a failed lookup can be retried
    /// immediately. A successful refresh also resets the auto-refresh timer.
    pub fn manual_refresh(&mut self) {
        if !self.usage_unavailable() {
            let remaining = REFRESH_COOLDOWN_SECS
                - Local::now().signed_duration_since(self.last_updated).num_seconds();
            if remaining > 0 {
                self.status = Some(format!(
                    "Usage refreshes at most once every {REFRESH_COOLDOWN_SECS}s — try again in {remaining}s"
                ));
                return;
            }
        }
        // The header shows "updating…" → "updated <time>", so no sticky footer
        // message is needed (and a sticky one would linger after completion).
        self.status = None;
        self.do_refresh();
    }

    /// Called each UI tick: re-fetch when auto-refresh is on and the interval
    /// has elapsed. (The interval is well above the manual debounce window.)
    pub fn tick_auto_refresh(&mut self) {
        if !self.auto_refresh {
            return;
        }
        let elapsed = Local::now().signed_duration_since(self.last_updated).num_seconds();
        if elapsed >= self.poll_interval_secs as i64 {
            self.do_refresh();
        }
    }

    /// Reset usage to Loading and spawn fresh lookups; resets the poll timer
    /// and marks the snapshot for re-persisting once complete.
    fn do_refresh(&mut self) {
        self.last_updated = Local::now();
        // Re-read profile metadata (notably `last_used`) from disk alongside the
        // usage %, so an active account's "last used" advances as it's used.
        self.rebuild_profiles();
        self.usage.clear();
        let profiles = self.profiles.clone();
        for p in &profiles {
            self.begin_usage_fetch(p);
        }
        self.usage_persist_pending = true;
    }

    pub fn set_default(&mut self) {
        if !self.can_set_default() {
            self.status = Some("This provider's only account is used automatically.".into());
            return;
        }
        let Some(p) = self.selected_profile() else { return };
        let (provider, name, key, label) = (p.provider, p.name.clone(), p.key(), p.display_name());
        self.status = Some(match self.manager.set_default(provider, &name) {
            Ok(()) => format!("Default → {label}"),
            Err(e) => format!("Error: {e}"),
        });
        self.reload();
        self.select_by_key(&key);
    }

    pub fn switch_selected(&mut self) {
        let Some(p) = self.selected_profile() else { return };
        let (provider, name, label) = (p.provider, p.name.clone(), p.display_name());
        let result = match provider {
            Provider::Claude => self.manager.switch(&name),
            Provider::Codex => self.manager.codex_switch(&name),
        };
        match result {
            // The symlink is repointed immediately, but Claude sessions/shells
            // that captured the old account at launch won't follow it — hence
            // the caveat. It stays until the user moves (select_next/prev clear
            // it). pi re-reads auth.json per request, so ChatGPT just follows.
            Ok(()) => {
                self.status = Some(match provider {
                    Provider::Claude => {
                        format!("Switched to {label} — relaunch Claude or start a new session.")
                    }
                    Provider::Codex => format!("Switched to {label} — pi uses it from its next request."),
                })
            }
            Err(e) => self.status = Some(format!("Error: {e}")),
        }
        self.reload();
        // The list reorders (active moves to the top); keep the highlight on
        // the profile we just switched to rather than a fixed row index.
        self.select_by_key(&crate::profile::profile_key(provider, &name));
    }

    fn select_by_key(&mut self, key: &str) {
        if let Some(idx) = self.profiles.iter().position(|p| p.key() == key) {
            self.selected = idx + 1;
        }
    }

    pub fn open_settings(&mut self) {
        self.mode = Mode::Settings;
    }

    /// From the settings menu: offer to re-run the Claude sign-in for the
    /// selected profile — the fix for a wrong account, an expired token, or a
    /// profile that was never signed in. Confirmed first, since it replaces
    /// whatever credentials that account currently holds.
    pub fn begin_relogin(&mut self) {
        let Some(p) = self.selected_profile() else {
            self.status = Some("Select an account to sign in.".to_string());
            return;
        };
        if !p.exists && p.provider == Provider::Claude {
            self.status = Some(format!("'{}' has no directory — run doctor first.", p.name));
            return;
        }
        self.mode = Mode::ConfirmRelogin { name: p.name.clone(), provider: p.provider };
    }

    /// Confirmed: queue the sign-in and close the TUI so the flow owns the
    /// terminal. The active profile is deliberately left alone — the token is
    /// keyed to the profile's own directory, so re-logging an account in doesn't
    /// mean switching to it.
    pub fn confirm_relogin(&mut self) {
        let Mode::ConfirmRelogin { name, provider } = self.mode.clone() else {
            return;
        };
        self.mode = Mode::Normal;
        let Some(p) = self.profiles.iter().find(|p| p.provider == provider && p.name == name) else {
            return;
        };
        self.launch_login = Some(LoginLaunch {
            provider,
            name,
            // The bound account first: when a profile is signed into the wrong
            // one, the account we want back is the bound one, not the live one.
            email: p.expected_email.clone().or_else(|| p.email.clone()),
            dir: p.path.clone(),
            kind: LoginKind::Relogin,
        });
        self.should_quit = true;
    }

    pub fn begin_add(&mut self) {
        self.mode = Mode::Input {
            action: InputAction::Add,
            buffer: String::new(),
        };
    }

    pub fn begin_rename(&mut self) {
        if let Some(p) = self.selected_profile() {
            self.mode = Mode::Input {
                action: InputAction::Rename { from: p.name.clone(), provider: p.provider },
                buffer: p.name.clone(),
            };
        }
    }

    pub fn begin_delete(&mut self) {
        if let Some(p) = self.selected_profile() {
            self.mode = Mode::ConfirmDelete { name: p.name.clone(), provider: p.provider };
        }
    }

    pub fn cancel(&mut self) {
        self.mode = Mode::Normal;
    }

    pub fn input_push(&mut self, c: char) {
        if let Mode::Input { buffer, .. } = &mut self.mode {
            buffer.push(c);
        }
    }

    pub fn input_backspace(&mut self) {
        if let Mode::Input { buffer, .. } = &mut self.mode {
            buffer.pop();
        }
    }

    /// Commit the active input (Enter pressed).
    pub fn commit_input(&mut self) {
        let Mode::Input { action, buffer } = self.mode.clone() else {
            return;
        };
        let name = buffer.trim().to_string();
        match action {
            // Validate now (keeping the input open on a bad name); which
            // subscription it's for is asked next.
            InputAction::Add => match crate::profile::validate_name(&name) {
                Ok(()) => {
                    self.status = None;
                    self.mode = Mode::ChooseProvider { name };
                }
                Err(e) => self.status = Some(format!("Error: {e}")),
            },
            InputAction::Rename { from, provider } => {
                let result = match provider {
                    Provider::Claude => self.manager.rename(&from, &name),
                    Provider::Codex => self.manager.codex_rename(&from, &name),
                };
                match result {
                    Ok(()) => {
                        self.status = Some(format!("Renamed to '{name}'."));
                        self.mode = Mode::Normal;
                        self.reload();
                        self.select_by_key(&crate::profile::profile_key(provider, &name));
                    }
                    // Keep the input open so the user can fix the name.
                    Err(e) => self.status = Some(format!("Error: {e}")),
                }
            }
        }
    }

    /// Answer the "which subscription?" prompt for a new account.
    ///
    /// Claude: create the profile dir now and offer to run `claude` (as
    /// before). ChatGPT: an account without a login is meaningless, so nothing
    /// is created yet — the TUI closes and runs the sign-in, which creates the
    /// account on success.
    pub fn choose_add_provider(&mut self, provider: Provider) {
        let Mode::ChooseProvider { name } = self.mode.clone() else {
            return;
        };
        match provider {
            Provider::Claude => match self.manager.add(&name, None) {
                Ok(_) => {
                    self.reload();
                    self.select_by_key(&name);
                    // A fresh profile has no login state; offer to run `claude`
                    // so the user can sign it in right away.
                    self.status = Some(format!(
                        "Added '{name}'. Press Enter to sign in with Claude (Esc to skip)."
                    ));
                    self.mode = Mode::PostAdd { name };
                }
                Err(e) => {
                    self.status = Some(format!("Error: {e}"));
                    self.mode = Mode::Normal;
                }
            },
            Provider::Codex => {
                if self.profiles.iter().any(|p| p.provider == Provider::Codex && p.name == name) {
                    self.status = Some(format!("Error: a Codex account named '{name}' already exists"));
                    self.mode = Mode::Normal;
                    return;
                }
                self.launch_login = Some(LoginLaunch {
                    provider,
                    dir: self.manager.codex_account_file(&name),
                    name,
                    email: None,
                    kind: LoginKind::NewProfile,
                });
                self.mode = Mode::Normal;
                self.should_quit = true;
            }
        }
    }

    /// From the post-add prompt: activate the new account and record its config
    /// dir so the terminal can launch `claude` (a sign-in) once the TUI closes.
    pub fn continue_to_login(&mut self) {
        let Mode::PostAdd { name } = self.mode.clone() else {
            return;
        };
        // Make the new account active so the sign-in lands on it and it becomes
        // what this terminal uses next; then hand its dir to the launcher.
        let _ = self.manager.switch(&name);
        self.reload();
        if let Some(p) = self.profiles.iter().find(|p| p.provider == Provider::Claude && p.name == name) {
            self.launch_login = Some(LoginLaunch {
                provider: Provider::Claude,
                name,
                dir: p.path.clone(),
                email: None,
                kind: LoginKind::NewProfile,
            });
        }
        self.mode = Mode::Normal;
        self.should_quit = true;
    }

    /// Dismiss the post-add prompt without signing in, leaving the previously
    /// active account in place.
    pub fn skip_login(&mut self) {
        self.mode = Mode::Normal;
        self.status = None;
    }

    /// Take the pending sign-in, if any. Consumed by the terminal after the TUI
    /// is torn down.
    pub fn take_launch_login(&mut self) -> Option<LoginLaunch> {
        self.launch_login.take()
    }

    /// Confirm a pending delete (does not purge the directory).
    pub fn confirm_delete(&mut self) {
        let Mode::ConfirmDelete { name, provider } = self.mode.clone() else {
            return;
        };
        let result = match provider {
            Provider::Claude => self.manager.remove(&name, false),
            Provider::Codex => self.manager.codex_remove(&name, false),
        };
        match result {
            Ok(()) => {
                let kept = if provider == Provider::Claude { "directory" } else { "login" };
                self.status = Some(format!("Removed '{name}' ({kept} kept)."));
            }
            Err(e) => self.status = Some(format!("Error: {e}")),
        }
        self.mode = Mode::Normal;
        self.reload();
    }
}

/// Claude accounts, then ChatGPT accounts, each in the manager's display order.
fn all_profiles(manager: &Manager) -> Vec<Profile> {
    let mut all = manager.profiles();
    all.extend(manager.codex_profiles());
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Paths;
    use tempfile::tempdir;

    fn manager(dir: &std::path::Path) -> Manager {
        let paths = Paths::with_roots(dir.join("home"), dir.join("cfg"));
        std::fs::create_dir_all(&paths.home).unwrap();
        Manager::load(paths).unwrap()
    }

    #[test]
    fn add_switch_rename_delete_flow() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);

        // Add via input.
        app.begin_add();
        for c in "work".chars() {
            app.input_push(c);
        }
        app.commit_input();
        app.choose_add_provider(Provider::Claude);
        assert_eq!(app.profiles().len(), 1);
        assert!(app.profiles()[0].active, "first profile auto-activates");

        // Add a second one.
        app.begin_add();
        for c in "personal".chars() {
            app.input_push(c);
        }
        app.commit_input();
        app.choose_add_provider(Provider::Claude);
        assert_eq!(app.profiles().len(), 2);

        // Navigate and switch (row 0 is Refresh, so profiles start at row 1).
        app.selected = app.profiles().iter().position(|p| p.name == "personal").unwrap() + 1;
        app.switch_selected();
        assert!(app.profiles().iter().find(|p| p.name == "personal").unwrap().active);

        // Rename selected.
        app.begin_rename();
        app.input_backspace();
        app.input_push('X');
        app.commit_input();
        app.choose_add_provider(Provider::Claude); // personal -> personaX
        assert!(app.profiles().iter().any(|p| p.name == "personaX"));

        // Delete (kept dir).
        app.selected = app.profiles().iter().position(|p| p.name == "work").unwrap() + 1;
        app.begin_delete();
        app.confirm_delete();
        assert_eq!(app.profiles().len(), 1);
    }

    #[test]
    fn adding_offers_login_and_enter_launches_it() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);

        app.begin_add();
        for c in "work".chars() {
            app.input_push(c);
        }
        app.commit_input();
        app.choose_add_provider(Provider::Claude);

        // The add lands in the post-add prompt, not straight back to Normal.
        assert!(matches!(app.mode, Mode::PostAdd { .. }));
        assert!(app.take_launch_login().is_none(), "nothing to launch until Enter");

        // Enter activates the new account and queues its dir for a sign-in.
        app.continue_to_login();
        assert!(app.should_quit, "proceeding to login closes the TUI");
        assert!(app.profiles().iter().find(|p| p.name == "work").unwrap().active);
        let launch = app.take_launch_login().expect("login dir queued");
        assert_eq!(launch.dir, app.profiles().iter().find(|p| p.name == "work").unwrap().path);
        assert_eq!(launch.kind, LoginKind::NewProfile, "a fresh profile runs plain `claude`");
    }

    #[test]
    fn relogin_confirms_then_queues_the_flow_without_switching() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);
        for name in ["work", "personal"] {
            app.begin_add();
            for ch in name.chars() {
                app.input_push(ch);
            }
            app.commit_input();
        app.choose_add_provider(Provider::Claude);
            app.skip_login();
        }
        // Bind "personal" to an account so the login page can be pre-populated.
        std::fs::write(
            app.profiles().iter().find(|p| p.name == "personal").unwrap().path.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"paul@nhost.io"}}"#,
        )
        .unwrap();
        app.reload(); // re-reads the accounts from disk
        app.selected = app.profiles().iter().position(|p| p.name == "personal").unwrap() + 1;

        // Asking for a re-login prompts first and queues nothing yet.
        app.begin_relogin();
        assert_eq!(app.mode, Mode::ConfirmRelogin { name: "personal".to_string(), provider: Provider::Claude });
        assert!(app.take_launch_login().is_none(), "nothing queued until confirmed");

        app.confirm_relogin();
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.should_quit, "the flow needs the terminal, so the TUI closes");
        let launch = app.take_launch_login().expect("relogin queued");
        assert_eq!(launch.kind, LoginKind::Relogin);
        assert_eq!(launch.name, "personal");
        assert_eq!(launch.email.as_deref(), Some("paul@nhost.io"));
        // "work" auto-activated as the first profile and stays active: a
        // re-login writes to the profile's own dir, so it must not switch.
        assert!(app.profiles().iter().find(|p| p.name == "work").unwrap().active);
        assert!(!app.profiles().iter().find(|p| p.name == "personal").unwrap().active);
    }

    #[test]
    fn relogin_needs_a_selected_profile() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);
        app.begin_add();
        for ch in "work".chars() {
            app.input_push(ch);
        }
        app.commit_input();
        app.choose_add_provider(Provider::Claude);
        app.skip_login();

        // On the header row there's no account to sign in.
        app.open_settings();
        app.selected = 0;
        app.begin_relogin();
        assert_eq!(app.mode, Mode::Settings, "stays in the settings menu");
        assert!(app.status.as_deref().unwrap().contains("Select an account"));
        assert!(app.take_launch_login().is_none());
    }

    #[test]
    fn skipping_login_returns_to_normal_without_launching() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);

        // Add a second account so the skip can't be masked by first-add auto-activation.
        for name in ["work", "personal"] {
            app.begin_add();
            for c in name.chars() {
                app.input_push(c);
            }
            app.commit_input();
        app.choose_add_provider(Provider::Claude);
            if name == "work" {
                app.continue_to_login();
                app.should_quit = false;
                let _ = app.take_launch_login();
            }
        }

        // "work" is active from its sign-in; skipping "personal" leaves it that way.
        app.skip_login();
        assert_eq!(app.mode, Mode::Normal);
        assert!(!app.should_quit);
        assert!(app.take_launch_login().is_none(), "skip queues no launch");
        assert!(app.profiles().iter().find(|p| p.name == "work").unwrap().active);
        assert!(!app.profiles().iter().find(|p| p.name == "personal").unwrap().active);
    }

    #[test]
    fn second_enter_after_switch_closes_the_tui() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);
        for name in ["work", "personal"] {
            app.begin_add();
            for ch in name.chars() {
                app.input_push(ch);
            }
            app.commit_input();
        app.choose_add_provider(Provider::Claude);
        }

        // Select the non-active profile: the first Enter switches to it.
        app.selected = app.profiles().iter().position(|p| p.name == "personal").unwrap() + 1;
        assert!(!app.selected_profile().unwrap().active);
        app.activate();
        assert!(app.selected_profile().unwrap().active, "first Enter switches");
        assert!(!app.should_quit, "first Enter does not close");

        // A second Enter, now on the active profile, closes the TUI.
        app.activate();
        assert!(app.should_quit, "second Enter on the active profile closes");
    }

    #[test]
    fn opens_focused_on_the_active_profile() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        {
            let mut app = App::new(&mut mgr);
            for name in ["a", "b", "c"] {
                app.begin_add();
                for ch in name.chars() {
                    app.input_push(ch);
                }
                app.commit_input();
        app.choose_add_provider(Provider::Claude);
            }
            // Make "b" the active profile.
            app.selected = app.profiles().iter().position(|p| p.name == "b").unwrap() + 1;
            app.switch_selected();
        }
        // A freshly opened TUI lands on the active profile, not the Refresh row.
        let app = App::new(&mut mgr);
        assert!(!app.header_focused());
        assert_eq!(app.selected_profile().unwrap().name, "b");
    }

    #[test]
    fn order_is_stable_across_switch() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);
        for name in ["a", "b", "c"] {
            app.begin_add();
            for ch in name.chars() {
                app.input_push(ch);
            }
            app.commit_input();
        app.choose_add_provider(Provider::Claude);
        }
        let before: Vec<String> = app.profiles().iter().map(|p| p.name.clone()).collect();

        // Switching must not reshuffle the rows within the session.
        app.selected = app.profiles().iter().position(|p| p.name == "c").unwrap() + 1;
        app.switch_selected();
        let after: Vec<String> = app.profiles().iter().map(|p| p.name.clone()).collect();
        assert_eq!(before, after, "order changed after switch");
        // The highlight follows the profile we switched to.
        assert_eq!(app.selected_profile().unwrap().name, "c");
        assert!(app.selected_profile().unwrap().active);
    }

    #[test]
    fn header_toggles_auto_refresh_and_persists() {
        let dir = tempdir().unwrap();
        {
            let mut mgr = manager(dir.path());
            let mut app = App::new(&mut mgr);
            app.begin_add();
            for ch in "solo".chars() {
                app.input_push(ch);
            }
            app.commit_input();
        app.choose_add_provider(Provider::Claude);

            // Focus starts on the header toggle; no profile is selected there.
            app.selected = 0;
            assert!(app.header_focused());
            assert!(app.selected_profile().is_none());
            assert_eq!(app.auto_refresh_label(), "auto-refresh: off");

            // Enter toggles auto-refresh on.
            app.activate();
            assert_eq!(app.auto_refresh_label(), "auto-refresh: on");
        }
        // Persisted across a reload.
        let mut mgr = manager(dir.path());
        assert!(mgr.settings().auto_refresh);
        let app = App::new(&mut mgr);
        assert_eq!(app.auto_refresh_label(), "auto-refresh: on");
    }

    #[test]
    fn toggle_compact_persists_and_flags_a_rebuild() {
        let dir = tempdir().unwrap();
        {
            let mut mgr = manager(dir.path());
            let mut app = App::new(&mut mgr);
            assert!(!app.compact(), "defaults to the full view");

            app.toggle_compact();
            assert!(app.compact());
            // Toggling asks the event loop to rebuild the (fixed-height) viewport.
            assert!(app.take_view_dirty());
            assert!(!app.take_view_dirty(), "the flag is consumed once");
        }
        // Persisted across a reload.
        let mut mgr = manager(dir.path());
        assert!(mgr.settings().compact);
        assert!(App::new(&mut mgr).compact());
    }

    #[test]
    fn interval_phrasing() {
        assert_eq!(format_interval(600), "10 min");
        assert_eq!(format_interval(60), "1 min");
        assert_eq!(format_interval(3600), "1 hr");
        assert_eq!(format_interval(90), "1 min 30 sec");
        assert_eq!(format_interval(30), "30 sec");
    }

    #[test]
    fn reuses_fresh_usage_cache() {
        use crate::usage::Window;
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        mgr.add("work", None).unwrap();
        // A snapshot from 2 minutes ago (well within the default 10-min window).
        let cache = UsageCache {
            fetched_at: Utc::now() - chrono::Duration::seconds(120),
            profiles: HashMap::from([(
                "work".to_string(),
                Usage {
                    five_hour: Some(Window { utilization: 42.0, resets_at: None, window_secs: None }),
                    seven_day: None,
                    seven_day_opus: None,
                },
            )]),
        };
        mgr.save_usage_cache(cache).unwrap();

        // Opening reuses the cache instead of fetching.
        let app = App::new(&mut mgr);
        match app.usage("work") {
            Some(UsageState::Ready(u)) => {
                assert_eq!(u.five_hour.as_ref().unwrap().utilization, 42.0)
            }
            other => panic!("expected cached Ready, got {other:?}"),
        }
    }

    #[test]
    fn manual_refresh_is_debounced() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);
        app.begin_add();
        for ch in "solo".chars() {
            app.input_push(ch);
        }
        app.commit_input();
        app.choose_add_provider(Provider::Claude);

        // Just-loaded data is fresh, so a manual refresh is rate-limited.
        app.manual_refresh();
        assert!(
            app.status.as_deref().unwrap().contains("try again in"),
            "got {:?}",
            app.status
        );

        // Navigation wraps over [header, solo].
        app.selected = 0;
        assert!(app.header_focused());
        app.select_next();
        assert_eq!(app.selected_profile().unwrap().name, "solo");
        app.select_next();
        assert!(app.header_focused());
    }

    #[test]
    fn unavailable_usage_bypasses_the_refresh_cooldown() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);
        app.begin_add();
        for ch in "solo".chars() {
            app.input_push(ch);
        }
        app.commit_input();
        app.choose_add_provider(Provider::Claude);

        // A lookup that succeeded but returned no windows renders as an empty
        // 0% bar for both rows — there's nothing to protect, so it should bypass
        // too.
        app.usage.insert(
            "solo".to_string(),
            UsageState::Ready(Usage { five_hour: None, seven_day: None, seven_day_opus: None }),
        );
        app.manual_refresh();
        assert!(
            !app.status.as_deref().unwrap_or_default().contains("try again in"),
            "empty (0%) usage should bypass the cooldown, got {:?}",
            app.status
        );
        assert!(matches!(app.usage("solo"), Some(UsageState::Loading)));

        // A failed lookup (e.g. offline) bypasses the cooldown as well.
        app.usage.insert("solo".to_string(), UsageState::Unavailable);
        app.manual_refresh();
        assert!(
            !app.status.as_deref().unwrap_or_default().contains("try again in"),
            "unavailable usage should bypass the cooldown, got {:?}",
            app.status
        );
        // ...and it kicks off a fresh lookup (state resets to Loading).
        assert!(matches!(app.usage("solo"), Some(UsageState::Loading)));
    }

    #[test]
    fn invalid_name_keeps_input_open() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);
        app.begin_add();
        app.input_push('b');
        app.input_push('a');
        app.input_push('d');
        app.input_push('/');
        app.commit_input();
        app.choose_add_provider(Provider::Claude);
        assert!(matches!(app.mode, Mode::Input { .. }), "stays in input on error");
        assert!(app.status.as_deref().unwrap().starts_with("Error"));
    }

    fn seed_codex(mgr: &mut Manager, name: &str, email: &str) {
        mgr.codex_save_login(name, crate::codex::tests::fake_credential(email, "plus")).unwrap();
    }

    #[test]
    fn codex_accounts_list_after_claude_and_switch_independently() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        std::env::remove_var("PI_CODING_AGENT_DIR");
        mgr.add("work", None).unwrap();
        mgr.add("personal", None).unwrap();
        seed_codex(&mut mgr, "gpt-a", "a@x.co");
        seed_codex(&mut mgr, "gpt-b", "b@x.co");

        let mut app = App::new(&mut mgr);
        assert!(app.can_set_default());
        let providers: Vec<Provider> = app.profiles().iter().map(|p| p.provider).collect();
        assert_eq!(providers, vec![Provider::Claude, Provider::Claude, Provider::Codex, Provider::Codex]);

        let find = |app: &App, n: &str| app.profiles().iter().find(|p| p.name == n).unwrap().clone();
        let active_count = |app: &App| app.profiles().iter().filter(|p| p.active).count();
        assert!(find(&app, "work").active, "Claude is primary by default");
        assert_eq!(active_count(&app), 1);

        // Switching to ChatGPT makes it the one active account; Claude's link
        // stays in place (secondary, for subagents) but is no longer active.
        app.selected = app.profiles().iter().position(|p| p.name == "gpt-b").unwrap() + 1;
        app.switch_selected();
        assert!(find(&app, "gpt-b").active && !find(&app, "gpt-a").linked);
        let work = find(&app, "work");
        assert!(work.linked && !work.active, "Claude stays linked but secondary");
        assert_eq!(active_count(&app), 1, "exactly one active account");
        assert!(app.status.as_deref().unwrap().contains("gpt-b (Codex Plus)"));
        assert_eq!(app.selected_profile().unwrap().name, "gpt-b", "highlight follows the switch");

        // Switching back to a Claude profile flips primary back.
        app.selected = app.profiles().iter().position(|p| p.name == "personal").unwrap() + 1;
        app.switch_selected();
        assert!(find(&app, "personal").active);
        let gpt = find(&app, "gpt-b");
        assert!(gpt.linked && !gpt.active, "ChatGPT stays linked but secondary");
        assert_eq!(active_count(&app), 1);
    }

    #[test]
    fn default_key_preserves_active_provider_and_selection() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        std::env::remove_var("PI_CODING_AGENT_DIR");
        mgr.add("work", None).unwrap();
        mgr.add("personal", None).unwrap();
        seed_codex(&mut mgr, "work", "a@x.co");
        seed_codex(&mut mgr, "personal", "b@x.co");
        let mut app = App::new(&mut mgr);
        let key = KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE);

        app.select_by_key("personal");
        super::super::handle_key(&mut app, key);
        assert!(!app.selected_profile().unwrap().linked);
        assert!(app.selected_profile().unwrap().is_default);
        app.select_by_key(&crate::profile::profile_key(Provider::Codex, "personal"));
        super::super::handle_key(&mut app, key);
        assert_eq!(app.status.as_deref(), Some("Default → personal (Codex Plus)"));
        let selected = app.selected_profile().unwrap();
        assert!(selected.linked && !selected.active);
        assert_eq!(selected.display_name(), "personal (Codex Plus)");
        assert!(app.profiles().iter().any(|p| p.active && p.provider == Provider::Claude && p.name == "work"));

        app.activate();
        app.select_by_key("personal");
        assert!(app.selected_profile().unwrap().linked);
        assert!(app.profiles().iter().any(|p| p.active && p.provider == Provider::Codex && p.name == "personal"));
        assert_eq!(app.profiles().iter().filter(|p| p.linked).count(), 2);
    }

    #[test]
    fn adding_a_chatgpt_account_queues_sign_in_without_creating_it() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        mgr.add("work", None).unwrap();
        let mut app = App::new(&mut mgr);

        app.begin_add();
        for c in "plus".chars() {
            app.input_push(c);
        }
        app.commit_input();
        assert_eq!(app.mode, Mode::ChooseProvider { name: "plus".into() });
        app.choose_add_provider(Provider::Codex);
        assert!(app.should_quit, "sign-in needs the terminal");
        let launch = app.take_launch_login().unwrap();
        assert_eq!((launch.provider, launch.name.as_str()), (Provider::Codex, "plus"));
        assert!(!app.profiles().iter().any(|p| p.provider == Provider::Codex), "created only on success");
    }

    #[test]
    fn invalid_add_name_is_caught_before_the_provider_prompt() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        let mut app = App::new(&mut mgr);
        app.begin_add();
        for c in "bad name".chars() {
            app.input_push(c);
        }
        app.commit_input();
        assert!(matches!(app.mode, Mode::Input { .. }));
    }

    #[test]
    fn chatgpt_relogin_and_delete_dispatch_by_provider() {
        let dir = tempdir().unwrap();
        let mut mgr = manager(dir.path());
        mgr.add("work", None).unwrap();
        seed_codex(&mut mgr, "gpt-a", "a@x.co");
        seed_codex(&mut mgr, "gpt-b", "b@x.co");
        let mut app = App::new(&mut mgr);

        app.selected = app.profiles().iter().position(|p| p.name == "gpt-a").unwrap() + 1;
        app.begin_relogin();
        assert_eq!(app.mode, Mode::ConfirmRelogin { name: "gpt-a".into(), provider: Provider::Codex });
        app.confirm_relogin();
        let launch = app.take_launch_login().unwrap();
        assert_eq!(launch.provider, Provider::Codex);
        assert_eq!(launch.email.as_deref(), Some("a@x.co"));
        app.should_quit = false;

        app.selected = app.profiles().iter().position(|p| p.name == "gpt-b").unwrap() + 1;
        app.begin_delete();
        app.confirm_delete();
        assert!(!app.profiles().iter().any(|p| p.name == "gpt-b"));
        assert!(app.profiles().iter().any(|p| p.name == "work"), "Claude profile untouched");
    }
}
