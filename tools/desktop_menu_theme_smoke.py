"""Check desktop dropdown and context menu colors against both desktop palettes."""
import time

from desktop_fixture import Desktop, Peer, ROOT, expect, set_desktop_mode
from pdf_reader_smoke import fixture as write_pdf


def check_menu(page, mode, *, radio=False):
    menu = page.locator('.sapid-menu:visible')
    expect(menu).to_have_count(1)
    colors = menu.evaluate("""(menu, mode) => {
        const root = menu.closest('.desktop-' + mode);
        const probe = document.createElement('span');
        root.append(probe);
        try {
            return Object.fromEntries(['surface', 'text', 'line', 'raised'].map(key => {
                probe.style.color = 'var(--' + key + ')';
                return [key, getComputedStyle(probe).color];
            }));
        } finally { probe.remove(); }
    }""", mode.lower())
    expect(menu).to_have_css('background-color', colors['surface'])
    expect(menu).to_have_css('border-top-color', colors['line'])
    for separator in menu.locator('.sapid-menu-separator').all():
        expect(separator).to_have_css('border-top-color', colors['line'])
    item = menu.locator('.sapid-menu-radio' if radio else '.sapid-menu-item').first
    expect(item).to_have_css('color', colors['text'])
    item.hover()
    expect(item).to_have_css('background-color', colors['raised'])
    if not radio and menu.get_by_role('menuitem').count() > 1:
        page.keyboard.press('ArrowDown')
        focused = menu.locator('.sapid-menu-item:focus-visible')
        expect(focused).to_have_css('background-color', colors['raised'])
    page.keyboard.press('Escape')
    expect(menu).to_have_count(0)
    return colors['surface']


def main():
    out = ROOT / 'artifacts/desktop-menu-theme' / str(time.time_ns())
    with Peer(out / 'peer') as peer:
        write_pdf(peer.root / 'sample.pdf')
        (peer.root / 'sample.txt').write_text('sample')
        config = peer.config([peer.profile('Menu theme')], out)
        config['config']['settings']['theme'] = 'Light'
        with Desktop(out / 'app', config) as app:
            page = app.page
            app.connect()
            app.file('sample.txt').click(button='right')
            app.action('Move to Trash')
            expect(app.file('sample.txt')).to_have_count(0)
            fills = []
            for mode in ('Dark', 'Light'):
                app.application('Settings')
                settings = page.locator('.desktop-settings-page')
                set_desktop_mode(settings, mode)
                settings.get_by_role('button', name='General', exact=True).click()
                expect(settings.get_by_text('Fixture CPU', exact=True)).to_be_visible()
                settings.get_by_role('button', name='Power options').click()
                fills.append(check_menu(page, mode))

                launcher = app.apps()
                launcher.get_by_role('button', name='Power options').click()
                check_menu(page, mode)
                launcher.get_by_role('button', name='Terminal', exact=True).click(button='right')
                check_menu(page, mode)
                launcher.get_by_role('button', name='Close dialog').click()

                app.application('Office')
                page.locator('.app-office.active .office-reader').get_by_role('button', name='File', exact=True).click()
                check_menu(page, mode)

                app.workspace('Transfer files')
                app.file('sample.pdf').dblclick()
                page.locator('.app-office.active').get_by_role('button', name='Zoom presets').click()
                check_menu(page, mode, radio=True)
                page.locator('.app-office.active .window-close').click()
                expect(page.locator('.desktop-window.app-office')).to_have_count(0)

                app.workspace('Transfer files')
                page.locator('.remote-slot:visible').get_by_role('button', name='Remote file actions').click()
                page.locator('.file-actions-menu:visible').get_by_role('button', name='Open Trash').click()
                page.locator('.app-files.active .trash-file-row').first.click(button='right')
                check_menu(page, mode)
            assert fills[0] != fills[1], fills
    print('Six menus matched their desktop palette in both light and dark themes.')


if __name__ == '__main__':
    main()
