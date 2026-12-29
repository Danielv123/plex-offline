// Test exactly the packaged extension. No network or account.
import assert from "node:assert/strict";
import {readFileSync} from "node:fs";
import test from "node:test";
import {runInNewContext} from "node:vm";

const dir = new URL("../android/gen/android/app/src/main/assets/youtube-reader/", import.meta.url);
const asset = name => readFileSync(new URL(name, dir), "utf8");
const parser = asset("cards.js");
const reader = asset("reader.js");
const api = runInNewContext(parser + "\nvideoCards", {URL});
const id = "v12345678_A";

test("the extension is limited to three top-level pages, with no external interface", () => {
    const manifest = JSON.parse(asset("manifest.json"));
    assert.deepEqual(manifest.permissions.sort(), ["geckoViewAddons", "nativeMessaging", "nativeMessagingFromContent"]);
    assert.equal(manifest.background, undefined);
    assert.equal(manifest.content_scripts.length, 1);
    const [script] = manifest.content_scripts;
    assert.equal(script.all_frames, false);
    assert.deepEqual(script.js, ["cards.js", "reader.js"]);
    const expected = [];
    for (const host of ["m.youtube.com", "www.youtube.com"]) {
        for (const path of ["/", "/feed/subscriptions", "/feed/history"]) {
            const url = "https://" + host + path;
            expected.push(url, url + "?*");
            assert.ok(api.page(url));
        }
    }
    assert.deepEqual(script.matches, expected);
    assert.doesNotMatch(parser + reader, /\b(fetch|XMLHttpRequest|cookie|localStorage|sessionStorage|innerHTML|outerHTML|eval|wrappedJSObject|postMessage|indexedDB|sendBeacon)\b/);
});

test("only the video ID survives the YouTube link and numeric progress is bounded", () => {
    for (const url of ["/watch?v=" + id + "&t=30&list=WL", "/shorts/" + id, "/live/" + id,
        "https://www.youtube.com/watch?v=" + id]) assert.equal(api.videoId(url), id);
    for (const url of ["https://m.youtube.com@site.invalid/watch?v=" + id, "/watch?v=" + id + "&v=" + id,
        "http://www.youtube.com/watch?v=" + id, "/watch?v=short", "/shorts/" + id + "/extra",
        "/playlist?list=WL", "//www.youtube.com.invalid/watch?v=" + id]) assert.equal(api.videoId(url), null);
    assert.equal(api.duration("1:02:03"), 3723000);
    assert.equal(api.duration("3:21"), 201000);
    for (const label of ["LIVE", "2:99", "2:65:07", "5 min ago", "999:00:00"]) assert.equal(api.duration(label), 0);
    assert.equal(api.clean("\nFirst \u202e Second\t"), "First Second");
    assert.equal(api.clean("😀😀🌈", 2), "😀😀");
});

async function windowFor(url, {top = true, grant = true, hidden = false} = {}) {
    const events = {}, pending = new Map(), calls = [];
    let counter = 0, reads = 0;
    const on = (key, fn) => events[key] = fn;
    const document = {hidden, body: {}, addEventListener: on};
    const window = {addEventListener: on};
    window.top = top ? window : {};
    const env = {
        window, document, location: {href: url},
        videoCards: {page: api.page, read: () => { reads++; return [{id, title: "Fixture"}]; }},
        browser: {runtime: {sendNativeMessage: async (name, data) => {
            assert.equal(name, "plex_video_reader");
            calls.push(JSON.parse(JSON.stringify(data)));
            return grant;
        }}},
        MutationObserver: class {
            constructor(fn) { on("mutation", fn); }
            observe() {}
            disconnect() {}
        },
        setTimeout(fn) { pending.set(++counter, fn); return counter; },
        clearTimeout(handle) { pending.delete(handle); }
    };
    const flush = async () => {
        const work = Array.from(pending.values());
        pending.clear();
        for (const fn of work) await fn();
    };
    await runInNewContext(reader, env);
    return {env, events, calls, flush, reads: () => reads};
}

test("no reading on other pages, in frames, in the background or without reader approval", async () => {
    for (const url of ["https://accounts.google.com/", "https://www.youtube.com/signin",
        "https://www.youtube.com/watch?v=" + id, "https://site.invalid/feed/history"]) {
        const tab = await windowFor(url);
        await tab.flush();
        assert.deepEqual(tab.calls, []);
        assert.equal(tab.reads(), 0);
    }
    for (const options of [{top: false}, {hidden: true}, {grant: false}]) {
        const tab = await windowFor("https://m.youtube.com/feed/history", options);
        await tab.flush();
        assert.equal(tab.reads(), 0);
    }
});

test("a single-page navigation or background switch cancels pending reads", async () => {
    const tab = await windowFor("https://m.youtube.com/feed/subscriptions");
    await tab.flush();
    assert.deepEqual(tab.calls, [{page: "subscriptions", ready: true},
        {page: "subscriptions", videos: [{id, title: "Fixture"}]}]);
    tab.events.mutation();
    await tab.flush();
    assert.equal(tab.calls.length, 2);
    tab.events.scroll();
    tab.env.location.href = "https://m.youtube.com/feed/history";
    await tab.flush();
    assert.equal(tab.reads(), 2);
    tab.env.location.href = "https://m.youtube.com/feed/subscriptions";
    tab.events.mutation();
    tab.env.document.hidden = true;
    await tab.events.visibilitychange();
    await tab.flush();
    assert.equal(tab.reads(), 2);
    tab.env.document.hidden = false;
    await tab.events.visibilitychange();
    await tab.flush();
    assert.equal(tab.reads(), 3);
});
