/**
 * accts-switcher pi extension (formerly pi-claude-switcher).
 *
 * Five features:
 *  1. Footer status — 5-hour usage on the footer's path row: by default one
 *     segment per provider (its active account, else its default), the one this
 *     session bills highlighted and the rest dimmed. `/accts-switcher statusbar`
 *     (or "Status bar…" in the picker) picks which providers show, their order,
 *     or an "active only" mode that follows the session's model.
 *  2. /accts-switcher [default] [account] (alias /claude-switcher) — switch accounts or set a provider default
 *     (claude/<name> or codex/<name>); only active account switches change the model.
 *  3. /claude-login [account] — sign an account in (or back in) from inside pi,
 *     including on a headless box: shows the sign-in link, takes the pasted code
 *     (see login.ts for the pty plumbing).
 *  4. Account pinning — pin this session to one account so every bridge
 *     child-exec stays on it (via CLAUDE_SWITCHER_PIN), even if the symlink is
 *     flipped elsewhere; otherwise the bridge's underlying Claude Code sessions
 *     scatter across profile dirs and resume breaks. The account is *recorded
 *     into the session* the first time it's pinned and restored by name on
 *     every later turn/resume — so a resumed conversation keeps its own account
 *     instead of following whatever the symlink points at now.
 *  5. Codex (pi's openai-codex provider) — the footer shows the active Codex
 *     account + its primary window whenever the current model is an openai-codex
 *     one, and /accts-switcher lists Codex accounts as `codex/<name>`. A
 *     Codex switch just re-points ~/.pi/agent/auth.json (pi re-reads it per
 *     request), so it needs no reload and no pin.
 *
 * Shows the account name without its provider on the RIGHT side of the footer's path row
 * (row 1), above the model — so the status section stays 2 rows tall:
 *
 *   ~/repos/foo (main)                        paul-nhost  ██░░░░░░ 13% 3h 30m
 *   ↑12k ↓3k $0.412 (sub) 8.1%/200k    claude-opus-4-8 • high
 *
 * The account segment degrades gracefully as width tightens: it drops the
 * reset countdown, then the bar, keeping at least the account name.
 *
 * Data comes from `accts-switcher usage --json` (the active entry's 5-hour
 * window). It is the only network-touching path and is entirely best-effort:
 * if the binary is missing or usage is unavailable, the footer simply falls
 * back to showing the path across the full width.
 *
 * setFooter replaces pi's built-in footer, so row 2 (token stats + model) is
 * reproduced here to match the stock look.
 */

import type { AssistantMessage } from "@mariozechner/pi-ai";
import type { ExtensionAPI, ExtensionCommandContext, ExtensionContext, Theme } from "@mariozechner/pi-coding-agent";
import { truncateToWidth, visibleWidth } from "@mariozechner/pi-tui";
import { execFile, spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, readlinkSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { promisify } from "node:util";
import { authStatus, type LoginSession, resolveClaudeBinary, startLogin } from "./login.ts";

const execFileAsync = promisify(execFile);

// --- accts-switcher binary resolution -------------------------------------

// pi's PATH may not include ~/.local/bin (install.sh's default), so probe the
// common install locations before falling back to a bare PATH lookup. The
// pre-rename `claude-switcher` name is accepted too, so a machine that hasn't
// reinstalled yet (or the box, whose nix still ships that name) keeps working.
function resolveSwitcherBinary(): string {
	const dirs = [join(homedir(), ".local", "bin"), "/usr/local/bin", "/opt/homebrew/bin", "/run/current-system/sw/bin"];
	for (const name of ["accts-switcher", "claude-switcher"]) {
		for (const dir of dirs) {
			const c = join(dir, name);
			if (existsSync(c)) return c;
		}
	}
	return "accts-switcher"; // rely on PATH
}

/** Home root for the switcher's symlinks (honours the pre-rename env name). */
function switcherHome(): string {
	return process.env.ACCTS_SWITCHER_HOME || process.env.CLAUDE_SWITCHER_HOME || homedir();
}

const SWITCHER_BIN = resolveSwitcherBinary();

// --- Usage snapshot --------------------------------------------------------

interface AccountSnapshot {
	name: string;
	/** 5-hour window utilization percent (0-100), or undefined if unavailable. */
	utilization?: number;
	/** ISO timestamp the 5-hour window resets, or undefined if unavailable. */
	resetsAt?: string;
}

let snapshot: AccountSnapshot | null = null;
let fetchInFlight = false;
// A refresh asked for while one is running: the running one may have read the
// state from before a change (e.g. a new provider default), so run again after.
let refetch = false;
let requestRender: (() => void) | null = null;
// The account this session is pinned to. Drives both the footer/usage display
// and the CLAUDE_SWITCHER_PIN env, so the shown account matches the one the
// bridge actually runs on. Null until the first pin resolves.
let pinnedAccountName: string | null = null;

interface RawUsageEntry {
	active?: boolean;
	/** Linked for its provider (active or default). Absent from older binaries. */
	linked?: boolean;
	name?: string;
	fiveHour?: { utilization?: number; resetsAt?: string } | null;
}

/**
 * Only ONE account is active across Claude + ChatGPT (`active`). The other
 * provider still has a `linked` account — what its symlink points at, used by
 * e.g. a subagent on that provider. Footer/pin need the linked account of a
 * given provider; older binaries without `linked` only know `active`.
 */
function isLinked(e: { active?: boolean; linked?: boolean }): boolean {
	return e.linked ?? e.active ?? false;
}

// --- Main-session model follows the active account ------------------------
//
// Switching to an account must also move THIS session onto that provider:
// switching to a ChatGPT account while the session runs a Claude model would
// otherwise mark ChatGPT active while every turn still bills Claude. We switch
// to the last model used on that provider (remembered across sessions), else a
// default. Only interactive sessions record it, so subagents picking other
// models never overwrite the main session's choice.

/** pi's Claude provider (settings' default). */
const CLAUDE_PROVIDER = "claude-bridge";
const CLAUDE_FALLBACK_MODEL = "claude-opus-5-5";
const CODEX_FALLBACK_MODEL = "gpt-6.3-astra";

type ProviderKind = "claude" | "codex";
const PROVIDER_ORDER: ProviderKind[] = ["claude", "codex"];

function configFile(name: string): string {
	const base = process.env.XDG_CONFIG_HOME || join(homedir(), ".config");
	return join(base, "accts-switcher", name);
}

// --- Status bar layout ------------------------------------------------------
//
// "providers" (default): one usage segment per shown provider, in the saved
// order — the provider's active account, else its default. The provider THIS
// session bills is always shown, highlighted, at the right edge; the others
// are dimmed. "active": only the
// provider this session bills (follows the model, so it's never stale).

type StatusMode = "providers" | "active";
interface StatusBarConfig {
	mode: StatusMode;
	/** Every known provider, in display order. */
	providers: { kind: ProviderKind; show: boolean }[];
}

function statusBarFile(): string {
	return configFile("pi-statusbar.json");
}

/** Keep known providers in their saved order; append new ones (shown). */
function normalizeStatusBar(raw: unknown): StatusBarConfig {
	const o = (raw && typeof raw === "object" ? raw : {}) as { mode?: unknown; providers?: unknown };
	const providers: StatusBarConfig["providers"] = [];
	for (const p of Array.isArray(o.providers) ? o.providers : []) {
		const kind = (p as { kind?: unknown })?.kind as ProviderKind;
		if (PROVIDER_ORDER.includes(kind) && !providers.some((q) => q.kind === kind)) {
			providers.push({ kind, show: (p as { show?: unknown }).show !== false });
		}
	}
	for (const kind of PROVIDER_ORDER) if (!providers.some((p) => p.kind === kind)) providers.push({ kind, show: true });
	return { mode: o.mode === "active" ? "active" : "providers", providers };
}

function readStatusBar(): StatusBarConfig {
	try {
		return normalizeStatusBar(JSON.parse(readFileSync(statusBarFile(), "utf8")));
	} catch {
		return normalizeStatusBar(undefined);
	}
}

let statusBar = readStatusBar();

function saveStatusBar(): void {
	try {
		const file = statusBarFile();
		mkdirSync(join(file, ".."), { recursive: true });
		writeFileSync(file, `${JSON.stringify(statusBar, null, 2)}\n`);
	} catch {
		// best-effort: the layout still applies to this session
	}
}

interface LastModels {
	claude?: string; // "provider/modelId"
	codex?: string;
}

function lastModelsFile(): string {
	return configFile("pi-last-models.json");
}

function readLastModels(): LastModels {
	try {
		const parsed: unknown = JSON.parse(readFileSync(lastModelsFile(), "utf8"));
		if (!parsed || typeof parsed !== "object") return {};
		const o = parsed as Record<string, unknown>;
		return {
			claude: typeof o.claude === "string" ? o.claude : undefined,
			codex: typeof o.codex === "string" ? o.codex : undefined,
		};
	} catch {
		return {};
	}
}

function rememberModel(kind: ProviderKind, provider: string, id: string): void {
	const all = readLastModels();
	const ref = `${provider}/${id}`;
	if (all[kind] === ref) return;
	all[kind] = ref;
	try {
		const file = lastModelsFile();
		mkdirSync(join(file, ".."), { recursive: true });
		writeFileSync(file, `${JSON.stringify(all, null, 2)}\n`);
	} catch {
		// best-effort: a failed write just means the default is used next time
	}
}

/** Which account kind a model bills, if it's one we manage. */
function kindOf(provider: string | undefined): ProviderKind | undefined {
	if (provider === CODEX_PROVIDER) return "codex";
	if (provider === CLAUDE_PROVIDER) return "claude";
	return undefined;
}

/** pi's configured default model (settings.json), used as the Claude fallback. */
function settingsDefault(): { provider?: string; model?: string } {
	try {
		const dir = process.env.PI_CODING_AGENT_DIR || join(homedir(), ".pi", "agent");
		const s = JSON.parse(readFileSync(join(dir, "settings.json"), "utf8")) as Record<string, unknown>;
		return {
			provider: typeof s.defaultProvider === "string" ? s.defaultProvider : undefined,
			model: typeof s.defaultModel === "string" ? s.defaultModel : undefined,
		};
	} catch {
		return {};
	}
}

/**
 * Put the session on a model of `kind`, unless it's already on one. Returns a
 * short note for the switch message ("model → …"), or an error string.
 */
async function ensureSessionModel(
	pi: ExtensionAPI,
	ctx: ExtensionContext,
	kind: ProviderKind,
): Promise<{ note?: string; error?: string }> {
	if (kindOf(ctx.model?.provider) === kind) return {};
	const reg = ctx.modelRegistry;
	const candidates: Array<[string, string]> = [];
	const last = readLastModels()[kind];
	if (last) {
		const slash = last.indexOf("/");
		if (slash > 0) candidates.push([last.slice(0, slash), last.slice(slash + 1)]);
	}
	if (kind === "codex") {
		candidates.push([CODEX_PROVIDER, CODEX_FALLBACK_MODEL]);
	} else {
		const d = settingsDefault();
		if (d.provider === CLAUDE_PROVIDER && d.model) candidates.push([CLAUDE_PROVIDER, d.model]);
		candidates.push([CLAUDE_PROVIDER, CLAUDE_FALLBACK_MODEL]);
	}
	let model = candidates.map(([p, id]) => reg.find(p, id)).find((m) => m !== undefined);
	// Last resort: any available model of that provider.
	model ??= reg.getAvailable().find((m) => kindOf(m.provider) === kind);
	if (!model) return { error: `no ${kind === "codex" ? "Codex" : "Claude"} model available` };
	const ok = await pi.setModel(model);
	if (!ok) return { error: `couldn't switch the model to ${model.provider}/${model.id} (not signed in?)` };
	return { note: `model → ${model.id}` };
}

function isDefault(e: Account): boolean {
	return e.default ?? (!!e.linked && !e.active);
}

function stateSuffix(e: Account): string {
	const preferred = isDefault(e);
	if (e.active) return preferred ? " (active, default)" : " (active)";
	return preferred ? " (default)" : "";
}

// --- ChatGPT (openai-codex) usage -----------------------------------------

/** pi's provider id for ChatGPT-subscription models. */
const CODEX_PROVIDER = "openai-codex";

let codexSnapshot: AccountSnapshot | null = null;
let codexFetchInFlight = false;
let codexRefetch = false;
// Whether the footer last rendered Codex usage (an openai-codex model, or the
// codex provider shown in the status bar). ChatGPT usage is only polled while
// that's true, so sessions that never show it never hit chatgpt.com.
let showingCodex = false;

function refreshCodexUsage(): void {
	if (codexFetchInFlight) {
		codexRefetch = true;
		return;
	}
	codexFetchInFlight = true;
	execFile(SWITCHER_BIN, ["codex", "usage", "--json"], { timeout: 12000 }, (err, stdout) => {
		codexFetchInFlight = false;
		if (codexRefetch) {
			codexRefetch = false;
			refreshCodexUsage(); // this result may predate the change; use the next one
			return;
		}
		if (err) return; // older binary without `codex`, or offline: keep what we had
		try {
			const list = JSON.parse(stdout) as RawUsageEntry[];
			const entry = Array.isArray(list) ? list.find(isLinked) : undefined;
			codexSnapshot = entry?.name
				? {
						name: entry.name,
						utilization:
							typeof entry.fiveHour?.utilization === "number" ? entry.fiveHour.utilization : undefined,
						resetsAt: entry.fiveHour?.resetsAt,
					}
				: null;
			requestRender?.();
		} catch {
			// Malformed JSON — keep the prior snapshot.
		}
	});
}

/** Poll tick: Claude always (as before), ChatGPT only while it's on screen. */
function refreshAllUsage(): void {
	statusBar = readStatusBar(); // another window may have changed the layout
	refreshUsage();
	if (showingCodex) refreshCodexUsage();
}

interface CodexAccount {
	name: string;
	default?: boolean;
	active: boolean;
	linked?: boolean;
	email?: string;
	plan?: string;
}

async function listCodexAccounts(): Promise<CodexAccount[]> {
	try {
		const { stdout } = await execFileAsync(SWITCHER_BIN, ["codex", "list", "--json"], { timeout: 8000 });
		const parsed = JSON.parse(stdout) as CodexAccount[];
		return Array.isArray(parsed) ? parsed : [];
	} catch {
		return []; // older binary without `codex`
	}
}

function refreshUsage(): void {
	if (fetchInFlight) {
		refetch = true;
		return;
	}
	fetchInFlight = true;
	execFile(SWITCHER_BIN, ["usage", "--json"], { timeout: 8000 }, (err, stdout) => {
		fetchInFlight = false;
		if (refetch) {
			refetch = false;
			refreshUsage(); // this result may predate the change; use the next one
			return;
		}
		if (err) return; // best-effort: leave the last snapshot in place
		try {
			const entries = JSON.parse(stdout) as RawUsageEntry[];
			const list = Array.isArray(entries) ? entries : [];
			// Show the account this session is pinned to, not whatever the global
			// symlink points at — otherwise a resumed conversation would display a
			// different account than it runs on. Fall back to the active account when
			// there's no pin yet (or it isn't present on this machine).
			const entry =
				(pinnedAccountName && list.find((e) => e.name === pinnedAccountName)) || list.find(isLinked);
			if (entry?.name) {
				snapshot = {
					name: entry.name,
					utilization:
						typeof entry.fiveHour?.utilization === "number" ? entry.fiveHour.utilization : undefined,
					resetsAt: entry.fiveHour?.resetsAt,
				};
				requestRender?.();
			}
		} catch {
			// Malformed JSON — ignore, keep prior snapshot.
		}
	});
}

// --- Account list + switching ---------------------------------------------

interface Account {
	name: string;
	default?: boolean;
	active: boolean;
	linked?: boolean;
	email?: string;
	/** The email the profile is bound to (what it *should* be signed in as). */
	expectedEmail?: string;
	authenticated?: boolean;
	/** Config directory, possibly `~`-prefixed (e.g. `~/.claude-work`). */
	path?: string;
}

// Keep the provider with the raw name: Claude and Codex can both have "work".
interface SwitchAccount extends Account {
	kind: ProviderKind;
	value: string;
	label: string;
	description?: string;
}

async function switchAccounts(): Promise<SwitchAccount[]> {
	const [claude, codex] = await Promise.all([listAccounts(), listCodexAccounts()]);
	function item(kind: ProviderKind, account: Account, description = account.email): SwitchAccount {
		const value = `${kind}/${account.name}`;
		return { ...account, kind, value, label: value + stateSuffix(account), description };
	}
	return [
		...claude.map((a) => item("claude", a)),
		...codex.map((a) => item("codex", a, [a.email, a.plan && `Codex ${a.plan}`].filter(Boolean).join(" · "))),
	];
}

// A provider with only one account already uses it automatically.
function defaultChoices(accounts: SwitchAccount[]): SwitchAccount[] {
	return accounts.filter((a) => accounts.some((b) => a.kind === b.kind && a !== b));
}

// Continue accepting bare Claude names (including "default") and the old ChatGPT prefix.
function accountRef(input: string): string {
	return input.includes("/") ? input.replace(/^chatgpt\//, "codex/") : `claude/${input}`;
}

const DEFAULT_OPTION = "Set provider default…";
const STATUS_OPTION = "Status bar…";
const STATUS_ARG = "statusbar";

/**
 * Edit the status bar layout in place: mode (per provider / active only) and,
 * per provider, whether it's shown and where. Every change is saved and the
 * footer re-renders immediately; esc closes.
 */
async function editStatusBar(ctx: ExtensionCommandContext): Promise<void> {
	statusBar = readStatusBar();
	await ctx.ui.custom<null>((tui, theme, kb, done) => {
		let cursor = 0; // 0 = mode row, 1.. = providers
		const rowCount = () => 1 + statusBar.providers.length;
		const changed = () => {
			saveStatusBar();
			requestRender?.();
			tui.requestRender();
		};
		const move = (delta: number) => {
			cursor = Math.max(0, Math.min(rowCount() - 1, cursor + delta));
			tui.requestRender();
		};
		const reorder = (delta: number) => {
			const i = cursor - 1;
			const j = i + delta;
			const list = statusBar.providers;
			if (i < 0 || j < 0 || j >= list.length) return;
			[list[i], list[j]] = [list[j], list[i]];
			cursor += delta;
			changed();
		};
		const toggle = () => {
			if (cursor === 0) statusBar.mode = statusBar.mode === "active" ? "providers" : "active";
			else {
				const p = statusBar.providers[cursor - 1];
				if (p) p.show = !p.show;
			}
			changed();
		};
		return {
			render(width: number): string[] {
				const border = theme.fg("border", "─".repeat(Math.max(1, width)));
				const perProvider = statusBar.mode === "providers";
				const row = (i: number, text: string, muted = false) =>
					i === cursor ? ` ${theme.fg("accent", `→ ${text}`)}` : `   ${theme.fg(muted ? "dim" : "text", text)}`;
				const lines = [border, "", ` ${theme.fg("accent", theme.bold("Status bar"))}`, ""];
				lines.push(row(0, `Mode: ${perProvider ? "per provider" : "active only (follows the model)"}`));
				lines.push(`   ${theme.fg("muted", theme.bold("providers (in order)"))}`);
				statusBar.providers.forEach((p, i) => {
					lines.push(row(i + 1, `  [${p.show ? "x" : " "}] ${p.kind}`, !perProvider));
				});
				lines.push(
					"",
					` ${theme.fg("dim", "Each provider shows its active account, else its default; the one this session uses is always shown, highlighted, on the right.")}`,
					` ${theme.fg("dim", "↑↓ navigate  enter/space toggle  K/J move up/down  esc done")}`,
					"",
					border,
				);
				return lines.map((l) => truncateToWidth(l, width));
			},
			invalidate() {},
			handleInput(data: string) {
				if (data === "K") reorder(-1);
				else if (data === "J") reorder(1);
				else if (kb.matches(data, "tui.select.up") || data === "k") move(-1);
				else if (kb.matches(data, "tui.select.down") || data === "j") move(1);
				else if (kb.matches(data, "tui.select.confirm") || data === "\n" || data === " ") toggle();
				else if (kb.matches(data, "tui.select.cancel")) done(null);
			},
		};
	});
}

/** A picker row: a non-selectable heading, or a selectable item. */
type PickerRow<T> = { heading: string } | { label: string; value: T; indent?: boolean };

/**
 * Like ctx.ui.select, but with non-selectable headings: ↑/↓ skip over them, so
 * only items can be picked. Items under a heading are indented by 2 spaces.
 */
async function groupedSelect<T>(
	ctx: ExtensionCommandContext,
	title: string,
	rows: PickerRow<T>[],
): Promise<T | undefined> {
	const selectable = rows.flatMap((r, i) => ("heading" in r ? [] : [i]));
	if (!selectable.length) return undefined;
	const result = await ctx.ui.custom<{ value: T } | null>((tui, theme, kb, done) => {
		let cursor = 0; // index into `selectable`
		const move = (delta: number) => {
			cursor = Math.max(0, Math.min(selectable.length - 1, cursor + delta));
			tui.requestRender();
		};
		return {
			render(width: number): string[] {
				const border = theme.fg("border", "─".repeat(Math.max(1, width)));
				const lines = [border, "", ` ${theme.fg("accent", theme.bold(title))}`, ""];
				rows.forEach((row, i) => {
					if ("heading" in row) {
						lines.push(`   ${theme.fg("muted", theme.bold(row.heading))}`);
						return;
					}
					const text = (row.indent ? "  " : "") + row.label;
					lines.push(
						i === selectable[cursor]
							? ` ${theme.fg("accent", `→ ${text}`)}`
							: `   ${theme.fg("text", text)}`,
					);
				});
				lines.push("", ` ${theme.fg("dim", "↑↓ navigate  enter select  esc cancel")}`, "", border);
				return lines.map((l) => truncateToWidth(l, width));
			},
			invalidate() {},
			handleInput(data: string) {
				if (kb.matches(data, "tui.select.up") || data === "k") move(-1);
				else if (kb.matches(data, "tui.select.down") || data === "j") move(1);
				else if (kb.matches(data, "tui.select.confirm") || data === "\n") {
					const row = rows[selectable[cursor]];
					if (row && !("heading" in row)) done({ value: row.value });
				} else if (kb.matches(data, "tui.select.cancel")) done(null);
			},
		};
	});
	return result?.value;
}

/** Accounts grouped under a provider heading, showing just the alias. */
function accountRows(accounts: SwitchAccount[], label: (a: SwitchAccount) => string): PickerRow<SwitchAccount>[] {
	const rows: PickerRow<SwitchAccount>[] = [];
	for (const kind of PROVIDER_ORDER) {
		const group = accounts.filter((a) => a.kind === kind);
		if (!group.length) continue;
		rows.push({ heading: kind });
		for (const a of group) rows.push({ label: label(a), value: a, indent: true });
	}
	return rows;
}

async function pickSwitchAccount(ctx: ExtensionCommandContext, args: string) {
	accountsCache = null; // another window may have changed the active account or defaults
	const accounts = await switchAccounts();
	if (!accounts.length) {
		ctx.ui.notify("No accts-switcher accounts found (is accts-switcher installed?)", "error");
		return;
	}

	const input = args.trim();
	if (input === STATUS_ARG && !accounts.some((a) => a.value === accountRef(input))) {
		await editStatusBar(ctx);
		return;
	}
	if (input) {
		const match = /^default\s+(.+)$/.exec(input);
		const ref = accountRef(match?.[1] ?? input);
		const target = accounts.find((a) => a.value === ref);
		if (!target) {
			ctx.ui.notify(`Unknown account: ${ref}`, "error");
			return;
		}
		return { target, setDefault: !!match };
	}

	const choices = defaultChoices(accounts);
	// The switch list shows only the alias (+ active marker); defaults matter only when setting one.
	const rows: PickerRow<SwitchAccount | typeof DEFAULT_OPTION | typeof STATUS_OPTION>[] = accountRows(
		accounts,
		(a) => (a.active ? `${a.name} (active)` : a.name),
	);
	if (choices.length) rows.push({ label: DEFAULT_OPTION, value: DEFAULT_OPTION });
	rows.push({ label: STATUS_OPTION, value: STATUS_OPTION });
	const picked = await groupedSelect(ctx, "Switch active account", rows);
	if (!picked) return;
	if (picked === STATUS_OPTION) {
		await editStatusBar(ctx);
		return;
	}
	if (picked !== DEFAULT_OPTION) return { target: picked, setDefault: false };
	const target = await groupedSelect(
		ctx,
		"Set provider default (active account takes precedence)",
		accountRows(choices, (a) => (isDefault(a) ? `${a.name} (default)` : a.name)),
	);
	return target && { target, setDefault: true };
}

let accountsCache: { at: number; accounts: Account[] } | null = null;
const ACCOUNTS_TTL_MS = 5000;

async function listAccounts(): Promise<Account[]> {
	if (accountsCache && Date.now() - accountsCache.at < ACCOUNTS_TTL_MS) return accountsCache.accounts;
	try {
		const { stdout } = await execFileAsync(SWITCHER_BIN, ["list", "--json"], { timeout: 8000 });
		const parsed = JSON.parse(stdout) as Account[];
		const accounts = Array.isArray(parsed) ? parsed : [];
		accountsCache = { at: Date.now(), accounts };
		return accounts;
	} catch {
		return accountsCache?.accounts ?? [];
	}
}

/**
 * The resolved directory the ~/.claude-switcher symlink currently points at.
 * Mirrors claude-switcher-exec: read the link target, falling back to the link
 * path itself. Used to re-point the *running* pi process at the new account so
 * the bridge reads/writes its session JSONL under the right profile dir.
 */
function resolveActiveConfigDir(): string {
	const link = join(switcherHome(), ".claude-switcher");
	try {
		return readlinkSync(link);
	} catch {
		return link;
	}
}

// Custom session entry that records which account a conversation belongs to.
// Persisted (not sent to the LLM) so it survives reloads and cross-machine
// resumes; we store the account *name* (portable) rather than an absolute dir.
// Kept under its pre-rename name: existing sessions already carry entries of
// this type, and renaming it would make resumed conversations lose their pin.
const PIN_ENTRY_TYPE = "claude-switcher/pinned-account";
interface PinData {
	account: string;
}

/** The account name this session recorded for itself (latest wins), if any. */
function recordedAccount(ctx: ExtensionContext): string | undefined {
	const entries = ctx.sessionManager.getEntries();
	for (let i = entries.length - 1; i >= 0; i--) {
		const e = entries[i] as { type?: string; customType?: string; data?: PinData };
		if (e.type === "custom" && e.customType === PIN_ENTRY_TYPE && e.data?.account) return e.data.account;
	}
	return undefined;
}

function expandHome(p: string): string {
	const home = switcherHome();
	if (p === "~") return home;
	if (p.startsWith("~/")) return join(home, p.slice(2));
	return p;
}

/** Resolve an account name to its config dir on THIS machine, or undefined. */
async function dirForAccount(name: string): Promise<string | undefined> {
	const acc = (await listAccounts()).find((a) => a.name === name);
	return acc?.path ? expandHome(acc.path) : undefined;
}

/** Point this pi process — and every exec it spawns — at `dir`. */
function applyPin(dir: string): void {
	process.env.CLAUDE_SWITCHER_PIN = dir;
	process.env.CLAUDE_CONFIG_DIR = dir;
}

/**
 * Pin the session to ONE account for the whole conversation.
 *
 * A conversation records its account the first time it is pinned; every later
 * turn — and every resume, even on another machine or after the global symlink
 * was flipped elsewhere — restores THAT account by name rather than following
 * the live symlink. Following the symlink on resume was the bug: a resumed
 * conversation would drift onto whatever account happened to be active,
 * scattering the bridge's underlying Claude Code sessions across profile dirs
 * and breaking resume.
 *
 * Only a brand-new conversation (nothing recorded) captures the currently
 * active account and records it. An explicit /accts-switcher switch re-records
 * via `recordPin`.
 */
async function restoreOrCapturePin(pi: ExtensionAPI, ctx: ExtensionContext): Promise<void> {
	try {
		const recorded = recordedAccount(ctx);
		if (recorded) {
			const dir = await dirForAccount(recorded);
			if (dir) {
				pinnedAccountName = recorded;
				applyPin(dir);
				return;
			}
			// Recorded account isn't present on this machine — fall through so the
			// session still runs, but DON'T overwrite the record: a later resume on
			// the right machine must still restore the real owner.
		}
		const active = (await listAccounts()).find(isLinked);
		if (active?.path) {
			pinnedAccountName = active.name;
			applyPin(expandHome(active.path));
			if (!recorded) pi.appendEntry<PinData>(PIN_ENTRY_TYPE, { account: active.name });
			return;
		}
		// No account info at all — follow the live symlink as a last resort.
		applyPin(resolveActiveConfigDir());
	} catch {
		applyPin(resolveActiveConfigDir());
	}
}

/** Record + apply a specific account (an explicit /accts-switcher switch). */
async function recordPin(pi: ExtensionAPI, name: string): Promise<void> {
	pinnedAccountName = name;
	applyPin((await dirForAccount(name)) ?? resolveActiveConfigDir());
	pi.appendEntry<PinData>(PIN_ENTRY_TYPE, { account: name });
}

// A Codex session must not pass a previous Claude conversation's pin to
// Claude subagents. Let the wrapper resolve the live provider default on
// each new launch. Keep the recorded pin for a return to Claude.
function followClaudeLink(): void {
	if (process.env.CLAUDE_SWITCHER_PIN) accountsCache = null;
	delete process.env.CLAUDE_SWITCHER_PIN;
	process.env.CLAUDE_CONFIG_DIR = resolveActiveConfigDir();
	pinnedAccountName = null;
}

// Coalesces the session_start + before_agent_start calls that fire close
// together so we don't resolve (and record) the pin twice. `force` re-resolves
// even when a (possibly stale) pin is already set, which session_start needs
// because the session identity may have just changed; before_agent_start only
// fills an unset pin.
let pinning: Promise<void> | null = null;
function schedulePin(pi: ExtensionAPI, ctx: ExtensionContext, force: boolean): Promise<void> {
	if (ctx.model?.provider === CODEX_PROVIDER) {
		followClaudeLink();
		return Promise.resolve();
	}
	if (!force && process.env.CLAUDE_SWITCHER_PIN) return Promise.resolve();
	if (!pinning) {
		pinning = restoreOrCapturePin(pi, ctx).finally(() => {
			pinning = null;
		});
	}
	return pinning;
}

// --- Formatting helpers ----------------------------------------------------

const BAR_WIDTH = 8;

/** "3h 30m" style countdown from an ISO reset timestamp. */
function formatReset(resetsAt: string): string | undefined {
	const ms = Date.parse(resetsAt) - Date.now();
	if (Number.isNaN(ms)) return undefined;
	const secs = Math.floor(ms / 1000);
	if (secs <= 0) return "resetting";
	const d = Math.floor(secs / 86_400);
	const h = Math.floor((secs % 86_400) / 3600);
	const m = Math.floor((secs % 3600) / 60);
	if (d > 0) return `${d}d ${h}h`;
	if (h > 0) return `${h}h ${m}m`;
	return `${m}m`;
}

function utilizationColor(pct: number): "success" | "warning" | "error" {
	if (pct >= 90) return "error";
	if (pct >= 70) return "warning";
	return "success";
}

/**
 * Build the account segment at progressively shorter tiers, richest first.
 * `theme` is applied so callers can measure width with visibleWidth (ANSI is
 * ignored by that helper, matching pi's own footer math).
 *
 * `active` marks the provider this session bills: its name is in the normal
 * text color and the bar/percentage carry the threshold color. Other shown
 * providers are dimmed entirely, so the active one stands out at a glance.
 */
function buildAccountTiers(theme: Theme, snap: AccountSnapshot, active = true): string[] {
	const nameOnly = theme.fg(active ? "text" : "dim", snap.name);

	if (typeof snap.utilization !== "number") {
		// Signed in but usage not available (expired token / offline / no data).
		return [`${nameOnly} ${theme.fg("dim", "usage n/a")}`, nameOnly];
	}

	const pct = Math.round(snap.utilization);
	const color = active ? utilizationColor(snap.utilization) : "dim";
	const filled = Math.min(BAR_WIDTH, Math.max(0, Math.round((snap.utilization / 100) * BAR_WIDTH)));
	const bar = theme.fg(color, "█".repeat(filled)) + theme.fg("dim", "░".repeat(BAR_WIDTH - filled));
	const pctStr = theme.fg(color, `${pct}%`);
	const reset = snap.resetsAt ? formatReset(snap.resetsAt) : undefined;

	const noBar = `${nameOnly} ${pctStr}`;
	const noReset = `${nameOnly}  ${bar} ${pctStr}`;
	if (!reset) return [noReset, noBar, nameOnly];

	// Just the countdown (e.g. "3h 30m") — no "resets in" wording, to stay tight.
	const withReset = `${noReset} ${theme.fg("dim", reset)}`;
	return [withReset, noReset, noBar, nameOnly];
}

const SEGMENT_GAP = "   ";

/**
 * Tiers for several provider segments side by side: every segment shrinks one
 * level at a time (richest first); once all are at their shortest, the other
 * providers drop out so the active one still fits.
 */
function combineTiers(segments: { tiers: string[]; active: boolean }[]): string[] {
	if (segments.length <= 1) return segments[0]?.tiers ?? [];
	const levels = Math.max(...segments.map((s) => s.tiers.length));
	const combined: string[] = [];
	for (let i = 0; i < levels; i++) {
		combined.push(segments.map((s) => s.tiers[Math.min(i, s.tiers.length - 1)]).join(SEGMENT_GAP));
	}
	const active = segments.find((s) => s.active);
	return active ? [...combined, ...active.tiers] : combined;
}

function formatTokens(count: number): string {
	if (count < 1000) return count.toString();
	if (count < 10_000) return `${(count / 1000).toFixed(1)}k`;
	if (count < 1_000_000) return `${Math.round(count / 1000)}k`;
	if (count < 10_000_000) return `${(count / 1_000_000).toFixed(1)}M`;
	return `${Math.round(count / 1_000_000)}M`;
}

function sanitizeStatusText(text: string): string {
	return text.replace(/[\r\n\t]/g, " ").replace(/ +/g, " ").trim();
}

// --- Reload ----------------------------------------------------------------

const RELOAD_WIDGET_KEY = "accts-switcher-reload";

/**
 * Reload immediately after a switch, showing a brief "reloading…" widget so the
 * screen doesn't look frozen while the session rebuilds.
 *
 * There is deliberately no artificial pre-reload countdown: the reload itself
 * already takes a visible beat, and stacking a fixed delay on top of it just
 * doubles the wait. The widget is a static hint that the reload owns; it is
 * torn down with the old session runtime when reload swaps in a fresh one.
 *
 * In non-interactive contexts (no widgets) it degrades to a plain reload.
 */
async function switchThenReload(ctx: ExtensionCommandContext, name: string): Promise<void> {
	if (ctx.hasUI) {
		ctx.ui.setWidget(RELOAD_WIDGET_KEY, [`Switched to ${name} — reloading…`]);
	}
	await ctx.reload();
}

// --- Footer factory --------------------------------------------------------

function installFooter(pi: ExtensionAPI, ctx: ExtensionContext): void {
	if (!ctx.hasUI) return;

	ctx.ui.setFooter((tui, theme, footerData) => {
		requestRender = () => tui.requestRender();
		const unsub = footerData.onBranchChange(() => tui.requestRender());
		refreshUsage();

		return {
			dispose() {
				unsub();
				requestRender = null;
			},
			invalidate() {},
			render(width: number): string[] {
				// ---- Row 1: path (left) + account (right) ----
				let pwd = ctx.sessionManager.getCwd();
				const home = process.env.HOME || process.env.USERPROFILE;
				if (home && pwd.startsWith(home)) pwd = `~${pwd.slice(home.length)}`;
				const branch = footerData.getGitBranch();
				if (branch) pwd = `${pwd} (${branch})`;
				const sessionName = ctx.sessionManager.getSessionName();
				if (sessionName) pwd = `${pwd} • ${sessionName}`;

				// The provider this session bills: Codex for openai-codex models,
				// Claude otherwise. "active" mode shows only it; "providers" mode
				// shows each enabled provider (its active account, else its
				// default) in the saved order, highlighting the billing one. The
				// billing provider is always shown (even if hidden), at the right edge
				// above the model.
				const current: ProviderKind = ctx.model?.provider === CODEX_PROVIDER ? "codex" : "claude";
				const others =
					statusBar.mode === "active"
						? []
						: statusBar.providers.filter((p) => p.show && p.kind !== current).map((p) => p.kind);
				const kinds = [...others, current];
				const wantCodex = kinds.includes("codex");
				if (wantCodex && !showingCodex) refreshCodexUsage(); // first render showing Codex
				showingCodex = wantCodex;
				const segments = kinds.flatMap((kind) => {
					const snap = kind === "codex" ? codexSnapshot : snapshot;
					const active = kind === current;
					return snap ? [{ tiers: buildAccountTiers(theme, snap, active), active }] : [];
				});

				let pwdLine: string;
				if (segments.length) {
					const tiers = combineTiers(segments);
					const GAP = 2;
					const pwdW = visibleWidth(pwd);
					// Pick the richest account tier that fits beside at least a
					// minimally-truncated path (8 cols), so the account never
					// swallows the whole line.
					let account = tiers[tiers.length - 1];
					for (const tier of tiers) {
						if (visibleWidth(tier) + GAP + Math.min(pwdW, 8) <= width) {
							account = tier;
							break;
						}
					}
					const accountW = visibleWidth(account);
					if (accountW >= width) {
						// Terminal too narrow for both — show the account alone.
						pwdLine = truncateToWidth(account, width);
					} else {
						const pwdAvail = width - accountW - GAP;
						// Skip the "..." ellipsis when there isn't room for it (it would
						// otherwise overflow the line and corrupt the TUI row).
						const ellipsis = pwdAvail >= 4 ? theme.fg("dim", "...") : "";
						const pwdShown = truncateToWidth(theme.fg("dim", pwd), pwdAvail, ellipsis);
						const pad = Math.max(GAP, width - visibleWidth(pwdShown) - accountW);
						pwdLine = truncateToWidth(pwdShown + " ".repeat(pad) + account, width);
					}
				} else {
					pwdLine = truncateToWidth(theme.fg("dim", pwd), width, theme.fg("dim", "..."));
				}

				// ---- Row 2: token stats (left) + model (right) ----
				let totalInput = 0,
					totalOutput = 0,
					totalCacheRead = 0,
					totalCacheWrite = 0,
					totalCost = 0;
				for (const entry of ctx.sessionManager.getEntries()) {
					if (entry.type === "message" && entry.message.role === "assistant") {
						const m = entry.message as AssistantMessage;
						totalInput += m.usage.input;
						totalOutput += m.usage.output;
						totalCacheRead += m.usage.cacheRead;
						totalCacheWrite += m.usage.cacheWrite;
						totalCost += m.usage.cost.total;
					}
				}

				const contextUsage = ctx.getContextUsage();
				const contextWindow = contextUsage?.contextWindow ?? ctx.model?.contextWindow ?? 0;
				const contextPercentValue = contextUsage?.percent ?? 0;
				const contextPercent = contextUsage?.percent != null ? contextPercentValue.toFixed(1) : "?";

				const statsParts: string[] = [];
				if (totalInput) statsParts.push(`↑${formatTokens(totalInput)}`);
				if (totalOutput) statsParts.push(`↓${formatTokens(totalOutput)}`);
				if (totalCacheRead) statsParts.push(`R${formatTokens(totalCacheRead)}`);
				if (totalCacheWrite) statsParts.push(`W${formatTokens(totalCacheWrite)}`);
				const usingSub = ctx.model ? ctx.modelRegistry.isUsingOAuth(ctx.model) : false;
				if (totalCost || usingSub) statsParts.push(`$${totalCost.toFixed(3)}${usingSub ? " (sub)" : ""}`);
				const ctxDisplay =
					contextPercent === "?"
						? `?/${formatTokens(contextWindow)}`
						: `${contextPercent}%/${formatTokens(contextWindow)}`;
				statsParts.push(
					contextPercentValue > 90
						? theme.fg("error", ctxDisplay)
						: contextPercentValue > 70
							? theme.fg("warning", ctxDisplay)
							: ctxDisplay,
				);

				let statsLeft = statsParts.join(" ");
				let statsLeftWidth = visibleWidth(statsLeft);
				if (statsLeftWidth > width) {
					statsLeft = truncateToWidth(statsLeft, width, "...");
					statsLeftWidth = visibleWidth(statsLeft);
				}

				const modelName = ctx.model?.id || "no-model";
				let right = modelName;
				if (ctx.model?.reasoning) {
					const level = pi.getThinkingLevel?.() || "off";
					right = level === "off" ? `${modelName} • thinking off` : `${modelName} • ${level}`;
				}
				const rightWidth = visibleWidth(right);
				const minPad = 2;
				let statsLine: string;
				if (statsLeftWidth + minPad + rightWidth <= width) {
					statsLine = statsLeft + " ".repeat(width - statsLeftWidth - rightWidth) + right;
				} else {
					const availRight = width - statsLeftWidth - minPad;
					if (availRight > 0) {
						const tr = truncateToWidth(right, availRight, "");
						statsLine = statsLeft + " ".repeat(Math.max(0, width - statsLeftWidth - visibleWidth(tr))) + tr;
					} else {
						statsLine = statsLeft;
					}
				}
				// Dim the whole stats line; statsLeft may embed a colored context %
				// (which resets), so dim the two halves independently like pi does.
				const dimStatsLine = theme.fg("dim", statsLeft) + theme.fg("dim", statsLine.slice(statsLeft.length));

				const lines = [pwdLine, dimStatsLine];

				// ---- Optional row 3+: other extensions' statuses ----
				const statuses = footerData.getExtensionStatuses();
				if (statuses.size > 0) {
					const line = Array.from(statuses.entries())
						.sort(([a], [b]) => a.localeCompare(b))
						.map(([, t]) => sanitizeStatusText(t))
						.join(" ");
					lines.push(truncateToWidth(line, width, theme.fg("dim", "...")));
				}
				return lines;
			},
		};
	});
}

// --- Stream-idle watchdog headroom -----------------------------------------
//
// The bridge's first-output watchdog (described below) fires after
// CLAUDE_BRIDGE_STREAM_IDLE_TIMEOUT of silence and ends the turn with a
// *retryable* error. Pi retries — and the retry TEARS DOWN the in-flight query,
// orphaning every tool result that hadn't been delivered back yet. Those holes
// are permanent: the assistant's tool_use blocks lose their matching
// tool_result, so on every later session rebuild the bridge re-pairs them with
// synthetic "[no tool result recorded]" blocks and re-reports the loss as an
// error — once per rebuild, for the rest of the conversation's life. One stall
// therefore becomes a banner that never stops.
//
// The stock 90s is well inside normal upstream slowness for a long turn, so
// give the watchdog real headroom before it declares a stall. A genuine stall
// still gets caught — it just costs 5m instead of 90s, and the auto-continue
// below then resumes it unattended.
//
// Tunable: export CLAUDE_BRIDGE_STREAM_IDLE_TIMEOUT to override (bare number =
// seconds; "ms"/"s"/"m" suffixes accepted; 0 disables the watchdog entirely).
// Read live per query by the bridge, so setting it here at load is enough.
if (!process.env.CLAUDE_BRIDGE_STREAM_IDLE_TIMEOUT?.trim()) {
	process.env.CLAUDE_BRIDGE_STREAM_IDLE_TIMEOUT = "5m";
}

// --- Auto-continue on a stream-idle pause ----------------------------------
//
// The Claude bridge (@vanillagreen/pi-claude-bridge) runs a first-output
// watchdog: if Claude Code accepts a turn but streams nothing for the idle
// window above (upstream overload / slowness), it ends the turn with a
// *retryable* error tagged rateLimitType "stream_idle" — a PAUSE, not a real
// stop. Pi surfaces the error and waits; the turn then sits dead until someone
// types "continue". Sometimes that's minutes or hours later, because nobody saw
// the message. This re-sends "continue" automatically, with exponential
// backoff, so a paused turn warms itself back up unattended.
//
// It fires ONLY on the stream_idle pause. A genuine usage cap surfaces with a
// different rateLimitType (five_hour / seven_day / opus_weekly …) and a reset
// time — never "stream_idle" — so a real cap is never auto-continued. Any
// normal turn completion resets the backoff.
//
// Interactive sessions only (hasUI): the one-shot chat/agent runs on the box
// have their own retry and must not be nudged from here.
//
// Tunables (env, read at load): PI_AUTO_CONTINUE=0 disables; PI_AUTO_CONTINUE_MAX
// (default 40) caps consecutive attempts; PI_AUTO_CONTINUE_BASE_MS (60000) and
// PI_AUTO_CONTINUE_MAX_MS (900000) bound the backoff; PI_AUTO_CONTINUE_TEXT
// ("continue") is the nudge sent.

function acInt(raw: string | undefined, def: number, min: number, max: number): number {
	const n = raw == null ? NaN : Number.parseInt(raw, 10);
	return Number.isFinite(n) ? Math.min(max, Math.max(min, n)) : def;
}

const AUTO_CONTINUE_TEXT = process.env.PI_AUTO_CONTINUE_TEXT?.trim() || "continue";
const AUTO_CONTINUE_MAX = acInt(process.env.PI_AUTO_CONTINUE_MAX, 40, 0, 1000);
const AUTO_CONTINUE_BASE_MS = acInt(process.env.PI_AUTO_CONTINUE_BASE_MS, 60_000, 1_000, 3_600_000);
const AUTO_CONTINUE_MAX_MS = acInt(process.env.PI_AUTO_CONTINUE_MAX_MS, 900_000, 1_000, 6 * 3_600_000);
const AUTO_CONTINUE_ENABLED = AUTO_CONTINUE_MAX > 0 && (process.env.PI_AUTO_CONTINUE ?? "1") !== "0";

// True iff `msg` is the bridge's stream-idle pause. Matches the rateLimitType
// tag first, then the error-message signature as a fallback in case the custom
// field is dropped when the message is persisted and re-read.
function isStreamIdlePause(msg: unknown): boolean {
	const m = msg as { role?: string; rateLimitType?: string; stopReason?: string; errorMessage?: string } | null;
	if (!m || m.role !== "assistant") return false;
	if (m.rateLimitType === "stream_idle") return true;
	return m.stopReason === "error" && typeof m.errorMessage === "string" && /stream idle timeout/i.test(m.errorMessage);
}

function lastAssistantMessage(ctx: ExtensionContext): unknown {
	const entries = ctx.sessionManager.getEntries();
	for (let i = entries.length - 1; i >= 0; i--) {
		const e = entries[i] as { type?: string; message?: { role?: string } };
		if (e?.type === "message" && e.message?.role === "assistant") return e.message;
	}
	return undefined;
}

// Registered against APIs newer than the pinned @mariozechner type devDep
// (runtime pi is @earendil-works 0.80+, which has agent_settled / isIdle /
// sendUserMessage). Cast so `tsc --noEmit` stays green against the older types.
function installAutoContinue(pi: ExtensionAPI): void {
	if (!AUTO_CONTINUE_ENABLED) return;
	const anyPi = pi as unknown as {
		on: (event: string, handler: (event: unknown, ctx: ExtensionContext) => unknown) => void;
		sendUserMessage: (content: string) => void;
	};

	let attempts = 0; // consecutive auto-continues sent in the current paused streak
	let timer: ReturnType<typeof setTimeout> | undefined;
	let runMsg: unknown; // freshest assistant message of the current / just-ended run
	const clearTimer = () => { if (timer) { clearTimeout(timer); timer = undefined; } };
	const capture = (msg: unknown) => { if ((msg as { role?: string })?.role === "assistant") runMsg = msg; };
	const isIdle = (ctx: ExtensionContext) => (ctx as unknown as { isIdle: () => boolean }).isIdle();

	// A run began — our own continue, or the user taking over. Cancel any pending
	// nudge (if it's the user, we must not also fire), and capture afresh. This
	// cancellation is what makes the timer safe: it only fires when nothing else
	// started during the wait, so the paused state still holds.
	anyPi.on("agent_start", () => { clearTimer(); runMsg = undefined; });
	anyPi.on("turn_end", (e) => capture((e as { message?: unknown }).message));
	anyPi.on("message_end", (e) => capture((e as { message?: unknown }).message));
	anyPi.on("agent_end", (e) => {
		const msgs = (e as { messages?: unknown[] }).messages;
		if (Array.isArray(msgs)) for (const m of msgs) capture(m);
	});

	anyPi.on("agent_settled", (_e, ctx) => {
		if (!ctx.hasUI) return; // interactive sessions only
		if (!isStreamIdlePause(runMsg ?? lastAssistantMessage(ctx))) { attempts = 0; clearTimer(); return; }
		if (!isIdle(ctx)) return; // pi/another extension is still running
		if (attempts >= AUTO_CONTINUE_MAX) {
			clearTimer();
			ctx.ui.notify(`Auto-continue: paused turn didn't recover after ${AUTO_CONTINUE_MAX} attempts — type "continue" to resume.`, "warning");
			return;
		}
		const delay = Math.min(AUTO_CONTINUE_MAX_MS, AUTO_CONTINUE_BASE_MS * 2 ** attempts);
		clearTimer();
		ctx.ui.notify(`Auto-continue: stream-idle pause — resuming in ${Math.round(delay / 1000)}s (attempt ${attempts + 1}/${AUTO_CONTINUE_MAX}).`, "info");
		timer = setTimeout(() => {
			timer = undefined;
			if (!isIdle(ctx)) { attempts = 0; return; } // a new run took over while we waited
			attempts += 1;
			anyPi.sendUserMessage(AUTO_CONTINUE_TEXT);
		}, delay);
		(timer as { unref?: () => void }).unref?.();
	});

	anyPi.on("session_start", () => { clearTimer(); attempts = 0; runMsg = undefined; });
	anyPi.on("session_shutdown", () => { clearTimer(); attempts = 0; runMsg = undefined; });
}

// --- /claude-login ----------------------------------------------------------
//
// Signs an accts-switcher Claude profile in without leaving pi. Runs `claude auth login`
// pinned to the profile's own dir (as the switcher TUI's re-login does), shows
// the sign-in link, then asks for the code the browser hands back. Where the
// browser can reach claude's localhost callback (a local Mac), the flow finishes
// on its own and the code prompt closes itself. Success is judged by
// `claude auth status`, never by scraping the TUI.

const LOGIN_WIDGET_KEY = "accts-switcher-login";
let activeLogin: LoginSession | null = null;

/** Best-effort: put the URL on the clipboard (pbcopy locally, OSC 52 over SSH). */
function copyToClipboard(text: string): void {
	try {
		if (process.platform === "darwin" && !process.env.SSH_CONNECTION) {
			const p = spawn("pbcopy", [], { stdio: ["pipe", "ignore", "ignore"] });
			p.on("error", () => {});
			p.stdin?.end(text);
		} else if (process.stdout.isTTY) {
			process.stdout.write(`\x1b]52;c;${Buffer.from(text).toString("base64")}\x07`);
		}
	} catch {
		// clipboard is a convenience; the link is on screen regardless
	}
}

async function pickLoginAccount(ctx: ExtensionCommandContext, accounts: Account[]): Promise<Account | undefined> {
	// Offer the account this session runs on first; it's the usual one to repair.
	const ordered = [...accounts].sort(
		(a, b) => Number(b.name === pinnedAccountName) - Number(a.name === pinnedAccountName),
	);
	const label = (a: Account) =>
		[a.name, (a.expectedEmail ?? a.email) ? `(${a.expectedEmail ?? a.email})` : "", a.authenticated === false ? "· signed out" : ""].filter(Boolean).join("  ");
	const picked = await ctx.ui.select("Sign in which Claude account?", ordered.map(label));
	return picked ? ordered.find((a) => label(a) === picked) : undefined;
}

async function runLogin(ctx: ExtensionCommandContext, account: Account): Promise<void> {
	if (!account.path) {
		ctx.ui.notify(`accts-switcher has no config dir for ${account.name}`, "error");
		return;
	}
	const claudeBin = resolveClaudeBinary();
	if (!claudeBin) {
		ctx.ui.notify("Can't find the `claude` CLI (set CLAUDE_SWITCHER_CLAUDE_BIN to its path).", "error");
		return;
	}
	const configDir = expandHome(account.path);
	const bound = account.expectedEmail ?? account.email;
	const who = bound ? ` as ${bound}` : "";

	activeLogin?.cancel();
	let session: LoginSession;
	try {
		session = startLogin({ claudeBin, configDir, email: bound });
	} catch (err) {
		ctx.ui.notify(`Sign-in failed to start: ${err instanceof Error ? err.message : String(err)}`, "error");
		return;
	}
	activeLogin = session;
	ctx.ui.setWidget(LOGIN_WIDGET_KEY, [`Starting sign-in for ${account.name}${who}…`]);

	try {
		let url: string;
		try {
			url = await session.url;
		} catch (err) {
			const detail = session.tail(300);
			ctx.ui.notify(
				`Sign-in for ${account.name} didn't start: ${err instanceof Error ? err.message : String(err)}${detail ? `\n${detail}` : ""}`,
				"error",
			);
			return;
		}

		copyToClipboard(url);
		ctx.ui.setWidget(LOGIN_WIDGET_KEY, [
			`Sign in ${account.name}${who}: open this link (it's on your clipboard too), approve, then paste the code below.`,
			`\x1b]8;;${url}\x07→ Open the Claude sign-in page\x1b]8;;\x07`,
			url,
		]);

		// The prompt and the child race: a browser on this machine completes the
		// login via claude's localhost callback, so close the prompt when it exits.
		const abort = new AbortController();
		const exited = session.done.then((code) => {
			abort.abort();
			return code;
		});
		const code = await ctx.ui.input(`Paste the code for ${account.name}`, "code#state from the browser", {
			signal: abort.signal,
		});

		if (!abort.signal.aborted) {
			if (!code?.trim()) {
				session.cancel();
				ctx.ui.notify(`Sign-in for ${account.name} cancelled; its current login is untouched.`, "info");
				return;
			}
			ctx.ui.setWidget(LOGIN_WIDGET_KEY, [`Finishing sign-in for ${account.name}…`]);
			session.submit(code);
			const timeout = new Promise<"timeout">((r) => setTimeout(() => r("timeout"), 90_000).unref?.());
			if ((await Promise.race([exited, timeout])) === "timeout") session.cancel();
		}

		const status = await authStatus(claudeBin, configDir);
		accountsCache = null;
		snapshot = null;
		refreshUsage();
		if (!status.loggedIn) {
			const detail = session.tail(300);
			ctx.ui.notify(`${account.name} is still not signed in.${detail ? `\n${detail}` : ""}\nRun /claude-login to retry.`, "error");
		} else if (bound && status.email && status.email !== bound) {
			ctx.ui.notify(
				`${account.name} is now signed in as ${status.email}, but it's bound to ${bound}. Run /claude-login ${account.name} again and pick the right account in the browser.`,
				"warning",
			);
		} else {
			const plan = status.subscriptionType ? ` · ${status.subscriptionType}` : "";
			ctx.ui.notify(`${account.name} is signed in as ${status.email ?? "(unknown email)"}${plan}.`, "info");
		}
	} finally {
		session.cancel(); // no-op once the flow ended
		if (activeLogin === session) activeLogin = null;
		ctx.ui.setWidget(LOGIN_WIDGET_KEY, undefined);
	}
}

// --- Extension entry point -------------------------------------------------

export default function (pi: ExtensionAPI) {
	installAutoContinue(pi);
	let pollTimer: ReturnType<typeof setInterval> | undefined;
	let footerInstalled = false;

	// Idempotent: installs the footer + poll timer once per (re)load. Called from
	// several lifecycle events so the footer survives a /reload (which re-imports
	// this extension but may not re-fire session_start).
	const ensureFooter = (ctx: ExtensionContext) => {
		if (footerInstalled || !ctx.hasUI) return;
		footerInstalled = true;
		installFooter(pi, ctx);
		refreshUsage();
		if (!pollTimer) {
			// Re-poll periodically; this also re-renders so the countdown ticks.
			pollTimer = setInterval(refreshAllUsage, 60_000);
			pollTimer.unref?.();
		}
	};

	// Re-resolve the pin on every session_start (startup/new/resume/reload/fork):
	// restore the account this session recorded for itself, or capture+record the
	// active one if it's brand new. `force` because the session identity may have
	// just changed, making any inherited pin stale.
	pi.on("session_start", async (_event, ctx) => {
		ensureFooter(ctx);
		await schedulePin(pi, ctx, true);
	});
	// Remember the main session's model per provider, so switching accounts can
	// return to it. Interactive sessions only: subagents run headless and pick
	// their own models, which must not overwrite the main session's choice.
	pi.on("model_select", (event, ctx) => {
		if (!ctx.hasUI) return;
		const kind = kindOf(event.model.provider);
		if (kind === "codex") followClaudeLink();
		if (kind) rememberModel(kind, event.model.provider, event.model.id);
	});
	// before_agent_start fires per turn; only fill an unset pin here as a fallback
	// for reload paths that don't re-fire session_start — never re-resolve when a
	// pin already exists, or a mid-conversation symlink flip would scatter the
	// bridge sessions.
	pi.on("before_agent_start", async (_event, ctx) => {
		ensureFooter(ctx);
		await schedulePin(pi, ctx, false);
	});

	pi.on("session_shutdown", () => {
		activeLogin?.cancel();
		activeLogin = null;
		footerInstalled = false;
		if (pollTimer) {
			clearInterval(pollTimer);
			pollTimer = undefined;
		}
	});

	// /claude-login [account] — sign an accts-switcher Claude account in from inside pi.
	pi.registerCommand("claude-login", {
		description: "Sign a Claude account in (or back in) without leaving pi (accts-switcher)",
		getArgumentCompletions: async (prefix) => {
			const items = (await listAccounts())
				.filter((a) => a.name.startsWith(prefix))
				.map((a) => ({
					value: a.name,
					label: a.authenticated === false ? `${a.name} (signed out)` : a.name,
					description: a.email,
				}));
			return items.length > 0 ? items : null;
		},
		handler: async (args, ctx) => {
			if (!ctx.hasUI) return; // needs the link + code prompt
			accountsCache = null; // fresh signed-in state for the picker
			const accounts = await listAccounts();
			if (accounts.length === 0) {
				ctx.ui.notify("No accts-switcher accounts found (add one with `accts-switcher add <name>`)", "error");
				return;
			}
			const name = args.trim();
			const account = name ? accounts.find((a) => a.name === name) : await pickLoginAccount(ctx, accounts);
			if (!account) {
				if (name) ctx.ui.notify(`Unknown account: ${name}`, "error");
				return;
			}
			await runLogin(ctx, account);
		},
	});

	// /accts-switcher [default] [provider/name] | statusbar (also /claude-switcher).
	const switchCommand: Parameters<ExtensionAPI["registerCommand"]>[1] = {
		description: "Switch the active account or set a provider default (claude/<name> or codex/<name>)",
		getArgumentCompletions: async (prefix) => {
			const accounts = await switchAccounts();
			const items = accounts
				.filter((a) => a.value.startsWith(prefix) || (a.kind === "claude" && a.name.startsWith(prefix)))
				.map(({ value, label, description }) => ({ value, label, description }));
			if (prefix) {
				for (const a of defaultChoices(accounts)) {
					const value = `default ${a.value}`;
					if (value.startsWith(prefix)) items.push({ value, label: `default ${a.label}`, description: a.description });
				}
				if (STATUS_ARG.startsWith(prefix)) {
					items.push({ value: STATUS_ARG, label: STATUS_ARG, description: "Choose which providers the status bar shows" });
				}
			}
			return items.length ? items : null;
		},
		handler: async (args, ctx) => {
			const choice = await pickSwitchAccount(ctx, args);
			if (!choice) return;
			const { target, setDefault } = choice;
			const { kind, name, value } = target;
			if (!setDefault && target.active) {
				const r = await ensureSessionModel(pi, ctx, kind);
				if (r.error) ctx.ui.notify(`On ${value}, but ${r.error}`, "warning");
				else ctx.ui.notify(r.note ? `${value} — ${r.note}` : `Already on ${value}`, "info");
				return;
			}

			const action = setDefault ? "default" : "switch";
			const command = kind === "codex" ? ["codex", action] : [action];
			try {
				await execFileAsync(SWITCHER_BIN, [...command, name], { timeout: 8000 });
			} catch (err) {
				ctx.ui.notify(`Switch failed: ${err instanceof Error ? err.message : String(err)}`, "error");
				return;
			}

			accountsCache = null;
			if (setDefault) {
				if (ctx.model?.provider === CODEX_PROVIDER) followClaudeLink();
				// The footer shows a non-active provider's default: refresh it now
				// instead of waiting for the next poll.
				if (kind === "codex") refreshCodexUsage();
				else refreshUsage();
				ctx.ui.notify(`Default → ${value} (active account unchanged)`, "info");
				return;
			}
			if (kind === "claude") {
				await recordPin(pi, name);
				snapshot = null;
			} else {
				codexSnapshot = null;
			}

			const r = await ensureSessionModel(pi, ctx, kind);
			if (kind === "codex") {
				// pi re-reads the Codex link per request; no reload needed.
				if (!r.error) followClaudeLink();
				refreshCodexUsage();
				const who = `Active → ${value}${target.email ? ` (${target.email})` : ""}`;
				if (r.error) ctx.ui.notify(`${who}, but ${r.error}`, "warning");
				else ctx.ui.notify(r.note ? `${who} · ${r.note}` : who, "info");
				return;
			}
			if (r.error) ctx.ui.notify(`Switched to ${value}, but ${r.error}`, "warning");
			try {
				await switchThenReload(ctx, value);
			} catch (err) {
				ctx.ui.notify(
					`Account switched, but reload failed (${err instanceof Error ? err.message : String(err)}). ` +
						`Your next message may need a /reload to pick up history.`,
					"warning",
				);
			}
		},
	};

	pi.registerCommand("accts-switcher", switchCommand);
	pi.registerCommand("claude-switcher", switchCommand);
}
