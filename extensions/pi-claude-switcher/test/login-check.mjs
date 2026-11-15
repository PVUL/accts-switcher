// Exercises login.ts (the pty-driven `claude auth login`) against a fake claude.
// Run: node --experimental-strip-types test/login-check.mjs   (no pi required)
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { authStatus, extractLoginUrl, redact, startLogin, stripAnsi } from "../login.ts";

const here = dirname(fileURLToPath(import.meta.url));
const fake = join(here, "fixtures", "fake-claude");
let fail = 0;
const check = (name, ok, extra = "") => {
	if (!ok) fail++;
	console.log(`${ok ? "OK  " : "FAIL"} ${name}${extra ? ` — ${extra}` : ""}`);
};
const withTimeout = (p, ms, what) =>
	Promise.race([p, new Promise((_, rej) => setTimeout(() => rej(new Error(`timeout: ${what}`)), ms))]);

// --- pure helpers ---
const long = "https://claude.com/cai/oauth/authorize?code=true&state=abcdef";
check("extractLoginUrl prefers the longest copy", extractLoginUrl(`\x1b]8;;${long}\x07${long.slice(0, 30)}\x1b]8;;\x07 ${long}`) === long);
check("extractLoginUrl ignores non-oauth urls", extractLoginUrl("see https://example.com/docs") === undefined);
check("stripAnsi drops CSI + OSC", stripAnsi("\x1b[1mhi\x1b[0m\x1b]0;title\x07!") === "hi!");
check("redact hides tokens", !redact("token sk-ant-oat01-abc_DEF").includes("abc_DEF"));

const dir = mkdtempSync(join(tmpdir(), "csw-login-"));
try {
	// --- happy path: URL out, code in, status confirms the bound email ---
	const s = startLogin({ claudeBin: fake, configDir: join(dir, "a"), email: "me@example.com" });
	const url = await withTimeout(s.url, 15000, "url");
	check("url captured whole", url.startsWith("https://claude.com/cai/oauth/authorize") && url.endsWith("x".repeat(200)), `${url.length} chars`);
	check("pty is wide", /cols=50 500/.test(s.tail(4000)), s.tail(4000).split("\n")[0]);
	s.submit("good#state");
	const code = await withTimeout(s.done, 15000, "done");
	check("login exits 0", code === 0, `code=${code}`);
	check("tail is redacted", s.tail().includes("Login successful") && !s.tail().includes("SECRET123"));
	const st = await authStatus(fake, join(dir, "a"));
	check("auth status: signed in as the bound email", st.loggedIn && st.email === "me@example.com", JSON.stringify(st));

	// --- bad code: non-zero exit, still signed out ---
	const b = startLogin({ claudeBin: fake, configDir: join(dir, "b") });
	await withTimeout(b.url, 15000, "url(b)");
	b.submit("nope");
	const bcode = await withTimeout(b.done, 15000, "done(b)");
	check("bad code exits non-zero", bcode === 1, `code=${bcode}`);
	check("auth status: still signed out", !(await authStatus(fake, join(dir, "b"))).loggedIn);

	// --- cancel while waiting for the code ---
	const c = startLogin({ claudeBin: fake, configDir: join(dir, "c") });
	await withTimeout(c.url, 15000, "url(c)");
	c.cancel();
	check("cancel resolves done(null)", (await withTimeout(c.done, 5000, "done(c)")) === null);

	// --- missing binary surfaces as a url rejection, not a hang ---
	const m = startLogin({ claudeBin: join(dir, "no-such-claude"), configDir: join(dir, "m"), urlTimeoutMs: 8000 });
	const err = await withTimeout(m.url.then(() => null, (e) => e), 10000, "url(m)");
	check("missing claude rejects url", err instanceof Error, err?.message);
} catch (e) {
	fail++;
	console.log("FAIL", e.message);
} finally {
	rmSync(dir, { recursive: true, force: true });
}

console.log(fail ? `\n${fail} FAILURES` : "\nALL OK");
process.exit(fail ? 1 : 0);
