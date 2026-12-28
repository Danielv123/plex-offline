// Run the actual Settings card against an in-memory API and DOM.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { setImmediate } from "node:timers/promises";
import test from "node:test";

const ui = readFileSync(new URL("../assets/ui/app.js", import.meta.url), "utf8");
const card = ui.slice(ui.indexOf("function updateCard()"), ui.indexOf("async function copyDiagnostics()"));
const latest = { version: "0.3.12", size: 12000, url: "https://github.com/Danielv123/plex-offline/releases/tag/v0.3.12", asset: "plex-offline-arm64-v8a.apk" };

async function view(changes = {}, consent = true) {
    const status = { current: "0.3.0", target: "android", state: "idle", supported: true,
        checked_at: Date.now() / 1000, latest, available: true, ...changes };
    const calls = [];
    function h(tag, props, ...children) {
        return { tag, ...props, children, isConnected: true, appendChild(child) { this.children.push(child); } };
    }
    const context = {
        h, clear: el => { el.children.length = 0; return el; }, act: fn => fn,
        api: async () => status, post: async path => { calls.push(path); return status; },
        openExternal() {}, fmtAgo: () => "now", fmtBytes: n => n + " bytes",
        isAndroid: () => status.target.startsWith("android"),
        confirmDialog: async () => { calls.push("confirm"); return consent; },
        setTimeout: fn => { context.tick = fn; return 1; }, clearTimeout: () => { context.tick = null; }
    };
    const root = runInNewContext(card + "\nupdateCard()", context);
    await setImmediate();
    const nodes = (el) => el?.children ? [el, ...el.children.flatMap(nodes)] : [el];
    const text = el => nodes(el).filter(n => typeof n === "string").join("");
    const buttons = nodes(root).filter(n => n?.tag === "button");
    return { calls, text: text(root), buttons: buttons.map(text), click: label => {
        const button = buttons.find(n => text(n).startsWith(label));
        assert.ok(button, "missing button " + label);
        return button.onclick();
    }};
}

test("Preview explicitly confirms a separate install and never offers an in-place update", async () => {
    const preview = { target: "android_preview", supported: false };
    const cancelled = await view(preview, false);
    await cancelled.click("Install regular app");
    assert.deepEqual(cancelled.calls, ["confirm"]);
    assert.doesNotMatch(cancelled.text, /Update now|Up to date/);
    const ok = await view(preview);
    await ok.click("Install regular app");
    assert.deepEqual(ok.calls, ["confirm", "/api/update/install-regular"]);
    const installed = await view({ ...preview, regular_version: "0.1.3" });
    await installed.click("Update regular app");
    assert.deepEqual(installed.calls, ok.calls);
    const current = await view({ ...preview, regular_version: latest.version, available: false });
    assert.deepEqual(current.buttons, ["Check for updates"]);
});

test("only compatible releases can be installed, checks never trigger large downloads", async () => {
    for (const target of ["windows", "android"]) {
        const screen = await view({ target });
        assert.deepEqual(screen.calls, []);
        await screen.click("Update now");
        assert.deepEqual(screen.calls, ["/api/update/install"]);
    }
    const older = await view({ latest: { ...latest, version: "0.1.3" }, available: false, checked_at: null });
    assert.deepEqual(older.calls, ["/api/update/check"]);
    assert.deepEqual(older.buttons, ["Check for updates"]);
    const missing = await view({ latest: { ...latest, asset: null }, available: false });
    assert.match(missing.text, /No package/);
    assert.deepEqual(missing.buttons, ["Check for updates"]);
});

test("progress can be cancelled and prevents duplicate actions", async () => {
    const screen = await view({ state: "downloading", bytes_done: 8000, bytes_total: 12000 });
    assert.match(screen.text, /8000 bytes of 12000 bytes/);
    assert.deepEqual(screen.buttons, ["Cancel download"]);
    await screen.click("Cancel download");
    assert.deepEqual(screen.calls, ["/api/update/cancel"]);
});
