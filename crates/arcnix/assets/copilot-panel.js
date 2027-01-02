// The copilot panel. Replies arrive as HTML that Rust rendered with raw HTML shown as text and
// links and images left out; code blocks come as text with a Copy button.
(() => {
    const rendered = new WeakMap();
    let deferredSelection = false;
    function selectionInside(target) {
        const selection = document.getSelection?.();
        if (!selection || selection.isCollapsed || !selection.rangeCount) return false;
        const range = selection.getRangeAt(0);
        return target.contains(range.startContainer) || target.contains(range.endContainer);
    }
    function renderReplies() {
        deferredSelection = false;
        for (const host of document.querySelectorAll('.copilot-markdown-host')) {
            const target = host.querySelector('.copilot-markdown');
            const html = host.querySelector('.copilot-markdown-source')?.textContent;
            if (!target || html === undefined || rendered.get(target) === html) continue;
            if (rendered.has(target) && selectionInside(target)) {
                deferredSelection = true;
                continue;
            }
            rendered.set(target, html);
            const template = document.createElement('template');
            template.innerHTML = html;
            target.replaceChildren(template.content);
        }
    }
    document.addEventListener('selectionchange', () => {
        if (deferredSelection) renderReplies();
    });
    document.addEventListener('click', event => {
        const button = event.target.closest?.('.copilot-copy');
        const code = button?.closest('.copilot-code')?.querySelector('.copilot-code-text')?.textContent;
        if (code === undefined || !navigator.clipboard) return;
        navigator.clipboard.writeText(code).then(() => {
            button.classList.add('copied');
            setTimeout(() => button.classList.remove('copied'), 1500);
        }, () => {});
    });
    // The conversation follows new content while the person is at its end, and stays where they
    // scrolled otherwise.
    const pinned = new WeakMap();
    document.addEventListener('scroll', event => {
        const list = event.target.closest?.('.copilot-conversation');
        if (list) pinned.set(list, list.scrollHeight - list.scrollTop - list.clientHeight < 24);
    }, true);
    function follow() {
        for (const list of document.querySelectorAll('.copilot-conversation')) {
            if (pinned.get(list) !== false) list.scrollTop = list.scrollHeight;
        }
    }
    new MutationObserver(records => {
        if (records.every(record => {
            const target = record.target.nodeType === 1 ? record.target : record.target.parentElement;
            return target?.closest('.copilot-markdown');
        })) return;
        renderReplies();
        follow();
    }).observe(document, {childList: true, characterData: true, subtree: true});
    renderReplies();
    follow();

    // The splitter on the panel's left edge: the width follows the drag and is saved on release.
    const splitter = '.copilot-splitter';
    let drag;
    // The panel is docked beside the workspace: its bounds are the stylesheet's, measured
    // against the dock it shares with the workspace, so a drag saves what is shown.
    function geometry(handle) {
        const panel = handle.closest('.copilot-panel');
        const scale = panel.getBoundingClientRect().width / panel.offsetWidth || 1;
        const dock = (panel.parentElement?.getBoundingClientRect().width ?? window.innerWidth) / scale;
        const max = Math.min(720, Math.floor(dock * 0.6), Math.floor(dock - 360));
        return {
            panel, scale, width: panel.getBoundingClientRect().width / scale,
            min: 300, max: Math.max(300, max),
        };
    }
    function bounded(value, {min, max}) {
        return Math.max(min, Math.min(max, Math.round(value)));
    }
    function commit(panel, width) {
        const input = panel.querySelector('.copilot-width-input');
        if (!input) return;
        input.value = String(width);
        input.dispatchEvent(new Event('input', {bubbles: true}));
    }
    document.addEventListener('pointerdown', event => {
        const handle = event.target.closest?.(splitter);
        if (!handle || event.button !== 0 || drag) return;
        event.preventDefault();
        handle.focus({preventScroll: true});
        handle.setPointerCapture(event.pointerId);
        drag = {...geometry(handle), id: event.pointerId, x: event.clientX};
    });
    function update(event, end) {
        if (!drag || event.pointerId !== drag.id) return;
        // The panel is on the right: dragging left widens it.
        const width = bounded(drag.width - (event.clientX - drag.x) / drag.scale, drag);
        if (end) {
            if (Math.round(drag.width) !== width) commit(drag.panel, width);
            clear(event);
        } else {
            drag.panel.style.width = width + 'px';
        }
    }
    function clear(event) {
        if (!drag || event.pointerId !== drag.id) return;
        drag = undefined;
    }
    document.addEventListener('pointermove', event => update(event, false));
    document.addEventListener('pointerup', event => update(event, true));
    document.addEventListener('pointercancel', clear);
    document.addEventListener('lostpointercapture', clear);
    document.addEventListener('keydown', event => {
        const handle = event.target.closest?.(splitter);
        if (!handle || !['ArrowLeft', 'ArrowRight'].includes(event.key)) return;
        const panel = geometry(handle);
        event.preventDefault();
        event.stopPropagation();
        commit(panel.panel, bounded(panel.width + (event.key === 'ArrowLeft' ? 16 : -16), panel));
    }, true);
})();
