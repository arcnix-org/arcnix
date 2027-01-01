"""Check per-tab Glitty suggestions on the loopback SSH peer."""
import time
from desktop_fixture import Desktop, Peer, ROOT, expect, eventually


def main():
    out = ROOT / 'artifacts/terminal-suggestions' / str(time.time_ns())
    out.mkdir(parents=True)
    with Peer(out / 'peer') as peer:
        with Desktop(out / 'desktop', peer.config([peer.profile('Glitty')], out)) as app:
            app.connect()
            app.application('Terminal')
            page = app.page
            active = page.locator('.app-terminal.active')
            rows = active.locator('.terminal-surface .glitty-lines')
            hint = active.locator('.terminal-surface .glitty-suggestion')
            expect(rows).to_contain_text('Arcnix terminal fixture')
            rows.click()
            page.keyboard.type('ec')
            expect(hint).to_have_text('ho')
            expect(hint).to_be_visible()
            page.keyboard.press('ArrowRight')
            expect(rows).to_contain_text('$ echo')
            page.keyboard.type(' my-project')
            expect(rows).to_contain_text('$ echo my-project')
            page.keyboard.press('Enter')
            eventually(lambda: 'my-project' in rows.inner_text().splitlines())
            page.keyboard.type('echo my')
            expect(hint).to_have_text('-project')
            app.screenshot('suggestion.png')
            page.keyboard.press('ArrowRight')
            eventually(lambda: rows.inner_text().count('$ echo my-project') == 2)
            assert rows.inner_text().splitlines().count('my-project') == 1
            page.keyboard.press('Enter')
            eventually(lambda: rows.inner_text().splitlines().count('my-project') == 2)
            active.locator('.terminal-new-tab').click()
            expect(rows).to_contain_text('Arcnix terminal fixture')
            rows.click()
            page.keyboard.type('echo my')
            expect(rows).to_contain_text('$ echo my')
            expect(hint).to_be_hidden()
            page.keyboard.press('Control+c')
            active.get_by_role('button', name='Settings', exact=True).click()
            active.get_by_role('radiogroup', name='Command suggestions', exact=True).get_by_role(
                'radio', name='Off', exact=True).check()
            active.get_by_role('button', name='Close terminal settings', exact=True).click()
            rows.click()
            page.keyboard.type('ec')
            expect(rows).to_contain_text('$ ec')
            expect(hint).to_be_hidden()


if __name__ == '__main__':
    main()
