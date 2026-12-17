//! Bake a real, human-meaningful version into the binary at build time.
//!
//! The Cargo package version (`0.1.0`) never moves — it says nothing about which
//! build you're running, which made "is this machine up to date?" unanswerable
//! (and made trzq's "synced" misleading: source pulled but the binary stale).
//!
//! Resolution order, most-authoritative first:
//!   1. `ACCTS_SWITCHER_VERSION` env (or the pre-rename `CLAUDE_SWITCHER_VERSION`,
//!      which the box's nix still passes) — how nix/CI stamp the pinned release
//!      tag, since those builds see a source tarball with no git history.
//!   2. `../scripts/version` — the everyday `make install` path. That script is
//!      the one place the format lives (`vYYYY.MM.DD.N`, plus `+<n>.<sha>` past
//!      a tag), and trzq runs the *same* script for its build-freshness target,
//!      so the baked-in string and the target can't drift.
//!   3. the crate version — last resort in a bare tarball with neither.
//!
//! Exposed to the crate as `env!("ACCTS_SWITCHER_VERSION_STR")` via rustc-env.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Re-stamp when the override changes, the git position moves, or the script
    // that defines the format changes. Best-effort: these paths are absent in a
    // tarball build, which harmlessly does nothing.
    println!("cargo:rerun-if-env-changed=ACCTS_SWITCHER_VERSION");
    println!("cargo:rerun-if-env-changed=CLAUDE_SWITCHER_VERSION");
    for p in [".git/HEAD", "../.git/HEAD", "../.git/refs/tags", "../scripts/version"] {
        println!("cargo:rerun-if-changed={p}");
    }
    println!("cargo:rustc-env=ACCTS_SWITCHER_VERSION_STR={}", resolve_version());
}

fn resolve_version() -> String {
    for var in ["ACCTS_SWITCHER_VERSION", "CLAUDE_SWITCHER_VERSION"] {
        if let Ok(v) = std::env::var(var) {
            let v = v.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    if let Some(v) = repo_version() {
        return v;
    }
    format!("v{}", std::env::var("CARGO_PKG_VERSION").unwrap_or_default())
}

/// Ask the repo for its canonical version. Invoked through `sh` so a lost exec
/// bit (tarball, odd checkout) doesn't silently drop us to the crate version.
fn repo_version() -> Option<String> {
    let script: PathBuf = [&std::env::var("CARGO_MANIFEST_DIR").ok()?, "..", "scripts", "version"]
        .iter()
        .collect();
    if !script.is_file() {
        return None;
    }
    let out = Command::new("sh").arg(script).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8(out.stdout).ok()?;
    let v = v.trim();
    if v.is_empty() {
        None
    } else {
        Some(v.to_string())
    }
}
