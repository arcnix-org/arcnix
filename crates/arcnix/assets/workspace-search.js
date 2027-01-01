// The bridge carries result indices, never paths or writable text. Rust owns
// the reviewed snapshots and validates the revision on every action.
(() => {
    const element = (tag, name, text) => {
        const node = document.createElement(tag);
        node.className = name;
        if (text !== undefined) node.textContent = text;
        return node;
    };
    function render(pane) {
        const host = pane.querySelector('.ws-results');
        const data = pane.querySelector('.ws-data');
        const bridge = pane.querySelector('.ws-open');
        if (!host || !bridge || !data) return;
        const raw = data.textContent;
        if (host.payload !== raw) {
            host.payload = raw;
            host.replaceChildren();
            if (!raw) return;
            const [revision, preview, files] = JSON.parse(raw);
            function send(file, row = null) {
                bridge.value = JSON.stringify([revision, file, row]);
                bridge.dispatchEvent(new Event('input', {bubbles:true}));
            }
            const list = document.createDocumentFragment();
            files.forEach(([path, enabled, draft, hits], file) => {
                const group = element('details', 'ws-file');
                group.open = true;
                const title = element('summary', 'ws-name');
                if (preview) {
                    const check = element('input', 'ws-include');
                    check.type = 'checkbox';
                    check.disabled = !enabled;
                    check.setAttribute('aria-label', path);
                    check.addEventListener('change', () => send(file));
                    title.append(check);
                }
                const label = element('span', 'ws-path', path);
                label.title = path;
                title.append(label);
                if (draft) title.append(element('span', 'ws-draft', '●'));
                title.append(element('span', 'ws-count', hits.length));
                group.append(title);
                hits.forEach(([line, left, before, right, after], index) => {
                    const button = element('button', 'ws-hit');
                    button.type = 'button';
                    const snippet = element('span', 'ws-snippet');
                    const previous = element('mark', 'ws-original', before || '∅');
                    snippet.append(left, previous);
                    if (after !== null && before !== after) {
                        previous.classList.add('ws-removed');
                        snippet.append(element('ins', 'ws-inserted', after || '∅'));
                    }
                    snippet.append(right);
                    button.title = snippet.textContent;
                    button.append(element('span', 'ws-line', line), snippet);
                    button.addEventListener('click', () => send(file, index));
                    group.append(button);
                });
                list.append(group);
            });
            host.append(list);
            host.scrollTop = 0;
        }
        const selected = new Set(JSON.parse(pane.querySelector('.ws-selected')?.textContent || '[]'));
        host.querySelectorAll('.ws-include').forEach((check, index) => {
            check.checked = selected.has(index);
        });
    }
    function scan() {
        for (const pane of document.querySelectorAll('.workspace-search')) render(pane);
    }
    new MutationObserver(records => {
        if (records.some(record => {
            const target = record.target.parentElement;
            return target?.closest('.ws-data,.ws-selected') ||
                record.target.matches?.('.ws-data,.ws-selected,.workspace-search') ||
                [...record.addedNodes].some(node =>
                    node.matches?.('.workspace-search') || node.querySelector?.('.workspace-search'));
        })) scan();
    }).observe(document, {subtree:true, childList:true, characterData:true});
    scan();
    document.addEventListener('keydown', event => {
        if (event.key !== 'Enter' || event.isComposing || event.repeat) return;
        const field = event.target.closest?.('.ws-query,.ws-replacement');
        if (!field) return;
        event.preventDefault();
        event.stopImmediatePropagation();
        const selector = field.matches('.ws-query') ? '.ws-run' : '.ws-preview';
        field.closest('.workspace-search').querySelector(selector)?.click();
    }, true);
})();
