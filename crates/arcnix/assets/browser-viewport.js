// Keep native child surfaces inside their DOM windows. Subtract the rectangles
// of apps and overlays above each surface before exposing the native view.
(() => {
    const APPS = ['browser', 'pgadmin', 'office', 'player'];
    const ALL_SURFACES = APPS.map(app => `.desktop-window.app-${app}`).join(',');
    const OPEN_SURFACES = APPS.map(app => `.desktop-window.app-${app}:not(.hidden)`).join(',');
    const OVERLAY_SELECTOR =
        '.file-context-menu,.file-actions-menu,.terminal-context-menu[data-positioned],.desktop-context-menu,.desktop-icon-menu,.sapid-tooltip,.desktop-clock-tooltip,.window-tabs-menu:popover-open,.editor-menu-popup:popover-open';
    const clipByApp = new Map(APPS.map(app => [app, nativeSurfaceRegionClipping(app)]));
    const previous = new WeakMap();
    const watched = new Set();
    let frame = 0;
    let openActive = false;
    const resize = new ResizeObserver(schedule);

    function rect(element) {
        if (!element || element.closest('.hidden,[hidden]') || !element.getClientRects().length) return null;
        const { left, top, right, bottom } = element.getBoundingClientRect();
        const scale = window.devicePixelRatio || 1;
        const box = {
            left: Math.round(left * scale),
            top: Math.round(top * scale),
            right: Math.round(right * scale),
            bottom: Math.round(bottom * scale),
        };
        return box.left < box.right && box.top < box.bottom ? box : null;
    }

    function appOf(windowElement) {
        for (const app of APPS) {
            if (windowElement.classList.contains(`app-${app}`)) return app;
        }
        return null;
    }

    function sync() {
        frame = 0;
        const next = new Set();
        const layerCache = new WeakMap();
        let anyOpen = false;
        let animating = false;

        for (const browser of document.querySelectorAll(ALL_SURFACES)) {
            const app = appOf(browser);
            const bridge = app && browser.querySelector('.browser-viewport-input');
            if (!bridge) continue;
            const isHidden = browser.classList.contains('hidden') || browser.hasAttribute('hidden');
            if (isHidden && !previous.has(bridge)) continue;
            if (!isHidden) anyOpen = true;
            if (syncWindow(browser, app, bridge, isHidden, next, layerCache)) {
                animating = true;
            }
        }

        openActive = anyOpen;
        for (const node of watched) {
            if (!next.has(node)) {
                resize.unobserve(node);
                watched.delete(node);
            }
        }
        for (const node of next) {
            if (!watched.has(node)) {
                resize.observe(node);
                watched.add(node);
            }
        }
        if (animating) schedule();
    }

    function layerCacheGet(cache, layer, canvas) {
        let ctx = cache.get(layer);
        if (!ctx) {
            const windows = Array.from(layer.querySelectorAll('.desktop-window:not(.hidden)'));
            const ranks = new Map(windows.map(w => [w, Number(getComputedStyle(w).zIndex) || 0]));
            ctx = {
                windows,
                ranks,
                menubar: canvas.parentElement?.querySelector('.desktop-menubar') ?? null,
                dock: canvas.querySelector('.desktop-dock-zone'),
                overlays: Array.from(canvas.querySelectorAll(OVERLAY_SELECTOR)),
                preview: document.querySelector('.window-tab-preview'),
            };
            cache.set(layer, ctx);
        }
        return ctx;
    }

    function syncWindow(browser, app, bridge, isHidden, next, layerCache) {
        const clipRegions = clipByApp.get(app);
        const surface = browser.querySelector(app === 'player' ? '.remote-player-screen' : '.browser-surface');
        const canvas = browser.closest('.desktop-canvas');
        const layer = browser.closest('.desktop-window-layer');
        if (!canvas || !layer) return false;
        const frameElement = clipRegions ? canvas : layer;
        const ctx = layerCacheGet(layerCache, layer, canvas);
        const dock = clipRegions ? ctx.dock : null;
        if (!isHidden) {
            for (const node of [surface, frameElement, dock, ctx.menubar, ...ctx.windows]) {
                if (node) next.add(node);
            }
        }
        const visibleFrame = rect(frameElement);
        const surfaceBox = isHidden ? null : rect(surface);
        const area = visibleFrame && surfaceBox && !layer.classList.contains('window-overview') && !browser.closest('[inert]')
            && surfaceBox.right > visibleFrame.left && surfaceBox.left < visibleFrame.right
            && surfaceBox.bottom > visibleFrame.top && surfaceBox.top < visibleFrame.bottom ? surfaceBox : null;
        const top = area?.top;
        const rank = ctx.ranks.get(browser) ?? (Number(getComputedStyle(browser).zIndex) || 0);
        const blockers = area ? ctx.windows.filter(other => other !== browser && (ctx.ranks.get(other) ?? 0) > rank) : [];
        const drawer = app === 'player' && browser.querySelector('.app-settings-drawer');
        const visibleDrawer = drawer && getComputedStyle(drawer).visibility === 'visible' ? drawer : null;
        const clip = area ? [visibleDrawer, ctx.preview, ctx.menubar, dock, ...blockers, ...ctx.overlays].map(rect).filter(box => box
            && box.right > area.left && box.left < area.right && box.bottom > top && box.top < area.bottom
        ).slice(0, 32) : [];
        const epoch = Number(browser.querySelector('.browser-epoch').textContent);
        const serialized = JSON.stringify({epoch, area, frame: visibleFrame, clip});
        if (serialized !== previous.get(bridge)) {
            previous.set(bridge, serialized);
            bridge.value = serialized;
            bridge.dispatchEvent(new Event('input', {bubbles: true}));
        }
        return Boolean(
            area && [visibleDrawer, ctx.menubar, ...ctx.windows].some(
                element => element?.getAnimations().some(animation => animation.playState === 'running')
            )
        );
    }

    function schedule() {
        if (!frame) frame = requestAnimationFrame(sync);
    }

    function scheduleIfActive() {
        if (openActive || document.querySelector(OPEN_SURFACES)) schedule();
    }

    new MutationObserver(scheduleIfActive).observe(document, {
        subtree: true, childList: true, attributes: true,
        attributeFilter: ['class', 'hidden', 'inert', 'style', 'data-positioned', 'aria-pressed', 'data-retracting'],
    });
    addEventListener('resize', scheduleIfActive);
    document.addEventListener('toggle', scheduleIfActive, true);
    addEventListener('scroll', scheduleIfActive, true);
    function overlayHover(event) {
        if (!openActive) return;
        const clock = event.target.closest?.('.desktop-dock .desktop-panel-clock');
        if (event.target.closest?.('.desktop-menubar-overlay') ||
            (clock && event.relatedTarget?.closest?.('.desktop-panel-clock') !== clock)) schedule();
    }
    document.addEventListener('pointerover', overlayHover, true);
    document.addEventListener('pointerout', overlayHover, true);
    for (const event of ['focusin', 'focusout', 'transitionrun']) {
        document.addEventListener(event, e => {
            if (openActive && e.target.closest?.('.desktop-menubar')) schedule();
        }, true);
    }
    scheduleIfActive();
})();
(() => {
    document.addEventListener('keydown', event => {
        const browser = event.target.closest?.('.desktop-window.app-browser.active');
        if (!browser || browser.closest('[inert]') || event.isComposing) return;
        if (event.ctrlKey && !event.altKey && !event.shiftKey && event.key.toLowerCase() === 'l') {
            const address = browser.querySelector('.browser-address');
            address?.focus();
            address?.select();
        } else {
            return;
        }
        event.preventDefault();
        event.stopImmediatePropagation();
    }, true);
})();
