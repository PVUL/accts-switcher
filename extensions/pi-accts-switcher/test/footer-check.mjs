// Render the real footer against a fake switcher: the provider this session
// bills sits at the right edge and is shown even when hidden in the layout.
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const home = mkdtempSync(join(tmpdir(), "pi-footer-"));
try {
	process.env.HOME = process.env.ACCTS_SWITCHER_HOME = home;
	process.env.XDG_CONFIG_HOME = join(home, ".config");
	const bin = join(home, ".local/bin");
	mkdirSync(bin, { recursive: true });
	const usage = (name, pct) => ({ name, active: true, linked: true, fiveHour: { utilization: pct } });
	writeFileSync(join(home, "claude-usage"), JSON.stringify([usage("nhost", 13)]));
	writeFileSync(join(home, "codex-usage"), JSON.stringify([usage("chatgpt", 40)]));
	writeFileSync(join(bin, "accts-switcher"), `#!/bin/sh
case "$*" in
  'usage --json') d=$(cat "$HOME/claude-usage"); sleep "\${USAGE_DELAY:-0}"; printf '%s' "$d" ;;
  'codex usage --json') cat "$HOME/codex-usage" ;;
  'list --json') echo '[{"name":"nhost","active":false,"linked":true},{"name":"take","active":false,"linked":false}]' ;;
  'codex list --json') echo '[{"name":"chatgpt","active":true,"linked":true}]' ;;
  'default take') printf '%s' '[{"name":"nhost","linked":false,"fiveHour":{"utilization":13}},{"name":"take","linked":true,"fiveHour":{"utilization":77}}]' > "$HOME/claude-usage" ;;
  *) echo '[]' ;;
esac
`, { mode: 0o755 });
	const barDir = join(home, ".config/accts-switcher");
	mkdirSync(barDir, { recursive: true });
	const layout = (mode, providers) =>
		writeFileSync(join(barDir, "pi-statusbar.json"), JSON.stringify({ mode, providers }));
	// Codex hidden: it should appear only while this session bills it.
	layout("providers", [{ kind: "codex", show: false }, { kind: "claude", show: true }]);

	const { default: install } = await import("../index.ts");
	const hooks = new Map(), commands = new Map();
	install({
		on: (event, handler) => hooks.set(event, handler),
		registerCommand: (name, cmd) => commands.set(name, cmd),
		appendEntry() {},
		getThinkingLevel: () => "high",
	});
	let footer;
	const ctx = {
		hasUI: true,
		model: { provider: "claude-bridge", id: "claude-opus-5-5" },
		ui: { setFooter: (f) => { footer = f; }, notify() {} },
		sessionManager: { getCwd: () => "/tmp/x", getSessionName: () => undefined, getEntries: () => [] },
		getContextUsage: () => undefined,
		modelRegistry: { isUsingOAuth: () => true },
	};
	await hooks.get("session_start")({}, ctx);
	const theme = { fg: (_c, t) => t, bold: (t) => t };
	const footerData = { onBranchChange: () => () => {}, getGitBranch: () => undefined, getExtensionStatuses: () => new Map() };
	const ui = footer({ requestRender() {} }, theme, footerData);
	const row1 = async () => {
		await new Promise((r) => setTimeout(r, 300)); // let the usage execs land
		return ui.render(160)[0];
	};
	const order = (line) => ["nhost", "chatgpt"].filter((n) => line.includes(n)).sort((a, b) => line.indexOf(a) - line.indexOf(b));

	assert.deepEqual(order(await row1()), ["nhost"], "Claude session: hidden codex stays hidden");
	ctx.model = { provider: "openai-codex", id: "gpt" };
	ui.render(160); // first render on Codex kicks the codex fetch
	assert.deepEqual(order(await row1()), ["nhost", "chatgpt"], "Codex session: codex forced in, on the right");
	const line = await row1();
	assert.ok(line.trimEnd().endsWith("40%"), `active segment at the edge: ${line}`);

	// Changing the Claude default during a Codex session updates the footer at
	// once — even when a poll that read the old state is still in flight.
	process.env.USAGE_DELAY = "0.4";
	hooks.get("session_shutdown")();
	await hooks.get("session_start")({}, ctx); // reinstall → kicks a (slow) usage poll
	await commands.get("accts-switcher").handler("default claude/take", ctx);
	await new Promise((r) => setTimeout(r, 1500)); // stale poll + the re-run land
	const after = ui.render(160)[0];
	assert.ok(after.includes("take") && !after.includes("nhost"), `footer follows the new default: ${after}`);
	assert.ok(after.trimEnd().endsWith("40%"), `codex still at the edge: ${after}`);
	console.log("footer ordering + default refresh passed");
	process.exit(0);
} finally {
	rmSync(home, { recursive: true, force: true });
}
