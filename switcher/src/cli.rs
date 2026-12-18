//! Command-line surface, defined with clap's derive API.

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser, Debug)]
#[command(
    name = "accts-switcher",
    version = crate::VERSION,
    about = "Switch between multiple isolated AI subscription accounts.",
    long_about = "accts-switcher manages several Claude Code configuration directories and \
selects one with an atomic symlink at ~/.claude-switcher. Point CLAUDE_CONFIG_DIR (or the \
bundled `claude-switcher-exec` wrapper) at that symlink and every tool follows the active profile.\n\n\
Run with no arguments to open the interactive TUI."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Switch the active profile.
    Switch {
        /// Profile name to activate.
        name: String,
    },
    /// Set the provider default without changing the active account.
    Default {
        name: String,
    },
    /// Add a new profile (creates its directory if missing).
    Add {
        /// Profile name.
        name: String,
        /// Use a custom directory instead of ~/.claude-<name>.
        #[arg(long)]
        path: Option<PathBuf>,
    },
    /// Remove a profile from management.
    Remove {
        /// Profile name.
        name: String,
        /// Also delete the profile's directory from disk.
        #[arg(long)]
        purge: bool,
    },
    /// Adopt an existing Claude config directory as a profile (no copying).
    Adopt {
        /// Profile name. Defaults to a name derived from the directory
        /// (e.g. ~/.claude -> "default", ~/.claude-work -> "work").
        name: Option<String>,
        /// Directory to adopt. Defaults to ~/.claude (the standard config dir).
        #[arg(long)]
        path: Option<PathBuf>,
        /// Auto-discover and adopt every un-managed ~/.claude[-*] directory.
        #[arg(long)]
        scan: bool,
        /// Make the adopted profile active (single-profile mode only).
        #[arg(long)]
        activate: bool,
        /// Also import login state from ~/.claude.json into the profile dir
        /// (only needed when adopting the default ~/.claude; copies, never moves).
        #[arg(long)]
        migrate_state: bool,
    },
    /// Rename a profile (moves its directory if at the default location).
    Rename {
        /// Current profile name.
        old: String,
        /// New profile name.
        new: String,
    },
    /// Print the active profile.
    Current,
    /// Show per-account usage limits (queries the Anthropic usage endpoint).
    Usage {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List all profiles.
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print shell setup for pointing CLAUDE_CONFIG_DIR at the active profile.
    Env,
    /// Print shell integration for live, in-shell switching (no new terminal).
    ///
    /// Add `eval "$(accts-switcher shellenv)"` to your shell profile. It wraps
    /// the `accts-switcher` command (and its aliases) so that, after every switch, it re-resolves
    /// and re-exports CLAUDE_CONFIG_DIR in the CURRENT shell.
    Shellenv,
    /// Manage ChatGPT accounts for pi's openai-codex provider.
    ///
    /// Each account is its own pi auth file; switching re-points
    /// ~/.pi/agent/auth.json at it, and running pi sessions follow immediately.
    #[command(visible_aliases = ["chatgpt", "openai"])]
    Codex {
        #[command(subcommand)]
        command: CodexCommand,
    },
    /// Diagnose and repair your setup: adopt existing Claude dirs, activate a
    /// profile, and check sign-in + usage. Applies safe fixes automatically and
    /// guides the rest. Also runs on launch when setup looks incomplete.
    Doctor {
        /// Apply all suggested fixes without prompting.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum CodexCommand {
    /// List ChatGPT accounts.
    List {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print the active ChatGPT account.
    Current,
    /// Switch the ChatGPT account pi uses.
    Switch {
        /// Account name.
        name: String,
    },
    /// Set the provider default without changing the active account.
    Default {
        name: String,
    },
    /// Sign a ChatGPT account in (creating it if new). Re-run to sign back in.
    Login {
        /// Account name.
        name: String,
        /// Use the device-code flow (default over SSH / without a display).
        #[arg(long, conflicts_with = "browser")]
        device: bool,
        /// Use the browser flow with a localhost callback.
        #[arg(long)]
        browser: bool,
    },
    /// Adopt pi's current (non-symlink) auth.json as an account, in place.
    Adopt {
        /// Account name.
        name: String,
    },
    /// Rename a ChatGPT account.
    Rename { old: String, new: String },
    /// Stop managing a ChatGPT account.
    Remove {
        name: String,
        /// Also delete its auth file (signs it out of this machine).
        #[arg(long)]
        purge: bool,
    },
    /// Show ChatGPT usage limits (queries chatgpt.com).
    Usage {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}
