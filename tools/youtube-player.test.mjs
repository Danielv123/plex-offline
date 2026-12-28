// Exercise the exact script both clients load. No network access or real video.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { runInNewContext } from "node:vm";

const template = readFileSync(new URL("../src/youtube/player.html", import.meta.url), "utf8");
const id = "v12345678_A";

function fixture() {
    const context = {
        URL,
        document: { title: "" },
        setInterval(callback, delay) {
            assert.equal(delay, 1000);
            context.tick = callback;
        },
        YT: {
            PlayerState: { ENDED: 0 },
            Player: class {
                constructor(element, options) {
                    assert.equal(element, "player");
                    context.config = options;
                }
                getPlayerState() { return context.state; }
                getVideoUrl() { return context.url; }
                getCurrentTime() { return context.time; }
                getDuration() { return 125; }
                seekTo(seconds) { context.time = seconds; }
                playVideo() { context.state = 1; }
                pauseVideo() { context.state = 2; }
            }
        },
        url: "https://www.youtube.com/watch?v=" + id,
        time: 5.125
    };
    const script = template.match(/<script>([\s\S]*?)<\/script>/)[1]
        .replaceAll("__VIDEO_ID__", id)
        .replaceAll("__APP_ID__", "app.plexoffline.tv")
        .replaceAll("__START_SECONDS__", "5");
    runInNewContext(script, context);
    context.onYouTubeIframeAPIReady();
    context.config.events.onReady();
    return context;
}

test("the player reports milliseconds and responds to remote controls", () => {
    const p = fixture();
    assert.equal(p.config.videoId, id);
    assert.equal(p.config.playerVars.origin, "https://app.plexoffline.tv");
    assert.equal(p.config.playerVars.start, 5);
    assert.deepEqual(JSON.parse(p.document.title), [1, 5125, 125000]);
    p.remote("toggle");
    p.config.events.onStateChange();
    assert.deepEqual(JSON.parse(p.document.title), [2, 5125, 125000]);
    p.remote("back");
    assert.equal(p.time, 0);
    p.remote("forward");
    p.remote("play");
    p.tick();
    assert.deepEqual(JSON.parse(p.document.title), [1, 30000, 125000]);
});

test("unrelated playback and missing player URLs cannot finish the selected video", () => {
    const p = fixture();
    const previous = p.document.title;
    p.time = 125;
    p.state = 0;
    for (const url of ["", "invalid", "https://www.youtube.com/watch?v=v12345678_B"]) {
        p.url = url;
        p.config.events.onStateChange();
        p.tick();
        assert.equal(p.document.title, previous);
    }
    p.url = "https://www.youtube.com/watch?t=125&v=" + id;
    p.config.events.onStateChange();
    assert.deepEqual(JSON.parse(p.document.title), [0, 125000, 125000]);
    p.state = 1;
    p.time = 0;
    p.tick();
    assert.deepEqual(JSON.parse(p.document.title), [0, 125000, 125000]);
});

test("a player error cannot turn into an end-of-video report", () => {
    const p = fixture();
    p.config.events.onError({ data: 101 });
    p.state = 0;
    p.tick();
    assert.equal(p.document.title, "error:101");
});
