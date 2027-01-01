"""Exercise a saved Windows WSL profile and its SSH transport against a dedicated test distribution."""
import argparse
import json
import re
import subprocess
import tempfile
import time
from pathlib import Path
from urllib.parse import quote

from desktop_fixture import Desktop, Peer, expect


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--distribution', required=True)
    parser.add_argument('--port', type=int, required=True)
    parser.add_argument('--key', type=Path, required=True, help='Unencrypted test login key')
    parser.add_argument('--fingerprint', required=True, help='Expected SHA256 SSH host fingerprint')
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix='arcnix-wsl-', dir=Path(__file__).resolve().parents[1] / 'artifacts'))
    user = subprocess.check_output(['wsl.exe', '-d', args.distribution, '--exec', 'id', '-un']).decode().strip()
    profile = dict(id='local-wsl', name='WSL fixture', wsl_distribution=args.distribution,
                   host=quote(args.distribution, safe='').replace('~', '%7E')+'.wsl.localhost', port=22, username=user, auth='Password')
    config = dict(version=1, config=dict(groups=[], servers=[profile], trusted_hosts=[], local_directory=str(root)))
    with Desktop(root / 'client', config) as app:
        page = app.page
        page.locator('.host-select').hover()
        page.locator('.host-more').click()
        page.get_by_role('button', name='Edit server', exact=True).click()
        page.get_by_role('radio', name='SSH', exact=True).check()
        expect(page.get_by_role('textbox', name='Username', exact=True)).to_have_value(user)
        page.get_by_role('textbox', name='Port', exact=True).fill(str(args.port))
        page.get_by_role('radio', name='Private key', exact=True).check()
        page.get_by_role('textbox', name='Private key file').fill(str(args.key.resolve(strict=True)))
        page.get_by_role('button', name='Save server').click()
        app.workspace('Home')
        page.locator('.overview-transfer').click()
        expect(page.locator('.fingerprint')).to_have_text(args.fingerprint)
        page.get_by_role('button', name='Trust and save').click()
        expect(page.locator('.connection-state')).to_have_text('SSH connected')
        expect(page.get_by_text(re.compile(r'^SFTP · \d+ items?$'))).to_be_visible()
    with Desktop(root / 'client', None) as app:
        app.connect()
        app.application('Terminal')
        screen = app.page.locator('.terminal-surface:visible')
        expect(screen.locator('.glitty textarea')).to_be_attached()
        # WSL can idle out even with a background sshd and an open TCP connection.
        time.sleep(12)
        screen.locator('.glitty textarea').focus()
        app.page.keyboard.type(r"""printf 'wsl-result=%s\n' "$(id -un)" """.strip())
        app.page.keyboard.press('Enter')
        expect(screen.locator('.glitty-lines')).to_contain_text(f'wsl-result={user}')
        config = json.loads(app.config.read_text(encoding='utf-8'))
    with Peer(root / 'other-server') as other:
        profile = config['config']['servers'][0]
        assert profile['wsl_distribution'] == args.distribution
        profile['port'] = int(other.data['address'].rsplit(':', 1)[1])
        config['config']['trusted_hosts'] = []
        with Desktop(root / 'wrong-port', config) as app:
            app.page.locator('.host-select').click()
            app.workspace('Home')
            app.page.locator('.overview-transfer').click()
            expect(app.page.get_by_text(re.compile('SSH host key does not belong')).first).to_be_visible()
            expect(app.page.locator('.fingerprint')).to_have_count(0)

if __name__ == '__main__':
    main()
