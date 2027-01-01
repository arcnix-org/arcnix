// Measure the live reading area so fitting follows window, dock, and Desktop changes.
(() => {
    function reader(panel) {
        let stage, sheet, documentId, savedZoom, mode = 'page', scale = 1;
        // The full page remains usable while a single viewport is refined.
        // 120 ms absorbs brief mid-scroll pauses (~100 ms) so Hayro does not
        // start an uninterruptible interpretation pass unnecessarily.
        let timer;
        function refine() {
            clearTimeout(timer);
            timer = setTimeout(() => {
                if (!sheet?.isConnected || !stage.clientWidth || !stage.clientHeight) return;
                const box = sheet.getBoundingClientRect(), view = stage.getBoundingClientRect();
                const w = Math.round(box.width), h = Math.round(box.height);
                const left = view.left + stage.clientLeft, top = view.top + stage.clientTop;
                const x = Math.max(0, Math.floor(left - box.left));
                const y = Math.max(0, Math.floor(top - box.top));
                const right = Math.min(w, Math.ceil(left + stage.clientWidth - box.left));
                const bottom = Math.min(h, Math.ceil(top + stage.clientHeight - box.top));
                const page = sheet.querySelector('.pdf-region-page').textContent;
                const bridge = panel.querySelector('.pdf-region-command');
                bridge.value = [documentId, page, w, h, x, y, right-x, bottom-y].join(':');
                bridge.dispatchEvent(new Event('input', {bubbles: true}));
            }, 120);
        }
        function layout() {
            if (!sheet || !stage.clientWidth || !stage.clientHeight) return;
            const base = Number(sheet.querySelector('.pdf-page-width').textContent);
            const height = Number(sheet.querySelector('.pdf-page-height').textContent);
            const style = getComputedStyle(stage);
            const widthSpace = stage.clientWidth - parseFloat(style.paddingLeft) - parseFloat(style.paddingRight);
            const heightSpace = stage.clientHeight - parseFloat(style.paddingTop) - parseFloat(style.paddingBottom);
            if (mode === 'width') scale = widthSpace / base;
            if (mode === 'page') scale = Math.min(widthSpace / base, heightSpace / height);
            const width = Math.max(1, Math.floor(base * scale)) + 'px';
            if (sheet.style.width !== width) sheet.style.width = width;
            fitPdfText(sheet);
            refine();
            const label = Number((scale * 100).toFixed(1)) + '%';
            const field = panel.querySelector('.pdf-zoom-input');
            if (field !== document.activeElement) field.value = label;
            const status = panel.querySelector('.pdf-scale');
            if (status.textContent !== label) status.textContent = label;
            panel.querySelector('.pdf-fit').setAttribute('aria-pressed', String(mode === 'page'));
            panel.querySelector('.pdf-width').setAttribute('aria-pressed', String(mode === 'width'));
        }
        let frame;
        function scheduleLayout() {
            if (frame) return;
            frame = requestAnimationFrame(() => { frame = 0; layout(); });
        }
        const resize = new ResizeObserver(scheduleLayout);
        function sync() {
            const nextId = panel.querySelector('.pdf-document-id')?.textContent;
            const nextSheet = panel.querySelector('.pdf-sheet');
            const nextZoom = panel.querySelector('.pdf-zoom-mode')?.textContent || 'page';
            const newDocument = documentId !== nextId;
            const newSheet = sheet !== nextSheet;
            if (!newDocument && !newSheet && savedZoom === nextZoom) return;
            savedZoom = nextZoom;
            mode = nextZoom === 'page' || nextZoom === 'width' ? nextZoom : 'scale';
            if (mode === 'scale') scale = Number(nextZoom) / 100;
            if (!newDocument && !newSheet) { layout(); return; }
            clearTimeout(timer);
            stage?.removeEventListener('scroll', refine);
            resize.disconnect();
            documentId = nextId;
            sheet = nextSheet;
            stage = panel?.querySelector('.pdf-stage');
            if (!stage) return;
            stage.scrollTop = stage.scrollLeft = 0;
            if (sheet) {
                stage.addEventListener('scroll', refine, {passive:true});
                resize.observe(stage);
                resize.observe(sheet);
                layout();
            } else {
                panel.querySelector('.pdf-scale').textContent = '';
                panel.querySelector('.pdf-zoom-input').value = '';
            }
        }
        // Placement is normalized to the live sheet. The worker applies the inverse
        // PDF page transform, including rotation, crop and PDF's bottom-left origin.
        panel.addEventListener('pointerdown', event => {
            if (event.button !== 0 || !sheet?.contains(event.target)) return;
            const highlight = panel.querySelector('.pdf-highlight[aria-pressed=true]');
            if (!highlight && !panel.querySelector('.pdf-text[aria-pressed=true]')) return;
            const target = sheet, id = documentId, page = +sheet.querySelector('.pdf-region-page').textContent;
            const point = e => {
                const b = target.getBoundingClientRect();
                return [(e.clientX-b.left)/b.width, (e.clientY-b.top)/b.height].map(x=> Math.min(1,Math.max(0,x)));
            };
            const [x,y] = point(event);
            event.preventDefault();
            target.setPointerCapture(event.pointerId);
            function move(e) {
                if (!highlight || e.pointerId !== event.pointerId) return;
                const [u,v] = point(e);
                target.style.setProperty('--selection', [Math.min(y,v),1-Math.max(x,u),1-Math.max(y,v),Math.min(x,u)].map(f=>100*f+'%').join(' '));
                target.classList.add('pdf-marking');
            }
            function finish(e) {
                if (e.pointerId !== event.pointerId) return;
                target.removeEventListener('pointermove', move);
                target.removeEventListener('pointerup', finish);
                target.removeEventListener('lostpointercapture', finish);
                target.classList.remove('pdf-marking');
                if (e.type !== 'pointerup' || target !== sheet || !target.isConnected) return;
                const [u,v] = point(e);
                if (highlight && (Math.abs(u-x)<0.002 || Math.abs(v-y)<0.002)) return;
                const input = panel.querySelector('.pdf-placement');
                if (!input) return;
                input.value = JSON.stringify([String(id),page,[x,y,u,v]]);
                input.dispatchEvent(new Event('input',{bubbles:true}));
                input.value = '';
            }
            target.addEventListener('pointermove', move);
            target.addEventListener('pointerup', finish);
            target.addEventListener('lostpointercapture', finish);
        });
        function remember() {
            const bridge = panel.querySelector('.pdf-zoom-command');
            bridge.value = documentId + ':' + (mode === 'scale' ? Number((scale * 100).toFixed(3)) : mode);
            bridge.dispatchEvent(new Event('input', {bubbles: true}));
        }
        // Apply a typed percentage on Enter or when leaving the field.
        function applyPercentage(field) {
            const match = /^(\d+(?:\.\d+)?|\.\d+)\s*%?$/.exec(field.value.trim());
            const percent = match ? Number(match[1]) : NaN;
            if (Number.isFinite(percent) && percent >= 10 && percent <= 400) {
                mode = 'scale';
                scale = percent / 100;
                remember();
            }
            field.value = Number((scale * 100).toFixed(1)) + '%';
            layout();
        }
        panel.addEventListener('change', e => {
            if (sheet && e.target.matches('.pdf-zoom-input')) applyPercentage(e.target);
        });
        panel.addEventListener('keydown', e => {
            if (sheet && e.key === 'Enter' && e.target.matches('.pdf-zoom-input')) {
                e.preventDefault();
                applyPercentage(e.target);
            }
        });
        function zoom(factor) {
            mode = 'scale';
            scale = Math.min(4, Math.max(0.1, scale * factor));
            remember();
            layout();
        }
        panel.addEventListener('click', e => {
            const button = e.target.closest?.('.pdf-reader button');
            if (!button || button.disabled || !sheet) return;
            if (button.matches('.viewer-in')) zoom(1.25);
            if (button.matches('.viewer-out')) zoom(0.8);
            if (button.matches('.pdf-fit, .pdf-width')) {
                mode = button.matches('.pdf-fit') ? 'page' : 'width';
                remember();
                layout();
            }
        });
        panel.addEventListener('wheel', e => {
            if (!e.ctrlKey || !sheet || !stage.contains(e.target) || !e.deltaY) return;
            e.preventDefault();
            zoom(e.deltaY < 0 ? 1.25 : 0.8);
        }, {passive: false});
        return {sync, dispose() {
            clearTimeout(timer);
            stage?.removeEventListener('scroll', refine);
            resize.disconnect();
            cancelAnimationFrame(frame);
        }};
    }
    const readers = new Map();
    function syncReaders() {
        for (const [panel, controller] of readers) {
            if (!panel.isConnected) { controller.dispose(); readers.delete(panel); }
        }
        for (const panel of document.querySelectorAll('.pdf-reader')) {
            if (!panel.querySelector('.pdf-zoom-input')) continue;
            if (!readers.has(panel)) readers.set(panel, reader(panel));
            readers.get(panel).sync();
        }
    }
    new MutationObserver(syncReaders).observe(document, {childList: true, subtree: true, characterData: true});
    syncReaders();
    document.addEventListener('keydown', e => {
        const panel = document.querySelector('.desktop-window.active:not(.hidden) .pdf-reader');
        if (panel?.getClientRects().length && (e.metaKey || e.ctrlKey) && !e.defaultPrevented &&
            !e.isComposing && !e.altKey && !e.target.closest?.('input, textarea, select, [contenteditable]') &&
            !document.querySelector('[role="dialog"]:not(.hidden)')) {
            const action = {s:e.shiftKey?'pdf-copy':'pdf-save',z:e.shiftKey?'pdf-redo':'pdf-undo',y:'pdf-redo'}[e.key.toLowerCase()];
            const button = action && panel.querySelector('.'+action);
            if (button) { e.preventDefault(); button.click(); }
        }
        if (!panel?.getClientRects().length ||
            e.defaultPrevented || e.isComposing || e.metaKey || e.ctrlKey || e.altKey ||
            e.target.closest?.('input, textarea, select, [contenteditable], [role="dialog"]') ||
            document.querySelector('[role="dialog"]:not(.hidden)')) return;
        const action = {ArrowLeft: 'viewer-previous', PageUp: 'viewer-previous',
            ArrowRight: 'viewer-next', PageDown: 'viewer-next', '+': 'viewer-in', '=': 'viewer-in',
            '-': 'viewer-out', '0': 'pdf-fit', w: 'pdf-width', f: 'viewer-fullscreen'}[e.key];
        if (action) {
            e.preventDefault();
            panel.querySelector('.' + action)?.click();
        }
    });
})();
