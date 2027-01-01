// The Rust host supplies trusted Glory markup separately from imported content.
function initOfficeDocument(css) {
    const opts = window.officeOptions;
    const { zh, kind, editable, locale } = opts;
    const source = document.createDocumentFragment();
    while (document.body.firstChild) source.append(document.body.firstChild);
    document.body.innerHTML = opts.markup;
    const style = document.createElement('style');
    style.textContent = css;
    const palette = document.createElement('style');
    palette.id = 'office-theme';
    palette.textContent = window.officePalette;
    document.head.append(style, palette);
    const root = document.querySelector('.office-document');
    const get = (cls) => root.querySelector('.office-' + cls);
    const post = (command) => window.ipc.postMessage(command);
    const writer = root.querySelector('.writer-body');
    const content = writer || root.querySelector('.reader-paper');
    const stage = get('stage');
    const search = get('find'),
        field = get('query');
    field.type = 'search';
    field.setAttribute('aria-label', zh ? '查找内容' : 'Find text');
    let matches = [],
        current = 0;
    function jump(delta) {
        current = matches.length ? (current + delta + matches.length) % matches.length : 0;
        get('count').textContent = matches.length
            ? current + 1 + ' / ' + matches.length
            : field.value
              ? zh
                  ? '没有匹配项'
                  : 'No matches'
              : '';
        const range = matches[current];
        if (!range) return;
        const bounds = range.getBoundingClientRect(),
            view = stage.getBoundingClientRect();
        stage.scrollBy(bounds.left - view.left - view.width / 2, bounds.top - view.top - view.height / 2);
        if (window.Highlight) CSS.highlights.set('office-hit', new Highlight(range));
    }
    function scan() {
        matches = [];
        current = 0;
        CSS.highlights?.delete('office-hit');
        if (search.hidden) return;
        const q = field.value.toLowerCase();
        if (q) {
            const walker = document.createTreeWalker(content, NodeFilter.SHOW_TEXT);
            for (let t = walker.nextNode(); t && matches.length < 10000; t = walker.nextNode()) {
                if (!t.parentElement.getClientRects().length) continue;
                const raw = t.data.toLowerCase();
                for (
                    let i = raw.indexOf(q);
                    i >= 0 && matches.length < 10000;
                    i = raw.indexOf(q, i + q.length)
                ) {
                    if (i + q.length > t.length) break;
                    const hit = new Range();
                    hit.setStart(t, i);
                    hit.setEnd(t, i + q.length);
                    matches.push(hit);
                }
            }
        }
        jump(0);
    }
    search.hidden = true;
    get('prev-match').onclick = () => jump(-1);
    get('next-match').onclick = () => jump(1);
    get('close-find').onclick = () => {
        search.hidden = true;
        scan();
        content.focus();
    };
    field.oninput = scan;
    field.onkeydown = (e) => {
        if (e.key === 'Escape') get('close-find').click();
        if (e.key === 'Enter') jump(e.shiftKey ? -1 : 1);
    };
    const actions = {
        open: { shortcut: 'Ctrl+O', run: () => post('open') },
        print: { shortcut: 'Ctrl+P', run: () => window.print() },
        find: {
            shortcut: 'Ctrl+F',
            run: () => {
                search.hidden = false;
                field.select();
                field.focus();
                scan();
            }
        }
    };
    if (writer) {
        writer.id = 'body';
        get('message').id = 'message';
        get('message').setAttribute('role', 'status');
        get('discard').hidden = true;
        window.startWriter({ root, get, actions, post, scan });
        return;
    }
    content.dataset.kind = kind;
    content.append(source);
    for (const a of content.querySelectorAll('a')) a.removeAttribute('href');
    if (editable) actions.edit = { run: () => post('edit') };
    let fit = true,
        scale = 1,
        page = 0,
        controls;
    const pages = get('pages');
    const groups = [];
    function size() {
        const grid = content.querySelector('.sheet:not([hidden]) .sheet-surface');
        const width = Math.max(1, grid?.scrollWidth || opts.width || 800);
        if (fit) scale = Math.min(2, Math.max(0.1, (stage.clientWidth - 28) / width));
        content.style.width = width + 'px';
        content.style.zoom = scale;
        get('scale').textContent = Math.round(scale * 100) + '%';
        controls?.refresh();
    }
    function zoom(n) {
        fit = false;
        scale = Math.min(5, Math.max(0.1, n));
        size();
    }
    Object.assign(actions, {
        width: {
            run: () => {
                fit = true;
                size();
            },
            pressed: () => fit
        },
        actual: { shortcut: 'Ctrl+0', run: () => zoom(1) },
        zoom_in: { shortcut: 'Ctrl++', run: () => zoom(scale * 1.2), enabled: () => scale < 5 },
        zoom_out: { shortcut: 'Ctrl+-', run: () => zoom(scale / 1.2), enabled: () => scale > 0.1 }
    });
    if (pages) {
        const calc = kind === 'calc';
        pages.setAttribute('aria-label', calc ? (zh ? '工作表' : 'Worksheet') : zh ? '幻灯片' : 'Slide');
        const dates = new Intl.DateTimeFormat(locale || undefined, { timeZone: 'UTC' });
        for (const cell of content.querySelectorAll('td[data-short-date]')) {
            const date = new Date(cell.textContent.split('T')[0] + 'T00:00:00Z');
            if (!isNaN(date)) cell.textContent = dates.format(date);
        }
        pages.replaceChildren();
        for (const el of content.children) {
            const name = calc
                ? el.getAttribute('aria-label') || el.querySelector('h1')?.textContent || pages.ariaLabel
                : (zh ? '幻灯片 ' : 'Slide ') + (groups.length + 1);
            if (
                calc
                    ? el.matches('.sheet') && pages.options[groups.length - 1]?.text !== name
                    : el.matches('.canvas-page')
            ) {
                pages.add(new Option(name, groups.length));
                groups.push([]);
            }
            groups.at(-1)?.push(el);
        }
        const move = (index) => {
            if (!groups[index]) return;
            page = index;
            groups.forEach((nodes, i) => nodes.forEach((node) => (node.hidden = i !== page)));
            pages.selectedIndex = page;
            stage.scrollTo(0, 0);
            size();
            scan();
        };
        actions.previous = { run: () => move(page - 1), enabled: () => page > 0 };
        actions.next = { run: () => move(page + 1), enabled: () => page + 1 < groups.length };
        pages.onchange = () => move(pages.selectedIndex);
        move(0);
    }
    controls = bindOfficeControls(root, actions);
    new ResizeObserver(size).observe(stage);
    size();
}
