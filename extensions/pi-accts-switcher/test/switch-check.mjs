// Exercise the real command against a fake switcher in an isolated home.
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const home = mkdtempSync(join(tmpdir(), "pi-switch-"));
try {
	process.env.HOME = process.env.ACCTS_SWITCHER_HOME = home;
	process.env.CLAUDE_SWITCHER_PIN = join(home, ".claude-work");
	const bin = join(home, ".local/bin");
	mkdirSync(bin, { recursive: true });
	writeFileSync(join(bin, "accts-switcher"), `#!/bin/sh
case "$*" in
  'list --json') cat "$HOME/claude" ;;
  'codex list --json') cat "$HOME/codex" ;;
  *usage*) echo '[]' ;;
  *) echo "$*" >> "$HOME/switches" ;;
esac
`, { mode: 0o755 });
	const switches = () => readFileSync(join(home, "switches"), "utf8").trim().split("\n");
	function setActive(kind) {
		for (const provider of ["claude", "codex"]) {
			writeFileSync(join(home, provider), JSON.stringify([
				{ name: "work", active: provider === kind, linked: true, default: provider !== kind, path: "~/.claude-work" },
				{ name: "other", active: false, linked: false, path: "~/.claude-other" },
			]));
		}
	}
	setActive("claude");
	const { default: install } = await import("../index.ts");
	const hooks = new Map(), commands = new Map(), pins = [], notices = [], menus = [], picks = [];
	let reloads = 0;
	install({
		on: (event, handler) => hooks.set(event, handler),
		registerCommand: (name, cmd) => commands.set(name, cmd),
		appendEntry: (_type, data) => pins.push(data.account),
		setModel: () => assert.fail("unexpected model switch"),
	});
	const ctx = {
		model: { provider: "claude-bridge" },
		ui: {
			// Drive the grouped picker like a user: j/k until the wanted row is selected.
			custom: (factory) => new Promise((resolve) => {
				const theme = { fg: (_c, t) => t, bold: (t) => t };
				const keys = { "tui.select.up": "k", "tui.select.down": "j", "tui.select.confirm": "\r", "tui.select.cancel": "\x1b" };
				const kb = { matches: (data, id) => keys[id] === data };
				const ui = factory({ requestRender() {} }, theme, kb, (r) => resolve(r));
				const rows = () => ui.render(80).slice(4, -4).filter(Boolean);
				const selected = () => rows().find((l) => l.startsWith(" → "))?.slice(3).trim();
				menus.push(rows().map((l) => l.replace(" → ", "   ").trimEnd()));
				const want = picks.shift();
				if (want === undefined) return ui.handleInput("\x1b");
				const at = () => rows().findIndex((l) => l.startsWith(" → "));
				while (selected() !== want) {
					const before = at();
					ui.handleInput("j");
					assert.notEqual(at(), before, `no selectable row ${want}`);
				}
				ui.handleInput("\r");
			}),
			notify: (msg, level) => notices.push({ msg, level }),
		},
		reload: () => { reloads++; },
	};
	const cmd = commands.get("accts-switcher");
	const run = (arg) => cmd.handler(arg, ctx);
	assert.equal(cmd, commands.get("claude-switcher"));
	const labels = ["claude/work (active)", "claude/other", "codex/work (default)", "codex/other"];
	assert.deepEqual((await cmd.getArgumentCompletions("")).map((a) => a.label), labels);
	assert.deepEqual((await cmd.getArgumentCompletions("default ")).map((a) => a.value),
		["default claude/work", "default claude/other", "default codex/work", "default codex/other"]);
	// Accounts are grouped under their provider; headings aren't selectable and
	// the switch list doesn't show defaults (only the default picker does).
	const switchMenu = ["   claude", "     work (active)", "     other", "   codex", "     work", "     other"];
	const defaultMenu = ["   claude", "     work", "     other", "   codex", "     work (default)", "     other"];
	picks.push("Set provider default…", "other");
	await run("");
	assert.deepEqual(menus, [[...switchMenu, "   Set provider default…", "   Status bar…"], defaultMenu]);
	assert.equal(switches().at(-1), "default other"); // first "other" = claude
	picks.push("Set provider default…", "work (default)");
	await run("");
	assert.equal(switches().at(-1), "codex default work");
	await run("default codex/other");
	assert.deepEqual(switches(), ["default other", "codex default work", "codex default other"]);
	assert.deepEqual(pins, []);
	assert.equal(process.env.CLAUDE_SWITCHER_PIN, join(home, ".claude-work"));
	picks.push("Set provider default…", undefined);
	await run(""); // cancelled
	assert.equal(switches().length, 3);

	// A provider with a single account doesn't need a default picker.
	writeFileSync(join(home, "codex"), JSON.stringify([{ name: "work", linked: true, active: false }]));
	picks.push("Set provider default…", undefined);
	await run("");
	assert.deepEqual(menus.at(-1), defaultMenu.slice(0, 3));

	setActive("codex");
	ctx.model.provider = "openai-codex";
	symlinkSync(join(home, ".claude-other"), join(home, ".claude-switcher"));
	await hooks.get("session_start")({}, ctx);
	assert.equal(process.env.CLAUDE_SWITCHER_PIN, undefined);
	assert.equal(process.env.CLAUDE_CONFIG_DIR, join(home, ".claude-other"));
	await run("default claude/other");
	assert.equal(switches().at(-1), "default other");
	assert.deepEqual(pins, []);
	assert.equal(reloads, 0);
	await run("chatgpt/other");
	assert.equal(switches().at(-1), "codex switch other");
	setActive("claude");
	ctx.model.provider = "claude-bridge";
	await run("claude/other");
	await run("other");
	assert.deepEqual(switches().slice(-2), ["switch other", "switch other"]);
	assert.equal(reloads, 2);

	// Status bar editor: toggle a provider, reorder, switch mode; saved to disk.
	const barFile = join(home, ".config/accts-switcher/pi-statusbar.json");
	const keysFor = (keys) => (factory) => new Promise((resolve) => {
		const theme = { fg: (_c, t) => t, bold: (t) => t };
		const ids = { "tui.select.up": "\x1b[A", "tui.select.down": "\x1b[B", "tui.select.confirm": "\r", "tui.select.cancel": "\x1b" };
		const kb = { matches: (data, id) => ids[id] === data };
		const ui = factory({ requestRender() {} }, theme, kb, (r) => resolve(r));
		for (const k of keys) ui.handleInput(k);
		menus.push(ui.render(120));
		ui.handleInput("\x1b");
	});
	const custom = ctx.ui.custom;
	ctx.ui.custom = keysFor(["j", " ", "J", "k", "k", "\r"]); // hide claude, move it below codex, mode → active
	await run("statusbar");
	assert.deepEqual(JSON.parse(readFileSync(barFile, "utf8")), {
		mode: "active",
		providers: [{ kind: "codex", show: true }, { kind: "claude", show: false }],
	});
	assert.ok(menus.at(-1).some((l) => l.includes("Mode: active only")));
	ctx.ui.custom = custom;
	picks.push("Status bar…");
	ctx.ui.custom = ((pick) => async (factory) => {
		ctx.ui.custom = keysFor(["\r"]); // the editor opens next: mode → per provider
		return pick(factory);
	})(custom);
	await run("");
	ctx.ui.custom = custom;
	assert.equal(JSON.parse(readFileSync(barFile, "utf8")).mode, "providers");
	const completions = await cmd.getArgumentCompletions("stat");
	assert.deepEqual(completions.map((c) => c.value), ["statusbar"]);
	console.log("Account picker and provider defaults passed");
} finally {
	rmSync(home, { recursive: true, force: true });
}
