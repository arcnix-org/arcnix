// Glitty owns parsing, protocol replies and scrollback.
function glittyView(wrapper, options, scroll, control) {
    const root = document.createElement('div');
    root.className = 'glitty';
    const rows = document.createElement('div');
    rows.className = 'glitty-lines';
    rows.setAttribute('role', 'log');
    const cursor = document.createElement('div');
    cursor.className = 'glitty-cursor';
    const hint = document.createElement('span');
    hint.className = 'glitty-suggestion';
    hint.setAttribute('aria-hidden','true');
    hint.hidden = true;
    const composition = document.createElement('span');
    composition.className = 'composition-view';
    composition.hidden = true;
    const textarea = document.createElement('textarea');
    textarea.setAttribute('aria-label', 'Terminal');
    textarea.spellcheck = false;
    textarea.autocapitalize = 'off';
    const meter = document.createElement('span');
    meter.textContent = 'M'.repeat(32);
    meter.className = 'glitty-meter';
    const track = document.createElement('div');
    track.className = 'glitty-track';
    const spacer = document.createElement('div');
    track.appendChild(spacer);
    root.append(rows, cursor, meter, textarea, track, composition, hint);
    wrapper.appendChild(root);

    let cols = 80, height = 24, cw = 8, ch = 16;
    let frame = {}, barPosition = 0;
    let send, resize, customKey, selectionChanged;
    const controller = new AbortController();
    const signal = controller.signal;
    function styleSpan(span) {
        span.style.color = span.fg || 'inherit';
        span.style.backgroundColor = span.bg || 'transparent';
    }
    function placeCursor() {
        const [x, y] = frame.cursor || [0,0];
        cursor.hidden = !frame.cursor;
        hint.style.left = x*cw+'px';
        hint.style.top = y*ch+'px';
        cursor.dataset.style = options.cursorStyle;
        cursor.classList.toggle('blinking', options.cursorBlink);
        composition.style.left = cursor.style.left = textarea.style.left = x*cw+'px';
        composition.style.top = cursor.style.top = textarea.style.top = y*ch+'px';
    }
    function fit() {
        if (!root.clientWidth || !root.clientHeight) return;
        root.style.fontFamily = options.fontFamily;
        root.style.fontSize = options.fontSize+'px';
        cw = meter.getBoundingClientRect().width / 32;
        ch = Math.ceil(meter.getBoundingClientRect().height);
        if (!cw || !ch) return;
        root.style.setProperty('--cw', cw+'px');
        root.style.setProperty('--ch', ch+'px');
        const w = Math.max(2,Math.min(500, Math.floor((root.clientWidth-15)/cw)));
        const h = Math.max(1,Math.min(300, Math.floor(root.clientHeight/ch)));
        if (cols !== w || height !== h) {
            cols = w;
            height = h;
            resize?.({cols,rows:h});
        }
        placeCursor();
    }
    function draw(next) {
        if (selection && next.lines.length) clearSelection();
        frame = next;
        hint.textContent = options.suggestions && frame.cursor && !frame.alternate && !frame.offset ? frame.suggestion || '' : '';
        hint.hidden = !hint.textContent || !composition.hidden;
        while (rows.childElementCount < frame.rows) rows.appendChild(document.createElement('div'));
        while (rows.childElementCount > frame.rows) rows.lastChild.remove();
        for (const [y, runs] of frame.lines) {
            const line = rows.children[y];
            if (!line) continue;
            const fragment = document.createDocumentFragment();
            for (const [text, col, fg, bg, style] of runs) {
                const span = document.createElement('span');
                span.textContent = text;
                span.style.position = 'absolute';
                span.style.left = 'calc(var(--cw) * '+col+')';
                span.fg = fg;
                span.bg = bg;
                styleSpan(span);
                if (style & 1) span.style.fontWeight = 'bold';
                if (style & 2) span.style.fontStyle = 'italic';
                span.style.textDecoration = [(style&4)?'underline':'',(style&8)?'line-through':''].join(' ');
                if (style & 16) span.style.opacity = '0.65';
                fragment.appendChild(span);
            }
            line.replaceChildren(fragment);
        }
        placeCursor();
        track.hidden = !frame.history;
        if (frame.history) {
            spacer.style.height = (root.clientHeight + frame.history*ch)+'px';
            track.scrollTop = (frame.history - frame.offset)*ch;
            barPosition = track.scrollTop;
        }
    }
    track.addEventListener('scroll', () => {
        const delta = Math.round((barPosition-track.scrollTop)/ch);
        if (delta) {
            barPosition = track.scrollTop;
            scroll(delta);
        }
    });
    // Focusing the menu or the IME textarea collapses Chromium's DOM selection.
    // Retain the selected text until a new gesture, input or frame replaces it.
    let selection = '';
    function selected() {
        const sel = getSelection();
        if (sel && rows.contains(sel.anchorNode) && rows.contains(sel.focusNode)) {
            selection = sel.toString();
        }
        return selection;
    }
    function clearSelection() {
        selection = '';
        const sel = getSelection();
        if (rows.contains(sel?.anchorNode)) sel.removeAllRanges();
        selectionChanged?.();
    }
    document.addEventListener('selectionchange', () => selectionChanged?.(), {signal});
    function input(value) {
        if (!options.disableStdin && value) {
            hint.hidden = true;
            if (selected() && !value.startsWith('\x1b[')) clearSelection();
            if (frame.offset) scroll(0);
            send(value);
        }
    }
    function paste(text) {
        const value = text.replace(/\r\n|\n/g, '\r');
        input(frame.bracketed ? '\x1b[200~'+value.replace(/\x1b/g,'')+'\x1b[201~' : value);
    }
    textarea.addEventListener('paste', event => {
        event.preventDefault();
        paste(event.clipboardData.getData('text/plain'));
    });
    // Let the browser commit ordinary text, dead keys and IME compositions.
    textarea.addEventListener('input', event => {
        if (event.isComposing) return;
        input(textarea.value);
        textarea.value = '';
    });
    textarea.addEventListener('compositionupdate', event => {
        hint.hidden = true;
        composition.textContent = event.data;
        composition.hidden = !event.data;
    });
    textarea.addEventListener('compositionend', () => {
        composition.hidden = true;
        composition.textContent = '';
        // Some engines only deliver the final input before compositionend.
        setTimeout(() => {
            if (!signal.aborted && textarea.value) {
                input(textarea.value);
                textarea.value = '';
            }
        });
    });
    textarea.addEventListener('focus', () => { if (frame.focus) input('\x1b[I'); });
    textarea.addEventListener('blur', () => { if (frame.focus) input('\x1b[O'); });
    const arrows = {ArrowUp:'A', ArrowDown:'B', ArrowRight:'C', ArrowLeft:'D', Home:'H', End:'F'};
    const tilde = {Insert:2,Delete:3,PageUp:5,PageDown:6,F5:15,F6:17,F7:18,F8:19,F9:20,F10:21,F11:23,F12:24};
    textarea.addEventListener('keydown', event => {
        if (event.isComposing || event.keyCode === 229 || !customKey(event) ||
            event.getModifierState('AltGraph') || event.metaKey) return;
        const k = event.key, mod = 1 + event.shiftKey + 2*event.altKey + 4*event.ctrlKey;
        let value;
        if (mod===1 && k==='ArrowRight' && !options.disableStdin && options.suggestions &&
            !hint.hidden && hint.textContent && !selected() && hint.getClientRects().length &&
            hint.getBoundingClientRect().right <= root.getBoundingClientRect().right - 12) {
            event.preventDefault();
            hint.hidden = true;
            control({kind:'accept_suggestion', revision:frame.revision, suffix:hint.textContent});
            return;
        }
        if (mod===1 && k==='Enter' && !options.disableStdin) {
            event.preventDefault();
            hint.hidden = true;
            if (selected()) clearSelection();
            if (frame.offset) scroll(0);
            control({kind:'submit'});
            return;
        }
        if (event.shiftKey && (k==='PageUp' || k==='PageDown')) {
            event.preventDefault();
            scroll((k==='PageUp'?1:-1)*height);
            return;
        }
        if (arrows[k]) value = (mod>1 ? '\x1b[1;'+mod : frame.app_cursor ? '\x1bO' : '\x1b[')+arrows[k];
        else if (tilde[k]) value = '\x1b['+tilde[k]+(mod>1?';'+mod:'')+'~';
        else if (/^F[1-4]$/.test(k)) value = (mod>1?'\x1b[1;'+mod:'\x1bO')+'PQRS'[Number(k[1])-1];
        else if (k==='Enter') value = '\r';
        else if (k==='Tab') value = event.shiftKey ? '\x1b[Z' : '\t';
        else if (k==='Backspace') value = event.ctrlKey ? '\b' : '\x7f';
        else if (event.ctrlKey && k.length===1 && /[@a-zA-Z\[\\\]\^_ ]/.test(k)) value = String.fromCharCode(k.toUpperCase().charCodeAt(0)&31);
        else if (event.altKey && k.length===1) value = '\x1b'+k;
        if (value) { event.preventDefault(); input(value); }
    });

    const focus = () => textarea.focus({preventScroll:true});
    function mouse(event, button, release=false) {
        if (!frame.mouse || event.shiftKey || button===2) return false;
        const box = rows.getBoundingClientRect();
        const x = Math.floor((event.clientX-box.left)/cw)+1, y = Math.floor((event.clientY-box.top)/ch)+1;
        if (x < 1 || y < 1 || x > cols || y > height) return false;
        if (frame.sgr_mouse) input('\x1b[<'+button+';'+x+';'+y+(release?'m':'M'));
        else if (x<=95 && y<=95) input('\x1b[M'+String.fromCharCode(32+(release?3:button),32+x,32+y));
        event.preventDefault();
        return true;
    }
    rows.addEventListener('mousedown', e => { if (e.button===0) clearSelection(); focus(); mouse(e,e.button); });
    // Chromium's default mousedown action can focus the desktop canvas.
    // Restore input after selection, without suppressing native drag selection.
    rows.addEventListener('mouseup', e => {
        mouse(e,e.button,true);
        if (e.button === 0 && !selected()) focus();
    });
    rows.addEventListener('mousemove', e => {
        if (frame.motion || (frame.drag && e.buttons)) {
            mouse(e, 32 + (e.buttons & 1 ? 0 : e.buttons & 4 ? 1 : 3));
        }
    });
    rows.addEventListener('wheel', e => {
        if (mouse(e, e.deltaY < 0 ? 64 : 65)) return;
        e.preventDefault();
        const up = e.deltaY < 0;
        if (frame.alternate) input((frame.app_cursor?'\x1bO':'\x1b[')+(up?'A':'B'));
        else scroll(up?3:-3);
    }, {passive:false});

    const term = {
        get cols() { return cols; }, get rows() { return height; },
        get buffer() { return {active:{cursorX:frame.cursor?.[0]||0,cursorY:frame.cursor?.[1]||0}}; },
        options: new Proxy(options, {set(obj, name, value) {
            obj[name] = value;
            if (name==='suggestions' && !value) { hint.hidden=true; hint.textContent=''; }
            if (name==='theme') {
                root.style.setProperty('--selection',value.selectionBackground);
                root.style.setProperty('--selection-text',value.selectionForeground);
                root.style.setProperty('--cursor',value.cursor);
            } else if (name.startsWith('cursor')) placeCursor();
            return true;
        }}),
        textarea, focus, input, paste, draw,
        onData(fn) { send = fn; },
        onResize(fn) { resize = fn; },
        onSelectionChange(fn) { selectionChanged = fn; },
        attachCustomKeyEventHandler(fn) { customKey = fn; },
        hasSelection: () => !!selected(), getSelection: selected,
        selectAll() {
            getSelection().selectAllChildren(rows);
            selected();
            selectionChanged?.();
        },
        dispose() { controller.abort(); }
    };
    return {term,fit:{fit}};
}
