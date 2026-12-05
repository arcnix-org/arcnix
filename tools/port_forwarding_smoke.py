"""Verify Desktop SSH port forwarding (-L, -R, -D SOCKS5), auto-start, and persistence."""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import re
import socket
import struct
import threading
import time
import urllib.request

from desktop_fixture import Desktop, Peer, ROOT, close_dialog, eventually, expect, select_app_language


class EchoSite(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def do_GET(self):
        payload = f'echo:{self.headers.get("Host")}:{self.path}'.encode('utf-8')
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain; charset=utf-8')
        self.send_header('Content-Length', str(len(payload)))
        self.send_header('Connection', 'close')
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_args):
        pass


@contextmanager
def http_target():
    with ThreadingHTTPServer(('127.0.0.1', 0), EchoSite) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield server.server_port
        finally:
            server.shutdown()
            thread.join()


def socks5_http_get(proxy_port: int, target_host: str, target_port: int, path: str) -> str:
    with socket.create_connection(('127.0.0.1', proxy_port), timeout=10) as sock:
        sock.sendall(b'\x05\x01\x00')
        assert sock.recv(2) == b'\x05\x00'
        encoded_host = target_host.encode('ascii')
        request = b'\x05\x01\x00\x03' + bytes([len(encoded_host)]) + encoded_host + struct.pack('!H', target_port)
        sock.sendall(request)
        reply = sock.recv(10)
        assert len(reply) == 10 and reply[1] == 0, reply
        sock.sendall(f'GET {path} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\nConnection: close\r\n\r\n'.encode())
        chunks = []
        while data := sock.recv(4096):
            chunks.append(data)
        raw = b''.join(chunks).decode('utf-8')
        return raw.split('\r\n\r\n', 1)[1]


def extract_bound_port(status_text: str) -> int:
    match = re.search(r':(\d+)\b', status_text)
    assert match, f'Expected bound port in {status_text!r}'
    return int(match.group(1))


def main():
    out = ROOT / 'artifacts' / 'port-forwarding-ui' / f'run-{time.time_ns()}'
    out.mkdir(parents=True)
    with http_target() as service_port, Peer(out / 'ssh', port_forwarding=True) as peer:
        config = peer.config([peer.profile('Tunnel host')], out)
        config['config']['settings']['theme'] = 'Dark'
        with Desktop(out / 'desktop', config) as app:
            page = app.page
            page.emulate_media(reduced_motion='reduce')
            page.locator('.host-select').first.click()

            # Verify Server Home card and server context menu both expose Port forwarding.
            expect(page.locator('.overview-port-forwarding')).to_have_accessible_name('Port forwarding')
            app.screenshot('home-dark.png')
            row = page.locator('.host-row').first
            row.locator('.host-more').click()
            menu = row.locator('.context-popover')
            expect(menu.get_by_role('button', name='Port forwarding', exact=True)).to_be_visible()
            app.screenshot('menu-dark.png')
            menu.get_by_role('button', name='Port forwarding', exact=True).click()

            expect(page.locator('.connection-state')).to_have_text('SSH connected')
            expect(page.locator('.workbench-tab.active .workbench-tab-select')).to_have_text('Port forwarding')
            view = page.locator('.port-forwarding-page')
            expect(view).to_be_visible()
            expect(view.locator('.nginx-title')).to_have_text('Port forwarding')
            expect(view.locator('.port-forward-empty')).to_contain_text('No port forwarding rules yet')

            # Port forwarding must NOT appear inside the remote Server Desktop.
            app.workspace('Desktop')
            expect(page.locator('.desktop-shortcuts').get_by_role('button', name='Port forwarding', exact=True)).to_have_count(0)
            expect(page.locator('.desktop-dock').get_by_role('button', name='Port forwarding', exact=True)).to_have_count(0)
            launcher_dialog = app.apps()
            expect(launcher_dialog.get_by_role('button', name='Port forwarding', exact=True)).to_have_count(0)
            close_dialog(launcher_dialog)
            app.workspace('Port forwarding')

            # 1. Local port forwarding (-L) with auto-assigned listen port (0) and auto-start enabled.
            view.get_by_role('button', name='New rule…', exact=True).first.click()
            dialog = page.get_by_role('dialog', name='New port forwarding rule', exact=True)
            expect(dialog).to_be_visible()
            # Verify compact left-aligned checkboxes and visible dark-mode label contrast.
            check_metrics = dialog.locator('.port-forward-check').first.evaluate("""el => {
                const input = el.querySelector('input[type=checkbox]').getBoundingClientRect();
                const row = el.getBoundingClientRect();
                const color = getComputedStyle(el).color;
                return { inputW: Math.round(input.width), inputH: Math.round(input.height), leftDelta: Math.round(input.left - row.left), color };
            }""")
            assert check_metrics['inputW'] == 16 and check_metrics['inputH'] == 16 and check_metrics['leftDelta'] <= 4, check_metrics
            app.screenshot('dialog-dark.png')
            dialog.get_by_role('textbox', name='Rule name (optional)', exact=True).fill('Internal API')
            dialog.get_by_role('textbox', name='Listen port on this computer (0 for automatic)', exact=True).fill('0')
            dialog.get_by_role('textbox', name='Target host (from SSH server)', exact=True).fill('tunnel-fixture.test')
            dialog.get_by_role('textbox', name='Target port', exact=True).fill(str(service_port))
            dialog.get_by_role('checkbox', name='Start automatically when connected', exact=True).click()
            dialog.get_by_role('button', name='Save rule', exact=True).click()
            expect(dialog).to_have_count(0)

            rows = view.locator('.port-forward-row')
            expect(rows).to_have_count(1)
            local_status = rows.nth(0).locator('.port-forward-status')
            expect(local_status).to_contain_text('Listening on this computer at 127.0.0.1:', timeout=15000)
            expect(rows.nth(0).locator('.port-forward-route')).to_contain_text('This computer 127.0.0.1:')
            local_port = extract_bound_port(local_status.inner_text())
            with urllib.request.urlopen(f'http://127.0.0.1:{local_port}/health', timeout=10) as resp:
                assert resp.read().decode() == f'echo:127.0.0.1:{local_port}:/health'
            expect(local_status).to_contain_text('(1 total)', timeout=10000)

            # 2. Dynamic SOCKS5 proxy (-D) resolving hostnames on the SSH server.
            view.get_by_role('button', name='New rule…', exact=True).click()
            dialog = page.get_by_role('dialog', name='New port forwarding rule', exact=True)
            dialog.get_by_role('button', name='SOCKS5 (-D)', exact=True).click()
            expect(dialog.get_by_role('textbox', name='Target port', exact=True)).to_have_count(0)
            dialog.get_by_role('textbox', name='Rule name (optional)', exact=True).fill('Jump SOCKS')
            dialog.get_by_role('textbox', name='Listen port on this computer (0 for automatic)', exact=True).fill('0')
            dialog.get_by_role('button', name='Save rule', exact=True).click()
            expect(rows).to_have_count(2)
            socks_status = rows.nth(1).locator('.port-forward-status')
            expect(socks_status).to_contain_text('Listening on this computer at socks5h://127.0.0.1:', timeout=15000)
            socks_port = extract_bound_port(socks_status.inner_text())
            body = socks5_http_get(socks_port, 'tunnel-fixture.test', service_port, '/socks-ok')
            assert body == f'echo:tunnel-fixture.test:{service_port}:/socks-ok', body
            expect(socks_status).to_contain_text('(1 total)', timeout=10000)

            # 3. Remote port forwarding (-R) forwarding from SSH server port back to local client service.
            view.get_by_role('button', name='New rule…', exact=True).click()
            dialog = page.get_by_role('dialog', name='New port forwarding rule', exact=True)
            dialog.get_by_role('button', name='Remote (-R)', exact=True).click()
            dialog.get_by_role('textbox', name='Rule name (optional)', exact=True).fill('Webhook callback')
            dialog.get_by_role('textbox', name='Listen port on SSH server (0 for automatic)', exact=True).fill('0')
            dialog.get_by_role('textbox', name='Target host (on this computer)', exact=True).fill('127.0.0.1')
            dialog.get_by_role('textbox', name='Target port', exact=True).fill(str(service_port))
            dialog.get_by_role('button', name='Save rule', exact=True).click()
            expect(rows).to_have_count(3)
            remote_status = rows.nth(2).locator('.port-forward-status')
            expect(remote_status).to_contain_text('Listening on SSH server at 127.0.0.1:', timeout=15000)
            expect(rows.nth(2).locator('.port-forward-route')).to_contain_text('Server 127.0.0.1:')
            remote_port = extract_bound_port(remote_status.inner_text())
            with urllib.request.urlopen(f'http://127.0.0.1:{remote_port}/remote-callback', timeout=10) as resp:
                assert resp.read().decode() == f'echo:127.0.0.1:{remote_port}:/remote-callback'
            expect(remote_status).to_contain_text('(1 total)', timeout=10000)
            expect(view.locator('.nginx-status')).to_have_text('3 active')
            app.screenshot('workspace-dark.png')

            # Live language switching updates labels, badges, routes, and status lines without remounting.
            app.settings('General')
            select_app_language(page, '简体中文')
            app.servers()
            expect(view.locator('.nginx-title')).to_have_text('端口映射')
            expect(view.locator('.nginx-status')).to_have_text('3 个运行中')
            expect(rows.nth(0).locator('.port-forward-badge')).to_have_text('本地转发 (-L)')
            expect(rows.nth(2).locator('.port-forward-badge')).to_have_text('远程转发 (-R)')
            expect(rows.nth(0).locator('.port-forward-route')).to_contain_text('本机 127.0.0.1:')
            expect(rows.nth(2).locator('.port-forward-route')).to_contain_text('服务器 127.0.0.1:')
            expect(rows.nth(0).locator('.port-forward-status')).to_contain_text('本机正在监听 127.0.0.1:')
            expect(rows.nth(2).locator('.port-forward-status')).to_contain_text('服务器正在监听 127.0.0.1:')
            app.settings('常规')
            select_app_language(page, 'English')
            app.servers()
            expect(view.locator('.nginx-title')).to_have_text('Port forwarding')

            # Closing the Port forwarding tab keeps tunnels running for the SSH session.
            page.get_by_role('button', name='Close Port forwarding tab', exact=True).click()
            expect(view).to_have_count(0)
            with urllib.request.urlopen(f'http://127.0.0.1:{local_port}/still-alive', timeout=10) as resp:
                assert resp.read().decode().endswith(':/still-alive')

            # Disconnect stops all tunnels; reopening from the Home card reconnects and auto-starts marked rules.
            page.get_by_role('button', name='Disconnect', exact=True).click()
            eventually(lambda: _port_closed(local_port) and _port_closed(remote_port))
            app.workspace('Home')
            page.locator('.overview-port-forwarding').click()
            expect(page.locator('.connection-state')).to_have_text('SSH connected')
            expect(rows).to_have_count(3)
            expect(rows.nth(0).locator('.port-forward-status')).to_contain_text('Listening on this computer at 127.0.0.1:', timeout=15000)
            expect(rows.nth(1).locator('.port-forward-status')).to_have_text('Stopped')
            expect(view.locator('.nginx-status')).to_have_text('1 active')

            # Delete confirmation stops the running tunnel and persists config.json.
            rebound_port = extract_bound_port(rows.nth(0).locator('.port-forward-status').inner_text())
            rows.nth(0).get_by_role('button', name='Delete rule', exact=True).click()
            confirm = page.get_by_role('dialog', name='Delete port forwarding rule', exact=True)
            expect(confirm).to_contain_text('Internal API')
            confirm.get_by_role('button', name='Delete rule', exact=True).click()
            expect(rows).to_have_count(2)
            eventually(lambda: _port_closed(rebound_port))

            saved_config = json.loads((out / 'desktop/config.json').read_text(encoding='utf-8'))
            saved_names = [r.get('name') for r in saved_config['config']['servers'][0]['port_forwards']]
            assert saved_names == ['Jump SOCKS', 'Webhook callback'], saved_names
            print('SSH local (-L), dynamic SOCKS5 (-D), remote (-R), auto-start, and persistence passed.')


def _port_closed(port: int) -> bool:
    try:
        with socket.create_connection(('127.0.0.1', port), timeout=0.3):
            return False
    except OSError:
        return True


if __name__ == '__main__':
    main()
