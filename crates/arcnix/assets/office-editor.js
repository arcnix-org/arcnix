// Only browser editing and selection live here. Syntra owns the source,
// layout, run styles, embedded objects and validated Glory window splices.
window.startWriter = async ({ root, get, actions, post, scan }) => {
    const { limit, remote, zh, dirty } = window.officeOptions;
    const body = root.querySelector('.writer-body');
    const status = get('message'),
        styles = get('styles'),
        discard = get('discard');
    const sources = new Map(),
        changes = new Map();
    let ready = false,
        composing = false,
        oversize = false,
        invalid = false,
        modified = dirty,
        bar;
    let selection,
        last = '';
    const enabled = () => ready && !composing;
    const canSave = () => enabled() && !oversize && !invalid;
    const tags = { paragraph: 'p', heading1: 'h1', heading2: 'h2' };

    function rememberSelection() {
        const s = getSelection();
        if (!s.rangeCount || !body.contains(s.anchorNode)) return;
        selection = s.getRangeAt(0).cloneRange();
        const el = s.anchorNode.parentElement;
        styles.value = el?.closest('h1,h2')?.localName || 'p';
        bar.refresh();
    }
    function command(name, value = null) {
        if (selection?.startContainer.isConnected) {
            const s = getSelection();
            s.removeAllRanges();
            s.addRange(selection);
        }
        document.execCommand(name, false, value);
        rememberSelection();
    }
    function line(node) {
        // Chromium may replace the paragraph element when formatting a heading.
        const id = node.dataset?.writerId ?? node.querySelector?.('[data-owner]')?.dataset.owner;
        const runs = [];
        function read(child) {
            if (child.nodeType === Node.TEXT_NODE) {
                if (!child.length) return;
                const parent = child.parentElement;
                const run = parent.closest('[data-writer-run]');
                const style = getComputedStyle(parent);
                runs.push({
                    owner: run?.dataset.owner,
                    index: run ? Number(run.dataset.writerRun) : undefined,
                    text: child.data.replaceAll('\u00a0', ' '),
                    bold: Number(style.fontWeight) >= 600,
                    italic: style.fontStyle === 'italic',
                });
                return;
            }
            if (child.nodeType !== Node.ELEMENT_NODE || child.hasAttribute('data-writer-marker')) return;
            if (child.hasAttribute('data-writer-object')) {
                runs.push({
                    owner: child.dataset.owner,
                    index: Number(child.dataset.writerObject),
                    object: true,
                });
            } else if (child.localName === 'br') {
                if (child.nextSibling) runs.push({ text: '\n' });
            } else child.childNodes.forEach(read);
        }
        read(node);
        return { id, level: /^h[1-6]$/.test(node.localName) ? Number(node.localName[1]) : 0, runs };
    }
    function changed(group) {
        if (!sources.has(group)) return;
        const after = Array.from(group.childNodes)
            .filter((n) => n.nodeType === 1 || (n.nodeType === 3 && n.length))
            .map(line);
        changes.set(group, {
            before: sources.get(group),
            after: after.length ? after : [{ level: 0, runs: [] }],
        });
        const payload = JSON.stringify(Array.from(changes.values()));
        if (payload === last) return;
        modified = true;
        last = payload;
        oversize = new TextEncoder().encode(payload).length > limit;
        if (oversize) {
            post('dirty');
            status.textContent = zh ? '文档超过编辑大小限制' : 'Document exceeds editing limit';
        } else post('patch\n' + payload);
        bar.refresh();
        scan();
    }
    window.officeApplied = (error) => {
        if (oversize) return;
        invalid = !!error;
        status.textContent = error || '';
        bar.refresh();
    };
    function save(copy) {
        if (canSave()) post(copy || remote ? 'save' : 'confirm_save');
    }
    styles.setAttribute('aria-label', zh ? '段落样式' : 'Paragraph style');
    styles.replaceChildren();
    for (const [id, tag] of Object.entries(tags)) {
        styles.add(new Option(root.querySelector('.cmd-' + id).textContent, tag));
        actions[id] = { enabled, run: () => command('formatBlock', tag) };
    }
    styles.onchange = () => {
        if (enabled()) command('formatBlock', styles.value);
    };
    for (const [id, key] of [
        ['bold', 'B'],
        ['italic', 'I'],
    ]) {
        actions[id] = {
            enabled,
            pressed: () => document.queryCommandState(id),
            shortcut: 'Ctrl+' + key,
            run: () => command(id),
        };
    }
    for (const [id, key] of [
        ['undo', 'Z'],
        ['redo', 'Y'],
    ]) {
        actions[id] = {
            enabled: () => enabled() && document.queryCommandEnabled(id),
            shortcut: 'Ctrl+' + key,
            run: () => command(id),
        };
    }
    actions.reading = {
        run: () => {
            if (modified) discard.hidden = false;
            else post('discard');
        },
    };
    actions[remote ? 'upload' : 'save'] = {
        enabled: () => canSave() && modified,
        shortcut: 'Ctrl+S',
        run: () => save(false),
    };
    if (!remote) actions.save_as = { enabled: canSave, shortcut: 'Ctrl+Shift+S', run: () => save(true) };
    get('keep').onclick = () => {
        discard.hidden = true;
    };
    get('abandon').onclick = () => post('discard');
    bar = bindOfficeControls(
        root,
        actions,
        undefined,
        (e) => e.target !== get('query') || ['f', 'p'].includes(e.key),
    );
    document.addEventListener('selectionchange', rememberSelection);
    body.addEventListener('click', (e) => {
        if (e.target.closest('a')) e.preventDefault();
    });
    body.addEventListener('paste', (e) => {
        e.preventDefault();
        document.execCommand('insertText', false, e.clipboardData.getData('text/plain'));
    });
    body.addEventListener('drop', (e) => e.preventDefault());
    body.addEventListener('compositionstart', () => {
        composing = true;
        bar.refresh();
    });
    body.addEventListener('compositionend', (e) => {
        composing = false;
        changed(e.target.closest('.writer-window'));
        bar.refresh();
    });
    body.addEventListener('input', (e) => {
        if (!composing && !e.isComposing) changed(e.target.closest('.writer-window'));
        queueMicrotask(() => bar.refresh());
    });
    try {
        const response = await fetch('./writer.html', { cache: 'no-store' });
        if (!response.ok) throw new Error(await response.text());
        const layout = new DOMParser().parseFromString(await response.text(), 'text/html');
        for (const style of layout.head.querySelectorAll('style')) document.head.prepend(style);
        body.replaceChildren(...Array.from(layout.body.childNodes));
        body.querySelectorAll('a').forEach((a) => a.removeAttribute('href'));
        for (const child of body.children) child.contentEditable = 'false';
        let active,
            previous,
            length = 0;
        for (const p of body.querySelectorAll('[data-writer-id]')) {
            const list = p.hasAttribute('data-list-item');
            const id = p.dataset.writerId;
            for (const run of p.querySelectorAll('[data-writer-run],[data-writer-object]'))
                run.dataset.owner = id;
            if (
                !previous ||
                previous.nextElementSibling !== p ||
                sources.get(active).length >= 32 ||
                length + p.textContent.length > 16000 ||
                list
            ) {
                active = document.createElement(list ? 'span' : 'div');
                active.className = 'writer-window';
                active.contentEditable = 'true';
                active.setAttribute('role', 'textbox');
                active.setAttribute('aria-label', zh ? '文档正文' : 'Document body');
                active.setAttribute('aria-multiline', 'true');
                p.before(active);
                sources.set(active, []);
                length = 0;
            }
            previous = list ? null : p;
            length += p.textContent.length;
            sources.get(active).push(id);
        }
        // Group after discovery so nextElementSibling still follows source order.
        const nodes = Array.from(body.querySelectorAll('[data-writer-id]'));
        let offset = 0;
        for (const [group, ids] of sources) for (const _ of ids) group.append(nodes[offset++]);
        ready = true;
        bar.refresh();
    } catch (error) {
        status.textContent = (zh ? '打开文档失败 ' : 'Could not open document ') + error.message;
    }
};
