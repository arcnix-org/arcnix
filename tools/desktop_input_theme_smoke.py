"""Check text fields in both desktop palettes, including composite search controls."""
import time

from desktop_fixture import Desktop, Peer, ROOT, expect, set_desktop_mode


def check_field(field, mode, wrapper=None, *, desktop=True):
    expect(field).to_be_editable()
    root = field.page.locator(('.server-desktop.desktop-' if desktop else '.app.theme-') + mode.lower())
    expect(root).to_be_visible()
    palette = root.evaluate("""root => {
        const probe = document.createElement('span');
        root.append(probe);
        try {
            return Object.fromEntries(['input', 'line', 'text', 'muted', 'accent'].map(key => {
                probe.style.color = 'var(--' + key + ')';
                return [key, getComputedStyle(probe).color];
            }));
        } finally { probe.remove(); }
    }""")
    surface = wrapper if wrapper is not None else field
    field.blur()
    expect(surface).to_have_css('background-color', palette['input'])
    expect(surface).to_have_css('border-top-color', palette['line'])
    expect(field).to_have_css('color', palette['text'])
    if wrapper is not None:
        expect(field).to_have_css('background-color', 'rgba(0, 0, 0, 0)')
    if field.get_attribute('placeholder'):
        assert field.evaluate("e => getComputedStyle(e, '::placeholder').color") == palette['muted']
    field.focus()
    expect(surface).to_have_css('border-top-color', palette['accent'])
    return palette['input']


def main():
    out = ROOT / 'artifacts/desktop-input-theme' / str(time.time_ns())
    with Peer(out / 'peer') as peer:
        (peer.root / 'example.txt').write_text('example')
        config = peer.config([peer.profile('Input theme')], out)
        config['config']['settings']['theme'] = 'Light'
        with Desktop(out / 'app', config) as app:
            page = app.page
            app.connect()
            fills = []
            for mode in ('Dark', 'Light'):
                app_mode = 'Light' if mode == 'Dark' else 'Dark'
                app.settings('General')
                page.get_by_role('radiogroup', name='Theme').get_by_role('radio', name=app_mode, exact=True).check()
                app.settings('Transfers')
                check_field(page.get_by_role('textbox', name='Maximum simultaneous files'), app_mode, desktop=False)
                app.servers()
                app.application('Settings')
                settings = page.locator('.desktop-settings-page')
                set_desktop_mode(settings, mode)
                tabs = settings.locator('.desktop-settings-tabs')
                tabs.get_by_role('button', name='General', exact=True).click()
                expect(settings.get_by_text('Fixture CPU', exact=True)).to_be_visible()
                settings.get_by_role('button', name='Power options').click()
                page.get_by_role('menuitem', name='Shut down…').click()
                dialog = page.get_by_role('dialog', name='Shut down system?')
                field = dialog.get_by_role('textbox')
                fills.append(check_field(field, mode))
                field.fill('wrong address')
                expect(dialog.get_by_role('button', name='Shut down', exact=True)).to_be_disabled()
                field.fill(peer.data['address'])
                expect(dialog.get_by_role('button', name='Shut down', exact=True)).to_be_enabled()
                dialog.get_by_role('button', name='Cancel').click()

                tabs.get_by_role('button', name='Keyboard shortcuts').click()
                search = settings.locator('.shortcut-search')
                check_field(search.get_by_role('textbox'), mode, search)
                tabs.get_by_role('button', name='Default apps').click()
                check_field(settings.get_by_role('textbox', name='Search extensions'), mode)
                settings.get_by_role('button', name='Add extension').click()
                association = page.get_by_role('dialog', name='File association')
                check_field(association.get_by_role('textbox', name='File extension'), mode)
                association.get_by_role('button', name='Close dialog').click()

                launcher = app.apps()
                search = launcher.locator('.desktop-app-catalog-search')
                check_field(search.get_by_role('textbox'), mode, search)
                launcher.get_by_role('button', name='Close dialog').click()
                app.application('Monitor')
                monitor = page.locator('.app-monitor.active')
                monitor.get_by_role('button', name='Disks', exact=True).click()
                check_field(monitor.get_by_role('textbox', name='Filter disks and mounts'), mode)

                app.application('Files')
                files = page.locator('.app-files.active')
                sidebar = files.locator('.files-sidebar')
                sidebar.get_by_role('button', name='Filesystem', exact=True).click()
                app.file('example.txt').click(button='right')
                app.action('Properties')
                props = page.get_by_role('dialog', name='Properties')
                for label in ('New owner', 'New group', 'Octal permissions'):
                    check_field(props.get_by_role('textbox', name=label, exact=True), mode)
                props.get_by_role('button', name='Close dialog').click()
                for location in ('Apps', 'Trash', 'All tags'):
                    sidebar.get_by_role('button', name=location, exact=True).click()
                    search = files.locator('.files-location-search:visible')
                    check_field(search.get_by_role('textbox'), mode, search)
            assert fills[0] != fills[1], fills
    print('Desktop input palettes and focus states passed in light and dark themes.')


if __name__ == '__main__':
    main()
