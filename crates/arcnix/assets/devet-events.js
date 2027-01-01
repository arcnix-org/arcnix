(() => {
    const popupSelector = '.editor-menu-popup:popover-open';
    const mac = /Mac|iPhone|iPad/.test(navigator.platform);
    const primary = mac ? 'Meta+' : 'Control+';
    const shortcuts = new Map([
        [primary + 'F', '.editor-edit-find'],
        [primary + 'N', '.editor-new'],
        [primary + 'O', '.editor-open'],
        [primary + 'Shift+O', '.editor-folder'],
        [primary + 'S', '.remote-editor-save'],
        [primary + 'Shift+S', '.editor-save-as'],
        ['F5', '.editor-reload'],
        [primary + 'Z', '.editor-edit-undo'],
        [primary + (mac ? 'Shift+Z' : 'Y'), '.editor-edit-redo'],
        [primary + 'X', '.editor-edit-cut'],
        [primary + 'C', '.editor-edit-copy'],
        [primary + 'V', '.editor-edit-paste'],
        [primary + 'A', '.editor-edit-selectAll'],
    ]);

    function explorerMenu(target, x, y, action) {
        const editor = target.closest('.desktop-editor');
        const row = target.closest('.explorer-row');
        const [epoch, root, writable, canDelete, shell] =
            JSON.parse(editor.querySelector('.explorer-capabilities').textContent);
        const path = row?.querySelector('.explorer-path').textContent ?? root;
        if (!root) return;
        const label = id => editor.querySelector('.explorer-label-' + id).textContent;
        function send(id, name = '') {
            if (!editor.isConnected) return;
            const bridge = editor.querySelector('.explorer-command');
            bridge.value = JSON.stringify([epoch, root, path, id, name]);
            bridge.dispatchEvent(new Event('input', {bubbles:true}));
        }
        function run(id) {
            if (id === 'copy') {
                navigator.clipboard.writeText(path).catch(() => {});
                return;
            }
            if (!['file', 'mkdir', 'rename'].includes(id)) return send(id);
            const dialog = document.createElement('dialog');
            dialog.className = 'explorer-prompt';
            dialog.setAttribute('aria-label', label(id));
            const form = document.createElement('form');
            const title = document.createElement('strong');
            title.textContent = label(id);
            const location = document.createElement('div');
            location.textContent = path;
            const input = document.createElement('input');
            input.setAttribute('aria-label', label(id));
            input.required = true;
            input.autocomplete = 'off';
            input.spellcheck = false;
            if (id === 'rename') input.value = row.querySelector('.explorer-name').textContent;
            const ok = document.createElement('button');
            ok.textContent = label('ok');
            ok.className = 'button primary';
            const cancel = document.createElement('button');
            cancel.textContent = label('cancel');
            cancel.className = 'button';
            cancel.type = 'button';
            cancel.onclick = () => dialog.close();
            form.append(title, location, input, cancel, ok);
            form.onsubmit = event => {
                event.preventDefault();
                dialog.close();
                send(id, input.value);
            };
            dialog.addEventListener('close', () => dialog.remove(), {once:true});
            dialog.append(form);
            editor.append(dialog);
            dialog.showModal();
            input.focus();
            input.select();
        }
        const items = [];
        if (writable) items.push('file','mkdir');
        if (row?.classList.contains('directory')) items.push('folder');
        if (shell) items.push('shell');
        items.push('copy');
        if (row && writable) {
            items.push('rename');
            if (canDelete) items.push('delete');
        }
        if (action) {
            if (items.includes(action)) run(action);
            return;
        }
        const menu = document.createElement('div');
        menu.className = 'explorer-context';
        menu.popover = 'auto';
        menu.setAttribute('role', 'menu');
        for (const id of items) {
            const button = document.createElement('button');
            button.dataset.action = id;
            button.textContent = label(id);
            button.setAttribute('role','menuitem');
            button.onclick = () => { menu.hidePopover(); run(id); };
            menu.append(button);
        }
        menu.addEventListener('toggle', e => { if (e.newState === 'closed') menu.remove(); });
        menu.onkeydown = e => {
            if (!['ArrowUp','ArrowDown'].includes(e.key)) return;
            e.preventDefault();
            const pos = [...menu.children].indexOf(e.target);
            menu.children[(pos + (e.key === 'ArrowUp' ? -1 : 1) + items.length) % items.length].focus();
        };
        editor.append(menu);
        menu.showPopover();
        menu.style.left = Math.max(4, Math.min(x, innerWidth - menu.offsetWidth - 6)) + 'px';
        menu.style.top = Math.max(4, Math.min(y, innerHeight - menu.offsetHeight - 6)) + 'px';
        menu.firstChild.focus({preventScroll:true});
    }
    document.addEventListener('contextmenu', e => {
        const target = e.target.closest?.('.explorer-tree,.explorer-root,.explorer-row');
        if (!target) return;
        e.preventDefault();
        e.stopImmediatePropagation();
        explorerMenu(target, e.clientX, e.clientY);
    },true);
    document.addEventListener('keydown', e => {
        const row = e.target.closest?.('.explorer-row');
        if (!row || e.isComposing || e.repeat || !['Delete','F2'].includes(e.key)) return;
        e.preventDefault();
        e.stopImmediatePropagation();
        explorerMenu(row, 0, 0, e.key === 'Delete' ? 'delete' : 'rename');
    }, true);
    document.addEventListener('pointerdown', e => {
        const header = e.target.closest?.('.editor-terminal > .terminal-controls');
        if (!header || e.button !== 0 || e.clientY > header.getBoundingClientRect().top + 6) return;
        e.preventDefault();
        const host = header.parentElement.parentElement;
        const bottom = host.getBoundingClientRect().bottom;
        header.setPointerCapture(e.pointerId);
        header.onpointermove = ev => host.style.height = (bottom - ev.clientY) + 'px';
        header.onlostpointercapture = () => { header.onpointermove = null; };
    });
    function showMenu(trigger) {
        const popup = trigger.nextElementSibling;
        popup.setAttribute('aria-label', trigger.textContent);
        popup.showPopover({source: trigger});
        const anchor = trigger.getBoundingClientRect();
        const left = Math.max(0, Math.min(anchor.left, innerWidth - popup.offsetWidth));
        popup.style.left = left + 'px';
        popup.style.top = (anchor.bottom + popup.offsetHeight <= innerHeight ? anchor.bottom : Math.max(0, anchor.top - popup.offsetHeight)) + 'px';
        popup.querySelector('button:enabled')?.focus();
    }

    function initMenus() {
        for (const popup of document.querySelectorAll('.editor-menu-popup:not([popover])')) {
            const trigger = popup.previousElementSibling;
            trigger.setAttribute('aria-haspopup', 'true');
            trigger.setAttribute('aria-expanded', 'false');
            popup.setAttribute('popover', 'auto');
            popup.setAttribute('role', 'group');
            trigger.popoverTargetElement = popup;
            for (const [chord, selector] of shortcuts) {
                const item = popup.querySelector(selector);
                if (!item) continue;
                item.setAttribute('aria-keyshortcuts', chord);
                item.dataset.shortcut = chord.replace('Control+', 'Ctrl+').replace('Meta+', 'Cmd+');
            }
            popup.addEventListener('toggle', () => trigger.setAttribute('aria-expanded', String(popup.matches(':popover-open'))));
        }
        const open = document.querySelector(popupSelector);
        if (open && open.closest('.hidden, [inert], .desktop-window:not(.active)')) open.hidePopover();
    }

    document.addEventListener('pointerover', event => {
        const trigger = event.target.closest?.('.editor-menu-trigger');
        if (!trigger || event.pointerType !== 'mouse') return;
        const open = trigger.closest('.editor-menubar').querySelector(popupSelector);
        if (open && open !== trigger.nextElementSibling) showMenu(trigger);
    });

    document.addEventListener('click', async event => {
        const button = event.target.closest?.('.editor-menu button');
        if (!button || button.disabled) return;
        if (button.matches('.editor-menu-trigger')) {
            event.preventDefault();
            const popup = button.nextElementSibling;
            if (popup.matches(':popover-open')) popup.hidePopover();
            else showMenu(button);
            return;
        }
        const popup = button.closest('.editor-menu-popup');
        const editor = button.closest('.app-editor, .remote-editor-modal');
        const input = editor?.querySelector('.editor-sheet textarea:enabled');
        button.closest('.editor-menubar')?.querySelector(popupSelector)?.hidePopover();
        const command = [...button.classList].find(name => name.startsWith('editor-edit-'))?.slice('editor-edit-'.length);
        if (!input || !command) return;
        input.focus();
        if (['undo','redo','find'].includes(command)) {
            const view = sheets.get(input.closest('.editor-sheet'));
            if (command === 'find') view?.search(button.textContent);
            else view?.command(command);
        }
        else if (command === 'selectAll') input.select();
        else if (command === 'paste') {
            if (!document.execCommand('paste')) {
                try {
                    const text = await navigator.clipboard.readText();
                    if (input.isConnected && !input.disabled && document.activeElement === input)
                        document.execCommand('insertText', false, text);
                } catch {
                    if (input.isConnected && document.activeElement === input) {
                        const shortcut = /Mac/.test(navigator.platform) ? '⌘V' : 'Ctrl+V';
                        const help = popup?.querySelector('.editor-paste-help')?.textContent;
                        if (help) {
                            input.setCustomValidity(help + ' (' + shortcut + ')');
                            input.reportValidity();
                            input.addEventListener('input', () => input.setCustomValidity(''), {once: true});
                        }
                    }
                }
            }
        } else document.execCommand(command);
    });

    document.addEventListener('keydown', event => {
        if (event.isComposing || event.target.closest?.('[inert]')) return;
        const input = event.target;
        if (input.closest?.('.explorer-prompt, .explorer-context')) return;
        const workspace = input.closest?.('.desktop-window.app-editor');
        if (workspace && event.ctrlKey && !event.altKey && !event.shiftKey && event.code === 'Backquote') {
            event.preventDefault();
            event.stopImmediatePropagation();
            workspace.querySelector('.editor-terminal-toggle')?.click();
            return;
        }
        if (input.closest?.('.editor-terminal')) return;
        if (workspace && (mac ? event.metaKey : event.ctrlKey) && event.shiftKey && !event.altKey) {
            const key = event.key.toLowerCase();
            const target = {f: '.editor-search-workspace', h: '.editor-search-workspace',
                g: '.editor-scm-toggle', e: '.explorer-toggle'}[key];
            if (target) {
                event.preventDefault();
                event.stopImmediatePropagation();
                const button = workspace.querySelector(target);
                if (button?.getAttribute('aria-pressed') !== 'true') button?.click();
                if (key !== 'g') {
                    const focus = key === 'h' ? '.ws-replacement' : key === 'e' ? '.explorer-row' : '.ws-query';
                    const visit = retries => requestAnimationFrame(() => {
                        const field = workspace.querySelector(focus);
                        if (field) { field.focus(); field.select?.(); }
                        else if (retries > 0 && workspace.isConnected) visit(retries-1);
                    });
                    visit(20);
                }
                return;
            }
        }
        if (input.closest?.('.workspace-search,.scm-message,.scm-diff,.explorer-filter')) return;
        if (input.matches?.('textarea.remote-editor-content') && (mac ? event.metaKey : event.ctrlKey) && !event.altKey) {
            const view = sheets.get(input.closest('.editor-sheet'));
            const key = event.key.toLowerCase();
            if (view && ['f','z','y'].includes(key)) {
                event.preventDefault();
                event.stopImmediatePropagation();
                if (key === 'f') view.search(input.closest('.app-editor')?.querySelector('.editor-edit-find')?.textContent);
                else view.command(key === 'y' || event.shiftKey ? 'redo' : 'undo');
                return;
            }
        }
        if (event.key === 'Enter' && input.matches?.('textarea.remote-editor-content') &&
            !event.ctrlKey && !event.metaKey && !event.altKey) {
            // The shell handles Enter as Submit in capture. Let the textarea perform
            // the native edit, including selection replacement and undo.
            event.stopPropagation();
            const view = sheets.get(input.closest('.editor-sheet'));
            if (view?.mode && view.autoIndent !== false && !input.readOnly && !input.disabled && !event.shiftKey &&
                event.keyCode !== 229 && input.selectionStart === input.selectionEnd) {
                const prefix = input.value.slice(0, input.selectionStart);
                const indent = /^[\t ]+/.exec(prefix.slice(prefix.lastIndexOf('\n') + 1));
                if (indent && document.execCommand('insertText', false, '\n' + indent[0])) event.preventDefault();
            }
            return;
        }
        const menu = event.target.closest?.('.editor-menu');
        if (menu && ['ArrowDown', 'ArrowUp', 'ArrowLeft', 'ArrowRight', 'Escape'].includes(event.key)) {
            const popup = menu.querySelector('.editor-menu-popup');
            const trigger = popup.previousElementSibling;
            const opened = popup.matches(':popover-open');
            if (event.key === 'Escape') {
                if (!opened) return;
                popup.hidePopover();
                trigger.focus();
            } else if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
                const menus = [...menu.parentElement.querySelectorAll('.editor-menu-trigger')];
                const index = menus.indexOf(trigger) + (event.key === 'ArrowRight' ? 1 : -1);
                const next = menus[(index + menus.length) % menus.length];
                if (opened) showMenu(next);
                else next.focus();
            } else if (opened) {
                const items = [...popup.querySelectorAll('button:enabled')];
                const index = items.indexOf(document.activeElement) + (event.key === 'ArrowDown' ? 1 : -1);
                items[(index + items.length) % items.length]?.focus();
            } else showMenu(trigger);
            event.preventDefault();
            event.stopImmediatePropagation();
            return;
        }
        const desktopSave = !!input.closest?.('.app-editor');
        const save = desktopSave && arcnixKeys.matches(event, 'code_save', mac ? 'Meta+S' : 'Ctrl+S');
        if (!save && (event.altKey || event.getModifierState('AltGraph') || (event.ctrlKey && event.metaKey))) return;
        const modified = event.ctrlKey || event.metaKey;
        if (!save && !modified && event.key !== 'F5') return;
        const chord = (modified ? primary : '') + (event.shiftKey ? 'Shift+' : '') + event.key.toUpperCase();
        const selector = save ? '.remote-editor-save' : shortcuts.get(chord);
        if (desktopSave && !save && selector === '.remote-editor-save') {
            event.preventDefault();
            return;
        }
        if (!selector) return;
        // The textarea owns native clipboard and undo shortcuts. Route them through
        // the menu only while it has focus, so its displayed commands also work there.
        if (selector.startsWith('.editor-edit-') && (!menu || !(mac ? event.metaKey : event.ctrlKey))) return;
        const editor = event.target.closest?.('.remote-editor-modal, .desktop-window.app-editor')
            || (event.target.matches?.('.desktop-canvas') && event.target.querySelector('.app-editor.active:not(.hidden)'));
        if (!editor || editor.closest('[inert]')) return;
        const action = editor.querySelector(selector);
        if (!action) return;
        event.preventDefault();
        event.stopImmediatePropagation();
        if (!action.disabled && !event.repeat) action.click();
    }, true);

    const rendered = new WeakMap();
    function renderPreviews() {
        for (const host of document.querySelectorAll('.editor-preview-host')) {
            const preview = host.querySelector('.markdown-preview');
            const html = host.querySelector('.markdown-preview-source')?.textContent;
            if (!preview || html === undefined || rendered.get(preview) === html) continue;
            rendered.set(preview, html);
            // Rust emits Markdown markup with raw HTML, links and images escaped or stripped.
            const template = document.createElement('template');
            template.innerHTML = html;
            preview.replaceChildren(template.content);
        }
    }
    // The textarea owns editing, selection, undo and IME. Only visible lines are painted.
    const sheets = new Map();
    const maxTokenLine = 16000;

    function decoration(className, parent) {
        const node = document.createElement('div');
        node.className = 'editor-decoration ' + className;
        node.setAttribute('aria-hidden', 'true');
        parent.append(node);
        return node;
    }

    function setText(node, value) {
        if (node && node.textContent !== value) node.textContent = value;
    }

    function lineAt(starts, offset) {
        let low = 0, high = starts.length;
        while (low + 1 < high) {
            const mid = (low + high) >>> 1;
            if (starts[mid] <= offset) low = mid;
            else high = mid;
        }
        return low;
    }

    class SourceView {
        constructor(host, input) {
            this.host = host;
            this.input = input;
            this.editor = host.closest('.remote-editor');
            this.active = decoration('editor-active-line', host);
            this.gutter = decoration('editor-gutter', host);
            this.numbers = decoration('editor-numbers', this.gutter);
            this.clip = decoration('editor-code-clip', host);
            this.code = decoration('editor-code-lines', this.clip);
            input.wrap = 'off';
            input.spellcheck = false;
            input.autocapitalize = 'off';
            input.addEventListener('input', () => this.schedule());
            input.addEventListener('scroll', () => this.schedule(), {passive: true});
            input.addEventListener('selectionchange', () => this.schedule());
            input.addEventListener('compositionstart', () => host.classList.add('editor-composing'));
            input.addEventListener('compositionend', () => {
                host.classList.remove('editor-composing');
                this.schedule();
            });
            this.resize = new ResizeObserver(() => this.schedule());
            this.resize.observe(input);
        }

        schedule() {
            if (!this.frame) this.frame = requestAnimationFrame(() => {
                this.frame = 0;
                if (this.host.isConnected) this.draw();
            });
        }

        command(op, query = '') {
            const bridge = this.host.querySelector('.devet-command');
            const pos = op === 'previous' ? this.input.selectionStart : this.input.selectionEnd;
            this.sequence = (this.sequence || 0) + 1;
            bridge.value = JSON.stringify([op,query,pos,this.sequence]);
            bridge.dispatchEvent(new Event('input',{bubbles:true}));
        }

        search(label = 'Find') {
            if (!this.searchField) {
                const field = this.searchField = document.createElement('input');
                field.type = 'search';
                field.className = 'devet-find';
                field.placeholder = label;
                field.setAttribute('aria-label',label);
                field.addEventListener('keydown', event => {
                    event.stopPropagation();
                    if (event.key === 'Enter') {
                        event.preventDefault();
                        this.command(event.shiftKey ? 'previous' : 'find', field.value);
                    } else if (event.key === 'Escape') {
                        event.preventDefault();
                        field.hidden = true;
                        this.input.focus();
                    }
                });
                this.host.append(field);
            }
            this.searchField.hidden = false;
            const selected = this.input.value.slice(this.input.selectionStart,this.input.selectionEnd);
            if (selected && !selected.includes('\n')) this.searchField.value = selected;
            this.searchField.focus();
            this.searchField.select();
        }

        setSyntax(data) {
            if (data === this.data) return;
            this.data = data;
            const [name, first, rows, selection] = JSON.parse(data || '["",0,[]]');
            this.mode = name && name !== 'Plain Text';
            if (selection?.[0] && this.selection !== selection[0]) {
                this.selection = selection[0];
                const [,a,b] = selection;
                this.input.setSelectionRange(Math.min(a,b),Math.max(a,b));
                const line = this.input.value.slice(0,b).split('\n').length - 1;
                const height = parseFloat(getComputedStyle(this.input).lineHeight);
                if (line*height < this.input.scrollTop || (line+2)*height > this.input.scrollTop+this.input.clientHeight)
                    this.input.scrollTop = line*height - this.input.clientHeight/2;
            }
            this.first = first;
            this.rows = rows;
            this.range = '';
            setText(this.editor.querySelector('.editor-mode-name'), name);
        }

        index(value) {
            this.starts = [0];
            this.longLine = false;
            let start = 0;
            for (let end = value.indexOf('\n'); end !== -1; end = value.indexOf('\n', start)) {
                if (end - start > maxTokenLine) this.longLine = true;
                start = end + 1;
                this.starts.push(start);
            }
            this.longLine ||= value.length - start > maxTokenLine;
            this.value = value;
            this.range = '';
            this.position = -1;
            this.host.style.setProperty('--editor-gutter-width', `calc(${Math.max(2, String(this.starts.length).length)}ch + 24px)`);
        }

        line(index) {
            return this.value.slice(this.starts[index], (this.starts[index + 1] ?? this.value.length + 1) - 1);
        }

        paint(first, end) {
            const request = JSON.stringify([first,end]);
            const bridge = this.host.querySelector('.devet-range');
            if (bridge && bridge.value !== request) {
                bridge.value = request;
                bridge.dispatchEvent(new Event('input',{bubbles:true}));
            }
            // Never mask native input with tokens for an earlier document or IME edit.
            const rows = document.createDocumentFragment();
            for (let i = first; i < end; ++i) {
                const tokens = this.rows[i - this.first];
                if (!tokens || tokens.map(t=>t[1]).join('') !== this.line(i)) return false;
                const row = document.createElement('div');
                for (const [kind,text] of tokens) {
                    const span = document.createElement('span');
                    span.className = kind;
                    span.textContent = text;
                    row.append(span);
                }
                rows.append(row);
            }
            this.code.replaceChildren(rows);
            return true;
        }

        draw() {
            const input = this.input;
            if (!input.clientHeight) return;
            if (this.value !== input.value) this.index(input.value);
            const css = getComputedStyle(input);
            const height = parseFloat(css.lineHeight);
            const first = Math.max(0, Math.min(this.starts.length - 1, Math.floor((input.scrollTop - parseFloat(css.paddingTop)) / height)));
            const end = Math.min(this.starts.length, first + Math.ceil(input.clientHeight / height) + 2);
            const y = parseFloat(css.paddingTop) + height * first - input.scrollTop;
            this.numbers.style.transform = `translateY(${y}px)`;
            this.clip.style.width = input.clientWidth + 'px';
            this.clip.style.height = this.gutter.style.height = input.clientHeight + 'px';
            this.code.style.transform = `translate(${parseFloat(css.paddingLeft) - input.scrollLeft}px, ${y}px)`;
            const key = first + '/' + end;
            if (this.range !== key) {
                this.numbers.textContent = Array.from({length: end - first}, (_, i) => first + i + 1).join('\n');
                const colored = !this.longLine;
                const ready = !colored || this.paint(first, end);
                this.host.classList.toggle('editor-highlighted', Boolean(colored && ready));
                this.range = key;
            }
            const caret = input.selectionDirection === 'backward' ? input.selectionStart : input.selectionEnd;
            const line = lineAt(this.starts, caret);
            this.active.style.top = parseFloat(css.paddingTop) + line * height - input.scrollTop + 'px';
            this.active.hidden = line < first || line >= end || input.disabled || input.selectionStart !== input.selectionEnd;
            if (this.position !== caret || this.lineNode !== this.editor.querySelector('.editor-line-value')) {
                this.lineNode = this.editor.querySelector('.editor-line-value');
                setText(this.lineNode, String(line + 1));
                let col = 0;
                const width = this.tabWidth || 4;
                for (const ch of this.value.slice(this.starts[line], caret)) col += ch === '\t' ? width - col % width : 1;
                setText(this.editor.querySelector('.editor-column-value'), String(col + 1));
                this.position = caret;
            }
        }
    }

    function syncEditors() {
        initMenus();
        for (const prefs of document.querySelectorAll('.editor-preferences')) {
            const window = prefs.closest('.desktop-window');
            if (!window || !prefs.textContent || window.editorPrefs === prefs.textContent) continue;
            const options = JSON.parse(prefs.textContent);
            window.dataset.editorTheme = options.theme;
            window.classList.toggle('editor-no-crumbs', !options.breadcrumbs);
            window.editorPrefs = prefs.textContent;
        }
        for (const [host, view] of sheets) {
            if (!host.isConnected) {
                cancelAnimationFrame(view.frame);
                view.resize.disconnect();
                sheets.delete(host);
            }
        }
        for (const editor of document.querySelectorAll('.remote-editor')) {
            const host = editor.querySelector('.editor-sheet');
            const input = host?.querySelector('textarea');
            let view = sheets.get(host);
            if (input && !view) {
                view = new SourceView(host, input);
                sheets.set(host, view);
                if (!input.disabled && input.closest('.app-editor.active:not(.hidden)') && !input.closest('[inert]'))
                    input.focus({preventScroll: true});
            }
            const prefs = editor.closest('.desktop-editor')?.querySelector('.editor-preferences')?.textContent;
            if (view && prefs && view.preferences !== prefs) {
                const {size,numbers,family,width,activeLine,autoIndent} = JSON.parse(prefs);
                host.style.setProperty('--editor-family',family);
                host.style.setProperty('--editor-tab-width',width);
                host.classList.toggle('editor-no-line', !activeLine);
                view.tabWidth = width;
                view.position = -1;
                view.autoIndent = autoIndent;
                host.style.setProperty('--font-code', size + 'px');
                host.style.setProperty('--editor-line-height', Math.round(size * 22 / 13) + 'px');
                host.classList.toggle('hide-line-numbers', !numbers);
                view.preferences = prefs;
            }
            view?.setSyntax(host?.querySelector('.devet-syntax')?.textContent || '');
            view?.schedule();
        }
    }

    const observer = new MutationObserver(records => {
        if (records.every(record => {
            const target = record.target.nodeType === 1 ? record.target : record.target.parentElement;
            return target?.closest('.editor-decoration, .editor-mode-name, .editor-line-value, .editor-column-value, .markdown-preview');
        })) return;
        renderPreviews();
        syncEditors();
    });
    observer.observe(document, {childList: true, characterData: true, attributes: true, attributeFilter: ['disabled'], subtree: true});
    renderPreviews();
    syncEditors();
})();
