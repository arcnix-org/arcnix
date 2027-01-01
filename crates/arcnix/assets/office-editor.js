// Glory owns the editor UI. Syntra's DOM adapter maps native editing events
// back to the canonical document, retaining non-text objects and formatting.
import { createWriterSurface, updateWriterSurface, formatWriterSurface } from './writer-surface.js';

window.startWriter = async ({ root, get, actions, post, scan }) => {
    const { limit, remote, zh, dirty } = window.officeOptions;
    const status = get('message'),
        styles = get('styles'),
        discard = get('discard');
    const body = get('stage').querySelector('.writer-body');
    let modified = dirty,
        revision = 0,
        pending = false,
        invalid = false,
        bar;
    const history = [];
    let index = -1,
        bytes = 0;
    const ready = () => index >= 0 && !surface.composing && !pending && !invalid;
    const remember = (model) => {
        if (history[index] === model) return;
        for (const old of history.splice(index + 1)) bytes -= old.length;
        history.push(model);
        bytes += model.length;
        while (history.length > 2 && (history.length > 100 || bytes > 32 * 1024 * 1024))
            bytes -= history.shift().length;
        index = history.length - 1;
    };
    const surface = createWriterSurface('#body', (raw) => {
        modified = true;
        invalid = new TextEncoder().encode(raw).length > limit;
        status.textContent = invalid ? (zh ? '文档超过大小限制' : 'Document exceeds size limit') : '';
        if (invalid) {
            post('dirty');
            bar.refresh();
            return;
        }
        revision++;
        pending = raw.startsWith('{"__writer_plain_text":');
        if (pending) post('plain\n' + revision + '\n' + JSON.parse(raw).__writer_plain_text);
        else if (raw !== history[index]) {
            remember(raw);
            post('model\n' + raw);
        }
        bar.refresh();
        scan();
    });
    window.officeRestore = (id, model) => {
        if (id !== revision || !pending) return;
        remember(model);
        pending = false;
        updateWriterSurface(surface, model, true);
        bar.refresh();
    };
    function travel(step) {
        index += step;
        modified = true;
        updateWriterSurface(surface, history[index], true);
        post('model\n' + history[index]);
        body.focus();
        scan();
    }
    function save(copy) {
        surface.emit();
        if (ready()) post(copy || remote ? 'save' : 'confirm_save');
    }
    const styleTags = { paragraph: 'p', heading1: 'h1', heading2: 'h2' };
    styles.setAttribute('aria-label', zh ? '段落样式' : 'Paragraph style');
    styles.replaceChildren();
    for (const [id, tag] of Object.entries(styleTags)) {
        const name = root.querySelector('.cmd-' + id).textContent;
        styles.add(new Option(name, tag));
        actions[id] = {
            enabled: ready,
            run: () => {
                formatWriterSurface(surface, JSON.stringify({ kind: 'block', value: tag }));
                styles.value = tag;
            }
        };
    }
    styles.onchange = () => {
        if (ready()) actions[Object.keys(styleTags)[styles.selectedIndex]].run();
    };
    for (const key of ['bold', 'italic']) {
        const pressed = () => document.queryCommandState(key);
        actions[key] = {
            enabled: ready,
            pressed,
            shortcut: key === 'bold' ? 'Ctrl+B' : 'Ctrl+I',
            run: () => formatWriterSurface(surface, JSON.stringify({ kind: key, value: !pressed() }))
        };
    }
    Object.assign(actions, {
        undo: { enabled: () => ready() && index > 0, shortcut: 'Ctrl+Z', run: () => travel(-1) },
        redo: {
            enabled: () => ready() && index + 1 < history.length,
            shortcut: 'Ctrl+Y',
            run: () => travel(1)
        },
        reading: {
            run: () => {
                if (modified) discard.hidden = false;
                else post('discard');
            }
        },
        [remote ? 'upload' : 'save']: {
            enabled: () => ready() && modified,
            shortcut: 'Ctrl+S',
            run: () => save(false)
        }
    });
    if (!remote) actions.save_as = { enabled: ready, shortcut: 'Ctrl+Shift+S', run: () => save(true) };
    get('keep').onclick = () => {
        discard.hidden = true;
        body.focus();
    };
    get('abandon').onclick = () => post('discard');
    bar = bindOfficeControls(
        root,
        actions,
        undefined,
        (e) => e.target !== get('query') || ['f', 'p'].includes(e.key)
    );
    document.addEventListener('selectionchange', () => {
        const anchor = getSelection()?.anchorNode;
        if (!body.contains(anchor)) return;
        styles.value = anchor.parentElement?.closest('h1,h2')?.localName || 'p';
        bar.refresh();
    });
    document.addEventListener('click', (e) => {
        if (e.target.closest('a')) e.preventDefault();
    });
    body.addEventListener(
        'input',
        () => {
            modified = true;
            post('dirty');
        },
        { once: true }
    );
    try {
        const response = await fetch('./model.json', { cache: 'no-store' });
        if (!response.ok) throw new Error(String(response.status));
        remember(await response.text());
        updateWriterSurface(surface, history[index], true);
        bar.refresh();
    } catch (e) {
        status.textContent = (zh ? '打开文档失败 ' : 'Could not open document ') + e.message;
    }
};
