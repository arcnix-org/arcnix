// The copilot panel. Replies arrive as HTML that Rust rendered with raw HTML shown as text and
// links and images left out; code blocks come as text with a Copy button.
(() => {
    const rendered = new WeakMap();
    function renderReplies() {
        for (const host of document.querySelectorAll('.copilot-markdown-host')) {
            const target = host.querySelector('.copilot-markdown');
            const html = host.querySelector('.copilot-markdown-source')?.textContent;
            if (!target || html === undefined || rendered.get(target) === html) continue;
            rendered.set(target, html);
            const template = document.createElement('template');
            template.innerHTML = html;
            target.replaceChildren(template.content);
        }
    }
    document.addEventListener('click', event => {
        const button = event.target.closest?.('.copilot-copy');
        const code = button?.closest('.copilot-code')?.querySelector('.copilot-code-text')?.textContent;
        if (code === undefined || !navigator.clipboard) return;
        navigator.clipboard.writeText(code).then(() => {
            button.classList.add('copied');
            setTimeout(() => button.classList.remove('copied'), 1500);
        }, () => {});
    });
    new MutationObserver(records => {
        if (records.every(record => {
            const target = record.target.nodeType === 1 ? record.target : record.target.parentElement;
            return target?.closest('.copilot-markdown');
        })) return;
        renderReplies();
    }).observe(document, {childList: true, characterData: true, subtree: true});
    renderReplies();
})();
