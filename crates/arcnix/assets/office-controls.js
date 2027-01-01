// Bind events to the Glory controls inside one Office tab.
function bindOfficeControls(host, actions, signal, active = () => true) {
    const all = (selector) => Array.from(host.querySelectorAll(selector));
    const listen = (node, type, fn, capture = false) => node.addEventListener(type, fn, { signal, capture });
    host.querySelector('.office-toolbar').setAttribute('role', 'toolbar');
    host.querySelector('.office-menubar').setAttribute('role', 'menubar');
    const menus = all('.office-menu-trigger');
    let expanded;
    function close(restore = false) {
        if (!expanded) return;
        expanded.setAttribute('aria-expanded', 'false');
        expanded.nextElementSibling.classList.remove('shown');
        if (restore) expanded.focus();
        expanded = null;
    }
    function show(button, focus = false) {
        close();
        expanded = button;
        button.setAttribute('aria-expanded', 'true');
        const popup = button.nextElementSibling;
        popup.classList.add('shown');
        popup.style.left = '0';
        const right = host.querySelector('.office-menubar').getBoundingClientRect().right;
        popup.style.left = Math.min(0, right - popup.getBoundingClientRect().right - 3) + 'px';
        if (focus) popup.querySelector('button:enabled:not([hidden])')?.focus();
    }
    for (const button of menus) {
        button.setAttribute('role', 'menuitem');
        button.setAttribute('aria-expanded', 'false');
        button.setAttribute('aria-haspopup', 'menu');
        button.nextElementSibling.setAttribute('role', 'menu');
        listen(button, 'click', (e) => (expanded === button ? close() : show(button, !e.detail)));
        listen(button, 'pointerenter', () => {
            if (expanded && expanded !== button) show(button);
        });
    }
    const bindings = [];
    for (const node of all('.office-tool,.office-item')) {
        const id = Array.from(node.classList)
            .find((c) => c.startsWith('cmd-'))
            .slice(4);
        const action = actions[id];
        node.hidden = !action;
        if (!action) {
            node.disabled = true;
            continue;
        }
        const label = node.getAttribute('aria-label') || node.textContent.trim();
        node.setAttribute('aria-label', label);
        node.title = label + (action.shortcut ? ' (' + action.shortcut + ')' : '');
        if (node.classList.contains('office-item')) {
            node.setAttribute('role', 'menuitem');
            node.dataset.key = action.shortcut || '';
        }
        bindings.push([node, action]);
        listen(node, 'click', () => run(action));
    }
    function refresh() {
        for (const [node, a] of bindings) {
            node.disabled = !!a.enabled && !a.enabled();
            if (a.pressed) node.setAttribute('aria-pressed', String(a.pressed()));
        }
    }
    function run(action) {
        if (action.enabled && !action.enabled()) return;
        close();
        action.run();
        refresh();
    }
    listen(host, 'mousedown', (e) => {
        if (e.target.closest('button')) e.preventDefault();
    });
    for (const event of ['pointerdown', 'focusin'])
        listen(
            document,
            event,
            (e) => {
                if (!host.querySelector('.office-menubar').contains(e.target)) close();
            },
            true
        );
    listen(
        document,
        'keydown',
        (e) => {
            if (e.key === 'Escape' && expanded && !e.isComposing) {
                e.preventDefault();
                e.stopPropagation();
                close(true);
            }
        },
        true
    );
    listen(host, 'keydown', (e) => {
        const trigger = expanded || e.target.closest('.office-menu-trigger');
        if (!trigger) return;
        const popup = trigger.nextElementSibling;
        const items = Array.from(popup.querySelectorAll('button:enabled:not([hidden])'));
        if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
            const visible = menus.filter((n) => n.offsetWidth);
            const next =
                visible[
                    (visible.indexOf(trigger) + (e.key === 'ArrowRight' ? 1 : -1) + visible.length) %
                        visible.length
                ];
            if (expanded) show(next, true);
            else next.focus();
        } else if (['ArrowUp', 'ArrowDown', 'Home', 'End'].includes(e.key)) {
            if (!expanded) show(trigger);
            const i = items.indexOf(e.target);
            const pos =
                e.key === 'Home'
                    ? 0
                    : e.key === 'End'
                      ? items.length - 1
                      : e.key === 'ArrowUp'
                        ? i <= 0
                            ? items.length - 1
                            : i - 1
                        : (i + 1) % items.length;
            items[pos]?.focus();
        } else return;
        e.preventDefault();
        e.stopPropagation();
    });
    listen(document, 'keydown', (e) => {
        if (e.defaultPrevented || !active(e) || e.isComposing || e.altKey || !(e.ctrlKey || e.metaKey))
            return;
        const key = e.key === '=' ? '+' : e.key.toLowerCase();
        const shortcut = 'ctrl+' + (e.shiftKey && key !== '+' ? 'shift+' : '') + key;
        const action = Object.values(actions).find((a) => a.shortcut?.toLowerCase() === shortcut);
        if (action) {
            e.preventDefault();
            run(action);
        }
    });
    signal?.addEventListener('abort', () => close(), { once: true });
    refresh();
    return { refresh };
}
