// Popover API fallback for WebKit releases without it (Safari < 17).
// macOS 13 keeps WKWebView on WebKit 16.x even when a newer Safari is installed.
// The shell layers, menus and dialogs rely on the API, and `:popover-open`
// in a selector throws a SyntaxError there. Native support takes precedence.
(() => {
    if ('popover' in HTMLElement.prototype) return;

    const OPEN = 'data-popover-open';
    const pseudo = /:popover-open\b/g;
    const rewrite = text => typeof text === 'string' && text.includes(':popover-open')
        ? text.replace(pseudo, '[' + OPEN + ']')
        : text;

    // Selectors: `:popover-open` maps to the attribute the fallback maintains.
    const wrap = (proto, name) => {
        const original = proto && proto[name];
        if (typeof original !== 'function') return;
        Object.defineProperty(proto, name, {
            configurable: true,
            writable: true,
            value: function (selector, ...rest) {
                return original.call(this, rewrite(selector), ...rest);
            },
        });
    };
    for (const name of ['matches', 'webkitMatchesSelector', 'closest', 'querySelector', 'querySelectorAll'])
        wrap(Element.prototype, name);
    for (const proto of [Document.prototype, DocumentFragment.prototype]) {
        wrap(proto, 'querySelector');
        wrap(proto, 'querySelectorAll');
    }
    for (const name of ['insertRule', 'replace', 'replaceSync']) wrap(CSSStyleSheet.prototype, name);

    // Style sheets: WebKit drops a whole rule with an unknown pseudo-class,
    // including rules that hide closed layers. Rewrite <style> text as it arrives.
    const fixStyle = node => {
        if (node instanceof HTMLStyleElement && node.textContent.includes(':popover-open'))
            node.textContent = rewrite(node.textContent);
    };
    const fixStyles = root => {
        if (root instanceof HTMLStyleElement) fixStyle(root);
        else if (root.querySelectorAll) for (const style of root.querySelectorAll('style')) fixStyle(style);
    };

    // User agent defaults for popovers. Zero specificity, like the UA sheet.
    const defaults = ':where([popover]){position:fixed;inset:0;width:fit-content;height:fit-content;'
        + 'margin:auto;border:solid;padding:.25em;overflow:auto;color:CanvasText;background-color:Canvas}'
        + ':where([popover]:not([' + OPEN + ']):not(dialog[open])){display:none}'
        + ':where([popover][' + OPEN + ']){z-index:2147483647}';
    let defaultsAdded = false;
    const addDefaults = () => {
        if (defaultsAdded || !document.head) return;
        defaultsAdded = true;
        const style = document.createElement('style');
        style.dataset.popoverFallback = '';
        style.textContent = defaults;
        document.head.prepend(style);
    };

    const modeOf = value => {
        if (value === null) return null;
        const lower = value.toLowerCase();
        return lower === '' || lower === 'auto' ? 'auto' : 'manual';
    };
    const mode = element => modeOf(element.getAttribute('popover'));
    const isOpen = element => element.hasAttribute(OPEN);

    // ToggleEvent is not available either; expose its states on a plain Event.
    const toggleEvent = (type, oldState, newState, cancelable) => {
        const event = new Event(type, {cancelable});
        Object.defineProperties(event, {
            oldState: {value: oldState, enumerable: true},
            newState: {value: newState, enumerable: true},
        });
        return event;
    };
    const pendingToggle = new Map();
    const queueToggle = (element, oldState, newState) => {
        const pending = pendingToggle.get(element);
        if (pending) {
            // Coalesce like the native task: keep the first old state.
            pending.newState = newState;
            return;
        }
        const entry = {oldState, newState};
        pendingToggle.set(element, entry);
        setTimeout(() => {
            pendingToggle.delete(element);
            if (entry.oldState !== entry.newState)
                element.dispatchEvent(toggleEvent('toggle', entry.oldState, entry.newState, false));
        });
    };

    // Open auto popovers, bottom to top, plus the element that opened each.
    const stack = [];
    const sources = new WeakMap();

    const invokedPopover = node => {
        for (let el = node; el; el = el.parentElement) {
            const target = el.popoverTargetElement;
            if (target instanceof HTMLElement) return target;
        }
        return null;
    };
    const nearestOpenAncestor = (element, source) => {
        for (let i = stack.length - 1; i >= 0; --i) {
            const candidate = stack[i];
            if (candidate === element) continue;
            if (candidate.contains(element) || (source && candidate.contains(source))) return candidate;
        }
        return null;
    };
    const hideAbove = (keep, fireEvents) => {
        while (stack.length && stack[stack.length - 1] !== keep) hideElement(stack[stack.length - 1], fireEvents);
    };
    function hideElement(element, fireEvents) {
        const index = stack.indexOf(element);
        if (index !== -1) {
            hideAbove(element, fireEvents);
            stack.splice(stack.indexOf(element), 1);
        }
        if (!isOpen(element)) return;
        if (fireEvents) element.dispatchEvent(toggleEvent('beforetoggle', 'open', 'closed', false));
        element.removeAttribute(OPEN);
        sources.delete(element);
        if (fireEvents) queueToggle(element, 'open', 'closed');
    }

    const notSupported = () => new DOMException('Element does not have a valid popover attribute', 'NotSupportedError');

    function showPopover(options) {
        const kind = mode(this);
        if (!kind) throw notSupported();
        if (isOpen(this)) return;
        if (!this.isConnected) throw new DOMException('Element is not connected', 'InvalidStateError');
        if (this instanceof HTMLDialogElement && this.open)
            throw new DOMException('Dialog is already open', 'InvalidStateError');
        if (!this.dispatchEvent(toggleEvent('beforetoggle', 'closed', 'open', true))) return;
        if (isOpen(this) || mode(this) !== kind || !this.isConnected) return;
        const source = options && options.source instanceof Element ? options.source : null;
        if (kind === 'auto') {
            hideAbove(nearestOpenAncestor(this, source), true);
            stack.push(this);
        }
        sources.set(this, source);
        addDefaults();
        this.setAttribute(OPEN, '');
        queueToggle(this, 'closed', 'open');
    }
    function hidePopover() {
        if (!mode(this)) throw notSupported();
        hideElement(this, true);
    }
    function togglePopover(options) {
        const force = typeof options === 'boolean' ? options : options && options.force;
        const open = isOpen(this);
        if (force === undefined ? true : Boolean(force) !== open) {
            if (open) hidePopover.call(this);
            else showPopover.call(this, typeof options === 'object' ? options : undefined);
        }
        return isOpen(this);
    }

    const define = (name, value) => Object.defineProperty(HTMLElement.prototype, name, {
        configurable: true,
        writable: true,
        value,
    });
    define('showPopover', showPopover);
    define('hidePopover', hidePopover);
    define('togglePopover', togglePopover);
    Object.defineProperty(HTMLElement.prototype, 'popover', {
        configurable: true,
        enumerable: true,
        get() {
            return mode(this);
        },
        set(value) {
            if (value === null) this.removeAttribute('popover');
            else this.setAttribute('popover', String(value));
        },
    });

    // Light dismiss for auto popovers: a press outside the popover, its source
    // and any element that targets it closes the popovers above that point.
    document.addEventListener('pointerdown', event => {
        if (!stack.length) return;
        const target = event.target instanceof Node ? event.target : null;
        let keep = null;
        for (let i = stack.length - 1; i >= 0 && target; --i) {
            const popover = stack[i];
            if (popover.contains(target) || sources.get(popover)?.contains(target) || invokedPopover(target) === popover) {
                keep = popover;
                break;
            }
        }
        hideAbove(keep, true);
    }, true);
    // Escape closes the topmost auto popover unless a handler consumed the key.
    document.addEventListener('keydown', event => {
        if (event.key !== 'Escape' || event.defaultPrevented || event.isComposing || !stack.length) return;
        hideElement(stack[stack.length - 1], true);
    });

    // Keep state consistent with the DOM. A popover closes when its popover
    // attribute changes or it leaves the document. Only popover attribute
    // changes are observed, so ordinary DOM churn stays cheap.
    new MutationObserver(records => {
        for (const record of records) {
            if (record.type === 'attributes') {
                const element = record.target;
                if (isOpen(element) && mode(element) !== modeOf(record.oldValue)) hideElement(element, false);
            }
        }
        if (stack.length) for (const element of [...stack]) if (!element.isConnected) hideElement(element, false);
    }).observe(document, {
        childList: true,
        subtree: true,
        attributes: true,
        attributeFilter: ['popover'],
        attributeOldValue: true,
    });

    // Parser-inserted sheets in <head> are rewritten once parsing ends; later
    // sheets are caught by watching <head> only.
    const watchHead = () => {
        addDefaults();
        if (!document.head) return;
        fixStyles(document.head);
        new MutationObserver(records => {
            for (const record of records) {
                if (record.target instanceof HTMLStyleElement) fixStyle(record.target);
                else if (record.target.parentNode instanceof HTMLStyleElement) fixStyle(record.target.parentNode);
                for (const node of record.addedNodes) if (node.nodeType === 1) fixStyles(node);
            }
        }).observe(document.head, {childList: true, characterData: true, subtree: true});
    };
    if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', watchHead, {once: true});
    else watchHead();
    document.addEventListener('DOMContentLoaded', () => fixStyles(document.body || document), {once: true});
})();
