// Run the actual Settings card against an in-memory API and DOM.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import { setImmediate } from "node:timers/promises";
import test from "node:test";

const ui = readFileSync(new URL("../assets/ui/app.js", import.meta.url), "utf8");
const card = ui.slice(ui.indexOf("function updateCard()"), ui.indexOf("async function copyDiagnostics()"));
const latest = { version: "0.3.12", size: 12000, url: "https://github.com/Danielv123/plex-offline/releases/tag/v0.3.12", asset: "plex-offline-arm64-v8a.apk" };
const prerelease = { ...latest, version: "0.4.7", tag: "android-v0.4.7-rc1", size: 157083958,
    url: "https://github.com/Danielv123/plex-offline/releases/tag/android-v0.4.7-rc1" };
const checks = ["Check for updates", "Update to prerelease"];

async function view(changes = {}, consent = true, lookup = { prerelease }) {
    const status = { current: "0.3.0", target: "android", state: "idle", supported: true,
        checked_at: Date.now() / 1000, latest, available: true, ...changes };
    const calls = [];
    const dialogs = [], posts = [];
    function h(tag, props, ...children) {
        return { tag, ...props, children, isConnected: true, appendChild(child) { this.children.push(child); } };
    }
    const context = {
        h, clear: el => { el.children.length = 0; return el; }, act: fn => fn,
        api: async () => status, post: async (path, body) => {
            calls.push(path);
            if (body) posts.push(JSON.parse(JSON.stringify(body)));
            return path === "/api/update/check-prerelease" ? { ...status, channel: "prerelease", ...lookup } : status;
        },
        openExternal() {}, fmtAgo: () => "now", fmtBytes: n => n + " bytes",
        isAndroid: () => status.target.startsWith("android"),
        confirmDialog: async (...args) => { calls.push("confirm"); dialogs.push(args); return consent; },
        setTimeout: fn => { context.tick = fn; return 1; }, clearTimeout: () => { context.tick = null; }
    };
    const root = runInNewContext(card + "\nupdateCard()", context);
    await setImmediate();
    const nodes = (el) => el?.children ? [el, ...el.children.flatMap(nodes)] : [el];
    const text = el => nodes(el).filter(n => typeof n === "string").join("");
    const buttons = () => nodes(root).filter(n => n?.tag === "button");
    return { calls, dialogs, posts, get text() { return text(root); }, get buttons() { return buttons().map(text); }, click: label => {
        const button = buttons().find(n => text(n).startsWith(label));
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
    assert.deepEqual(current.buttons, checks);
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
    assert.deepEqual(older.buttons, checks);
    const missing = await view({ latest: { ...latest, asset: null }, available: false });
    assert.match(missing.text, /No package/);
    assert.deepEqual(missing.buttons, checks);
    const unsupported = await view({ target: "unsupported", supported: false, available: false });
    assert.deepEqual(unsupported.buttons, ["Check for updates"]);
});

test("prerelease lookup is opt-in and confirms the exact tag and size before installing", async () => {
    const cancelled = await view({}, false);
    await cancelled.click("Update to prerelease");
    assert.deepEqual(cancelled.calls, ["/api/update/check-prerelease", "confirm"]);
    assert.match(cancelled.dialogs[0][0], /android-v0\.4\.7-rc1/);
    assert.match(cancelled.dialogs[0][1], /157083958 bytes/);
    assert.equal(cancelled.dialogs[0][3].href, prerelease.url);
    await cancelled.click("Update now");
    assert.equal(cancelled.calls.at(-1), "/api/update/install");
    for (const target of ["android", "android_preview", "windows"]) {
        const separate = target === "android_preview";
        const tag = target === "windows" ? "v0.4.7-beta.1" : prerelease.tag;
        const screen = await view({ target, supported: !separate, available: false }, true, {
            prerelease: { ...prerelease, tag }
        });
        await screen.click("Update to prerelease");
        assert.deepEqual(screen.calls, ["/api/update/check-prerelease", "confirm", "/api/update/install-prerelease"]);
        assert.deepEqual(screen.posts, [{ tag, separate }]);
        if (separate) assert.match(screen.dialogs[0][1], /installs separately/);
        if (target === "windows") assert.match(screen.dialogs[0][1], /restart/);
    }
});

test("empty and failed prerelease checks retain stable controls and never download", async () => {
    for (const [lookup, message] of [
        [{ prerelease: null }, /No newer prerelease for this device/],
        [{ state: "failed", error: "GitHub unavailable" }, /GitHub unavailable/]
    ]) {
        const screen = await view({}, true, lookup);
        await screen.click("Update to prerelease");
        assert.match(screen.text, message);
        assert.deepEqual(screen.calls, ["/api/update/check-prerelease"]);
        await screen.click("Update now");
        assert.equal(screen.calls.at(-1), "/api/update/install");
    }
});

test("prerelease progress and installer instructions use the selected build", async () => {
    const active = { channel: "prerelease", prerelease, available: false };
    const checking = await view({ ...active, state: "checking" });
    assert.match(checking.text, /Checking for prereleases/);
    assert.deepEqual(checking.buttons, []);
    const download = await view({ ...active, state: "downloading", bytes_done: 50, bytes_total: 100 });
    assert.match(download.text, /Downloading android-v0\.4\.7-rc1/);
    assert.deepEqual(download.buttons, ["Cancel download"]);
    await download.click("Cancel download");
    assert.deepEqual(download.calls, ["/api/update/cancel"]);
    const retry = await view({ ...active, state: "installer_opened" });
    assert.match(retry.text, /Android installer/);
    assert.deepEqual(retry.buttons, checks);
});

test("progress can be cancelled and prevents duplicate actions", async () => {
    const screen = await view({ state: "downloading", bytes_done: 8000, bytes_total: 12000 });
    assert.match(screen.text, /8000 bytes of 12000 bytes/);
    assert.deepEqual(screen.buttons, ["Cancel download"]);
    await screen.click("Cancel download");
    assert.deepEqual(screen.calls, ["/api/update/cancel"]);
});
