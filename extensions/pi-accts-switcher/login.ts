/**
 * Drive `claude auth login` for one accts-switcher Claude profile without a terminal
 * of its own, so pi can sign an account in (or back in) from inside a session —
 * locally or on a headless box over SSH.
 *
 * Two constraints shape this (both validated against Claude Code 2.1.x):
 *
 *  - `claude auth login` renders an interactive TUI and writes nothing to a
 *    pipe, so it needs a pty. Node has none built in, so we borrow one from
 *    `script(1)` (util-linux on Linux, BSD on macOS). The pty is widened first,
 *    because the sign-in URL is line-wrapped at the terminal width.
 *  - macOS `script` refuses a socket on stdin (`tcgetattr: Operation not
 *    supported on socket`), and Node's stdio pipes are sockets there. We give it
 *    a real pipe via `cat |`. A pipeline only ends when `cat` sees EOF, so the
 *    inner shell prints an exit sentinel after `claude` finishes, and we close
 *    stdin when we see it.
 *
 * Pure Node, no pi imports, so it can be exercised directly (test/login-check.mjs).
 */

import { execFile, spawn, type ChildProcess } from "node:child_process";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, join } from "node:path";

const EXIT_SENTINEL = "__CSW_LOGIN_EXIT__";
const EXIT_RE = new RegExp(`${EXIT_SENTINEL}:(\\d+)`);
// The child's "ready for the code" signal (printed right after the URL).
const PROMPT_RE = /paste code/i;

// --- Binary resolution -----------------------------------------------------

function onPath(name: string): string | undefined {
	for (const dir of (process.env.PATH || "").split(delimiter)) {
		if (!dir) continue;
		const p = join(dir, name);
		if (existsSync(p)) return p;
	}
	return undefined;
}

/**
 * The `claude` CLI to sign in with. `CLAUDE_SWITCHER_CLAUDE_BIN` wins; then
 * PATH; then the usual install spots, including `~/npm/bin` (the pi-server
 * box's npm prefix, where HOME is the pi user's home).
 */
export function resolveClaudeBinary(): string | undefined {
	const override = process.env.CLAUDE_SWITCHER_CLAUDE_BIN?.trim();
	if (override) return override;
	const fromPath = onPath("claude");
	if (fromPath) return fromPath;
	const home = homedir();
	const candidates = [
		join(home, ".local", "bin", "claude"),
		join(home, ".claude", "local", "claude"),
		join(home, "npm", "bin", "claude"),
		"/opt/homebrew/bin/claude",
		"/usr/local/bin/claude",
	];
	return candidates.find((c) => existsSync(c));
}

function resolveScriptBinary(): string | undefined {
	const candidates = ["/usr/bin/script", "/run/current-system/sw/bin/script", "/bin/script"];
	return candidates.find((c) => existsSync(c)) ?? onPath("script");
}

// --- Output parsing --------------------------------------------------------

/** Drop ANSI CSI + OSC sequences (colours, hyperlinks, titles). */
export function stripAnsi(s: string): string {
	return s
		.replace(/\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/g, "") // OSC … BEL / ST
		.replace(/\x1b\[[0-9;?]*[ -\/]*[@-~]/g, "") // CSI
		.replace(/\x1b[=>]/g, ""); // keypad modes
}

/** Strip tokens these flows can print, so output is safe to surface. */
export function redact(s: string): string {
	return s.replace(/sk-ant-[A-Za-z0-9_-]+/g, "sk-ant-…REDACTED");
}

/**
 * The sign-in URL in the child's output, or undefined. Takes the longest
 * OAuth-looking match so a truncated copy of the same URL never wins.
 */
export function extractLoginUrl(raw: string): string | undefined {
	const urls = (stripAnsi(raw).match(/https?:\/\/[^\s"'\\<>]+/g) ?? [])
		.map((u) => u.replace(/[).,]+$/, ""))
		.filter((u) => /oauth|authorize/i.test(u));
	return urls.length ? urls.reduce((a, b) => (b.length > a.length ? b : a)) : undefined;
}

// --- The login session -----------------------------------------------------

export interface LoginOptions {
	claudeBin: string;
	/** The profile's own config dir (never the ~/.claude-switcher symlink). */
	configDir: string;
	/** Pre-fill the login page so the profile can't drift onto another account. */
	email?: string;
	/** How long to wait for the sign-in URL. */
	urlTimeoutMs?: number;
}

export interface LoginSession {
	/** Resolves with the sign-in URL once the child is ready for a code. */
	url: Promise<string>;
	/** Resolves with claude's exit code (null if killed) when the flow ends. */
	done: Promise<number | null>;
	/** Feed the pasted authorization code to the waiting prompt. */
	submit(code: string): void;
	/** Abort. Safe: credentials are only replaced when a login succeeds. */
	cancel(): void;
	/** Redacted, ANSI-stripped tail of the child's output (for error reports). */
	tail(chars?: number): string;
}

const shq = (s: string) => `'${s.replace(/'/g, `'\\''`)}'`;

export function startLogin(opts: LoginOptions): LoginSession {
	const script = resolveScriptBinary();
	if (!script) throw new Error("`script` (util-linux / BSD) is not installed; it's needed for a pty");

	const args = ["auth", "login", "--claudeai", ...(opts.email ? ["--email", opts.email] : [])];
	// No `exec`: the shell must outlive claude to print the exit sentinel.
	const inner = `stty cols 500 rows 50 2>/dev/null; "$@"; echo "${EXIT_SENTINEL}:$?"`;
	const innerArgv = [opts.claudeBin, ...args].map(shq).join(" ");
	const cmd =
		process.platform === "darwin"
			? `cat | exec ${shq(script)} -q /dev/null sh -c ${shq(inner)} sh ${innerArgv}`
			: `exec ${shq(script)} -qfec ${shq(`sh -c ${shq(inner)} sh ${innerArgv}`)} /dev/null`;

	const child: ChildProcess = spawn("sh", ["-c", cmd], {
		stdio: ["pipe", "pipe", "pipe"],
		detached: true, // own process group, so cancel() takes script + claude + cat together
		env: { ...process.env, CLAUDE_CONFIG_DIR: opts.configDir, TERM: process.env.TERM || "xterm-256color" },
	});

	let buf = "";
	let exitCode: number | null | undefined;
	let finished = false;
	let resolveUrl!: (u: string) => void;
	let rejectUrl!: (e: Error) => void;
	let resolveDone!: (c: number | null) => void;
	const url = new Promise<string>((res, rej) => {
		resolveUrl = res;
		rejectUrl = rej;
	});
	const done = new Promise<number | null>((res) => {
		resolveDone = res;
	});
	// Callers may never await `url` (e.g. after cancel); don't crash on that.
	url.catch(() => {});

	let urlSettled = false;
	let quietTimer: ReturnType<typeof setTimeout> | undefined;
	const settleUrl = (u?: string, err?: string) => {
		if (urlSettled) return;
		urlSettled = true;
		clearTimeout(urlTimer);
		if (quietTimer) clearTimeout(quietTimer);
		if (u) resolveUrl(u);
		else rejectUrl(new Error(err || "`claude auth login` exited before printing a sign-in URL"));
	};
	const urlTimer = setTimeout(
		() => settleUrl(undefined, "timed out waiting for the sign-in URL from `claude auth login`"),
		opts.urlTimeoutMs ?? 60_000,
	);

	const finish = (code: number | null) => {
		if (finished) return;
		finished = true;
		settleUrl(undefined);
		resolveDone(code);
	};

	const onData = (chunk: Buffer) => {
		buf += chunk.toString("utf8");
		if (buf.length > 64_000) buf = buf.slice(-32_000);
		if (!urlSettled) {
			const u = extractLoginUrl(buf);
			if (u && PROMPT_RE.test(stripAnsi(buf))) settleUrl(u);
			else if (u && !quietTimer) {
				// URL seen but no prompt marker (wording changed upstream?) — take it
				// after a short quiet period rather than hang until the timeout.
				quietTimer = setTimeout(() => settleUrl(extractLoginUrl(buf)), 3000);
			}
		}
		const m = exitCode === undefined ? EXIT_RE.exec(stripAnsi(buf)) : null;
		if (m) {
			exitCode = Number(m[1]);
			child.stdin?.end(); // lets `cat` (and so the pipeline) exit
			finish(exitCode);
		}
	};
	child.stdout?.on("data", onData);
	child.stderr?.on("data", onData);
	child.on("error", (e) => {
		settleUrl(undefined, `couldn't start \`claude auth login\`: ${e.message}`);
		finish(null);
	});
	child.on("exit", (code) => finish(exitCode ?? code));

	const kill = () => {
		try {
			if (child.pid) process.kill(-child.pid, "SIGTERM");
		} catch {
			child.kill("SIGTERM");
		}
	};

	return {
		url,
		done,
		submit(code: string) {
			child.stdin?.write(`${code.trim()}\r`);
		},
		cancel() {
			if (finished) return;
			kill();
			finish(null);
		},
		tail(chars = 400) {
			return redact(stripAnsi(buf)).replace(new RegExp(`${EXIT_SENTINEL}:\\d+`), "").trim().slice(-chars);
		},
	};
}

// --- Verification ----------------------------------------------------------

export interface AuthStatus {
	loggedIn: boolean;
	email?: string;
	subscriptionType?: string;
}

/**
 * `claude auth status` for one profile. It prints JSON on a pipe and exits 1
 * when signed out, so read stdout from the error path too. This is the real
 * verdict on a login: never trust the TUI's wording.
 */
export function authStatus(claudeBin: string, configDir: string): Promise<AuthStatus> {
	return new Promise((resolve) => {
		execFile(
			claudeBin,
			["auth", "status"],
			{ timeout: 30_000, env: { ...process.env, CLAUDE_CONFIG_DIR: configDir } },
			(_err, stdout) => {
				try {
					const j = JSON.parse(String(stdout)) as { loggedIn?: boolean; email?: string; subscriptionType?: string };
					resolve({ loggedIn: !!j.loggedIn, email: j.email ?? undefined, subscriptionType: j.subscriptionType ?? undefined });
				} catch {
					resolve({ loggedIn: false });
				}
			},
		);
	});
}
