// Read only rendered video tiles. No page scripts, form fields or network access.
const videoCards = (() => {
    "use strict";
    const hosts = new Set(["m.youtube.com", "www.youtube.com"]);
    const pages = new Map([["/", "recommended"], ["/feed/subscriptions", "subscriptions"],
        ["/feed/history", "history"]]);
    const id = /^[A-Za-z0-9_-]{11}$/;
    const cards = [
        "ytm-rich-item-renderer", "ytm-video-with-context-renderer", "ytm-compact-video-renderer",
        "ytm-video-renderer", "ytm-media-item", "ytm-playlist-video-renderer",
        "ytm-shorts-lockup-view-model", "ytm-reel-item-renderer", "ytd-reel-item-renderer",
        "yt-lockup-view-model", ".yt-lockup-view-model", ".ytLockupViewModelHost",
        "ytd-rich-grid-media", "ytd-video-renderer", "ytd-grid-video-renderer",
        "ytd-playlist-video-renderer", "ytd-rich-item-renderer"
    ].join(",");
    const skip = "[hidden], [aria-hidden=true], ytm-ad-slot-renderer, ytd-ad-slot-renderer, " +
        "ytd-display-ad-renderer, ytm-promoted-video-renderer, ytd-promoted-video-renderer, " +
        "ytd-in-feed-ad-layout-renderer, ytm-in-feed-ad-layout-renderer, ytm-promoted-sparkles-web-renderer";

    function youtube(href) {
        try {
            const url = new URL(href, "https://m.youtube.com/");
            return url.protocol === "https:" && hosts.has(url.host) && !url.username && !url.password
                ? url : null;
        } catch { return null; }
    }

    function videoId(href) {
        const url = youtube(href);
        if (!url) return null;
        const ids = url.pathname === "/watch" ? url.searchParams.getAll("v") : [];
        const name = ids.length === 1 ? ids[0] :
            url.pathname.match(/^\/(?:live|shorts)\/([A-Za-z0-9_-]{11})$/)?.[1];
        return name && id.test(name) ? name : null;
    }

    function clean(text, size = 240) {
        return Array.from((text || "").replace(/[\x00-\x1f\x7f-\x9f\u202a-\u202e\u2066-\u2069]/g, " ")
            .replace(/\s+/g, " ").trim()).slice(0, size).join("");
    }

    function text(node, selectors) {
        for (const selector of selectors) {
            const el = node.querySelector(selector);
            if (el?.getClientRects().length && clean(el.innerText)) return clean(el.innerText);
        }
        return "";
    }

    function duration(label) {
        const digits = (label || "").trim().replace(/[\u200e\u200f]/g, "");
        if (!/^(?:\d{1,3}:)?\d{1,2}:[0-5]\d$/.test(digits)) return 0;
        const parts = digits.split(":").map(Number);
        if (parts.length === 3 && parts[1] >= 60) return 0;
        const seconds = parts.reduce((sum, n) => sum * 60 + n, 0);
        return seconds <= 604800 ? seconds * 1000 : 0;
    }

    function progress(tile) {
        const bars = tile.querySelectorAll("#progress.ytd-thumbnail-overlay-resume-playback-renderer, " +
            "ytd-thumbnail-overlay-resume-playback-renderer #progress, " +
            "ytm-thumbnail-overlay-resume-playback-renderer [style*='%'], .thumbnail-overlay-resume-playback-progress, " +
            "[class*='WatchedProgressBar'], [class*='watched-progress-bar'], [class*='resume-playback-progress'], " +
            "yt-thumbnail-overlay-progress-bar-view-model [style*='%'], .ytThumbnailOverlayProgressBarViewModelProgressBar");
        for (const bar of bars) {
            if (!bar.getClientRects().length) continue;
            const percent = bar.style.width.match(/^(\d{1,3}(?:\.\d+)?)%$/);
            if (percent && Number(percent[1]) <= 100) return Math.floor(Number(percent[1]));
        }
        return 0;
    }

    function read(root) {
        // A signed-out Home can still show public suggestions. A visible
        // sign-in prompt must never replace someone's previous feed.
        for (const prompt of root.querySelectorAll("ytm-sign-in-promo-renderer, ytd-sign-in-promo-renderer, " +
            "a[href^='/signin'], a[href^='https://accounts.google.com/ServiceLogin'], " +
            "a[href^='https://www.youtube.com/signin'], a[href^='https://m.youtube.com/signin']")) {
            if (prompt.getClientRects().length && !prompt.closest(skip) && !prompt.closest(cards)) return [];
        }
        const videos = new Map();
        for (const anchor of root.querySelectorAll("a[href*='/watch?'], a[href*='/shorts/'], a[href*='/live/']")) {
            const key = videoId(anchor.getAttribute("href"));
            if (!key || videos.has(key) || anchor.closest(skip)) continue;
            const tile = anchor.closest(cards);
            if (!tile || !tile.getClientRects().length || tile.querySelector("ytm-ad-slot-renderer,ytd-ad-slot-renderer")) continue;
            const title = text(tile, ["#video-title", ".yt-lockup-metadata-view-model__title", ".ytLockupMetadataViewModelTitle",
                ".media-item-headline", ".compact-media-item-headline", ".shortsLockupViewModelHostMetadataTitle",
                ".shortsLockupViewModelHostOutsideMetadataTitle", ".reel-item-endpoint-title", "h3", "h4"]) ||
                clean(anchor.getAttribute("title"));
            if (!title) continue;
            const by = tile.querySelector("a[href^='/channel/'], a[href^='/@'], a[href^='/user/'], a[href^='/c/']");
            const channel = by?.getAttribute("href")?.match(/^\/channel\/(UC[A-Za-z0-9_-]{22})(?:[/?#]|$)/)?.[1] || "";
            const author = clean(text(tile, ["ytd-channel-name", ".ytmBadgeAndBylineRendererItemByline",
                "ytm-badge-and-byline-renderer .yt-core-attributed-string",
                ".media-item-byline .yt-core-attributed-string", ".compact-media-item-byline .yt-core-attributed-string",
                ".yt-content-metadata-view-model__metadata-row:first-child .yt-core-attributed-string",
                ".ytContentMetadataViewModelMetadataRow:first-child .yt-core-attributed-string",
                ".slim-video-metadata-author", ".yt-lockup-metadata-view-model__metadata a[href^='/@']"]) ||
                by?.innerText || by?.getAttribute("aria-label"), 120);
            let length = 0;
            for (const el of tile.querySelectorAll("ytm-thumbnail-overlay-time-status-renderer, " +
                "ytd-thumbnail-overlay-time-status-renderer, .badge-shape-wiz__text, .ytBadgeShapeText, " +
                ".yt-badge-shape__text, .time-status, .video-time, [class*='ThumbnailBadge']")) {
                if (el.getClientRects().length && (length = duration(el.innerText))) break;
            }
            videos.set(key, {id: key, title, author, channel, duration: length, percent: progress(tile)});
            if (videos.size === 120) break;
        }
        return Array.from(videos.values());
    }

    return {page: href => pages.get(youtube(href)?.pathname), read, videoId, duration, clean};
})();
