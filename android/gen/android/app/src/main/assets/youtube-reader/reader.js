// Runs in the isolated extension world for the selected top-level feed only.
// A native tab has to explicitly accept this page before any tiles are read.
(async () => {
    "use strict";
    const name = "plex_video_reader";
    const page = videoCards.page(location.href);
    if (!page || window !== window.top) return;
    const send = data => browser.runtime.sendNativeMessage(name, {page, ...data}).catch(() => false);
    let timer, active = false, previous = "", turn = 0;
    const current = () => !document.hidden && videoCards.page(location.href) === page;
    const observer = new MutationObserver(schedule);
    function stop() {
        active = false;
        turn++;
        observer.disconnect();
        clearTimeout(timer);
        timer = null;
    }
    function schedule() {
        if (timer || !active || !current()) return;
        timer = setTimeout(scan, 350);
    }
    async function scan() {
        timer = null;
        if (!active || !current()) return;
        const caller = turn;
        const videos = videoCards.read(document);
        const serialized = JSON.stringify(videos);
        if (serialized === previous) return;
        previous = serialized;
        if (!await send({videos}) && caller === turn) stop();
    }
    async function start() {
        if (active || !current()) return;
        const caller = ++turn;
        if (!await send({ready: true}) || caller !== turn || !current()) return;
        active = true;
        previous = "";
        observer.observe(document.body, {childList: true, subtree: true, characterData: true,
            attributes: true, attributeFilter: ["href", "hidden", "aria-hidden"]});
        schedule();
    }
    document.addEventListener("visibilitychange", () => document.hidden ? stop() : start());
    window.addEventListener("pagehide", stop);
    window.addEventListener("pageshow", start);
    // A long page can begin as a skeleton. Never request or scroll more pages.
    window.addEventListener("scroll", schedule, {passive: true});
    await start();
})();
