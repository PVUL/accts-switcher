# pi-accts-switcher

A [pi](https://github.com/badlogic/pi-mono) extension for
[accts-switcher](../../switcher). It surfaces the active account inside pi and lets
you switch accounts **without leaving your session**.

Four features:

1. **Footer status** — 5-hour usage (mini bar, percent, reset countdown) on the
   right of pi's path row, so the footer stays two rows tall. By default there's
   one segment per provider, showing its active account or else its default.
   The provider this session bills is always shown, highlighted, at the right
   edge (lined up with the model below); the others are dimmed, to its left:

   ```
   ~/repos/accts-switcher (main)   paul-codex  ███░░░░░ 40% 1h 5m   paul-nhost  █░░░░░░░ 13% 3h 30m
   ↑12k ↓3k $0.412 (sub) 8.1%/200k                                            claude-opus-5-5 • high
   ```

   `/accts-switcher statusbar` (or **Status bar…** at the bottom of the picker)
   chooses which other providers show and in what order (space/enter toggles,
   `K`/`J` moves a provider up/down). Its **Mode** row switches to **active only**,
   which shows just the provider this session bills and follows the model. The
   layout is saved in `~/.config/accts-switcher/pi-statusbar.json` and applies to
   every pi window.

   As the terminal narrows, each segment drops the countdown, then the bar,
   then the percent. If space is still short, only the highlighted provider stays.

2. **`/accts-switcher`** — choose the **active** account, or select **Set
   provider default…** for a provider with multiple accounts. The picker groups
   accounts under a `claude` / `codex` heading and shows only each alias;
   ↑/↓ moves between accounts and skips the headings. Defaults are marked only
   in the **Set provider default…** picker:

   ```
   claude
     work (active)
     home
   codex
     personal
   Set provider default…
   Status bar…
   ```

   Arguments and tab completions use `claude/<name>` and `codex/<name>`.
   For example:


   - `/accts-switcher claude/work` activates Claude work.
   - `/accts-switcher default codex/personal` sets the Codex default.
   - `/accts-switcher default claude/home` saves a Claude default without
     changing the active account, switching models, or reloading.

   In this example, Claude subagents use **work** and Codex subagents use
   **personal**. Switch to Codex and new Claude subagents use **home**.
   A provider’s only account is used automatically. Without a saved default,
   the existing provider link is used. Defaults are machine-wide.

   Bare Claude names and `chatgpt/<name>` still work. Switching the active
   account selects a model on that provider and reloads for Claude. Codex
   (`openai-codex`) reads pi’s `auth.json` on each request. To enable defaults,
   install the updated binary (`make install` at the repo root) and reload pi.

3. **`/claude-login [account]`** — sign an account in (or back in) without
   leaving pi, including on a headless box over SSH. It runs `claude auth login`
   pinned to that profile's own config dir (pre-filling the profile's bound
   email), shows the sign-in link (clickable, and copied to your clipboard via
   `pbcopy` locally or OSC 52 over SSH), then asks for the code the browser
   hands back. Where the browser can reach Claude's localhost callback (your own
   Mac), the login finishes by itself and the code prompt closes. The result is
   checked with `claude auth status`, and it warns if the profile landed on a
   different account than the one it's bound to. Esc cancels without touching
   the existing login.

   - `/claude-login` with no argument opens a picker (this session's account
     first, signed-out accounts marked).
   - `/claude-login paul-nhost` signs that account in directly.
   - Needs `script(1)` for a pty (stock on macOS and Linux) and the `claude` CLI
     on `PATH`, at a usual install spot, or at `CLAUDE_SWITCHER_CLAUDE_BIN`.

4. **Account pinning** — a Claude conversation is bound to one account for its whole
   life. The first time it's pinned the extension **records the account name
   into the session** and exports `CLAUDE_SWITCHER_PIN` for the pi process, so
   every `claude-switcher-exec` the bridge spawns stays on that account. On
   every later turn — and on **resume**, even in a fresh process, on another
   machine, or after the global symlink was flipped elsewhere — the pin is
   restored *by name* from the session record rather than re-read from the live
   symlink. Without this a resumed conversation would drift onto whatever account
   happened to be active, scattering the bridge's underlying Claude Code sessions
   across profile dirs and breaking resume. Only a brand-new conversation
   captures the currently-active account; an explicit `/accts-switcher` records
   and re-pins to the new one. The account name is portable, so a session synced
   to another machine resolves to that machine's matching profile dir.

   Because the pin is exported to the pi process, `accts-switcher` itself
   reports it: `current`, `list`, and `usage` (which the footer and the agent's
   own introspection call) show the **pinned** account as active, not the global
   symlink target. So asking the agent "which account are you on?" answers with
   the account the session is bound to, even after the symlink is flipped in
   another window.

## Requirements

- [`accts-switcher`](../../switcher) installed and on `PATH` (or at `~/.local/bin`,
  `/usr/local/bin`, or `/opt/homebrew/bin`).
- pi driving Claude via
  [`pi-claude-bridge`](https://www.npmjs.com/package/@vanillagreen/pi-claude-bridge)
  with `pathToClaudeCodeExecutable` pointed at `claude-switcher-exec` (see the
  root README). The `/accts-switcher` continuity relies on that setup.

## Install

Once published to npm:

```sh
pi install npm:pi-accts-switcher
```

Or from a local checkout of this repo:

```sh
pi install ./pi-extension
```

### Local development

Symlink the source into pi's extension directory so edits take effect on
`/reload`:

```sh
ln -s "$PWD/extensions/pi-accts-switcher" ~/.pi/agent/extensions/accts-switcher
```

## Develop

```sh
npm install
npm run check   # type-check against pi's types
npm test        # picker + footer layout tests + /claude-login pty test against a fake claude (no pi required)
```

## Notes & caveats

- The footer usage data is the only network-touching path; it is best-effort and
  polls `accts-switcher usage --json` every 60s. If usage is unavailable, the
  footer falls back to showing the path across the full width.
- `setFooter` replaces pi's built-in footer wholesale, so the token/model row is
  reproduced here. If pi changes its stock footer, this may need to track it.
- Switching only takes effect between turns. `/accts-switcher` cannot hot-swap a Claude
  subprocess that is already mid-turn.
