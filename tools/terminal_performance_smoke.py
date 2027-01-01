"""Measure Glitty in Windows WebView2 against the isolated loopback SSH peer."""
import json
import math
import re
import string
import statistics
import time

from desktop_fixture import Desktop, Peer, ROOT, expect


ROUNDS = 4


def key_stats(samples):
    ordered = sorted(samples)
    return dict(p50=round(statistics.median(ordered), 1),
                p95=ordered[math.ceil(len(ordered) * .95) - 1])


def main():
    out = ROOT / 'artifacts' / 'terminal-performance' / str(time.time_ns())
    out.mkdir(parents=True)
    with Peer(out / 'peer') as peer, Desktop(
        out / 'desktop', peer.config([peer.profile('Engines')], out),
    ) as app:
        page = app.page
        errors = []
        page.on('pageerror', lambda error: errors.append(str(error)))
        app.connect()
        app.application('Terminal')
        window = page.locator('.desktop-window.app-terminal.active')
        surface = window.locator('.terminal-surface')
        screen = surface.locator('.glitty-lines')
        keyboard = surface.locator('.glitty textarea')
        runs = []
        expect(screen).to_be_visible()
        expect(screen).to_contain_text('Arcnix terminal fixture', timeout=15000)

        def command(value, marker=None):
            keyboard.focus()
            page.keyboard.insert_text(value)
            page.keyboard.press('Enter')
            if marker:
                expect(screen).to_contain_text(marker, timeout=15000)

        def timed(key, marker):
            # Clock and observation live inside the WebView. Wait for rendered rows,
            # not for a packet, a network event, or a Python polling interval.
            screen.evaluate("""(node, marker) => {
                window.sample = new Promise((resolve, reject) => {
                    const timeout = setTimeout(() => reject(new Error('Terminal sample timed out')), 30000);
                    window.addEventListener('keydown', () => {
                        const start = performance.now();
                        let last = start, maxGap = 0;
                        function check() {
                            const now = performance.now();
                            maxGap = Math.max(maxGap, now-last);
                            last = now;
                            if (node.textContent.replaceAll('\\u00a0', ' ').includes(marker)) {
                                clearTimeout(timeout);
                                resolve([now-start, maxGap]);
                            } else if (now-start < 30000) requestAnimationFrame(check);
                        }
                        requestAnimationFrame(check);
                    }, {capture:true,once:true});
                });
            }""", marker)
            page.keyboard.press(key)
            result = page.evaluate('window.sample')
            return [round(v, 1) for v in result]

        def measure(index):
            keyboard.focus()
            expect(keyboard).to_be_focused()
            page.keyboard.press('Control+Shift+l')
            expect(screen).not_to_contain_text('BURST COMPLETE')
            expect(screen).not_to_contain_text('Screen-Restored')
            page.wait_for_timeout(200)
            keyboard.focus()
            prefix = f'echo r{index}-'
            page.keyboard.insert_text(prefix)
            expect(screen).to_contain_text(prefix)
            samples = []
            for k in string.ascii_lowercase:
                prefix += k
                samples.append(timed(k, prefix)[0])
            page.keyboard.press('Enter')
            expect(screen).to_contain_text(re.compile(re.escape(prefix) + r'\s*' + re.escape(prefix[5:])))
            result = dict(keys_ms=samples, **key_stats(samples))
            for case, marker in [('burst', 'BURST COMPLETE'), (f'redraw {index}', f'REDRAW-{index}')]:
                keyboard.focus()
                page.keyboard.insert_text(case)
                expect(screen).to_contain_text(case)
                page.wait_for_timeout(200)
                result[case.split()[0]] = timed('Enter', marker)
                page.wait_for_timeout(300)
            runs.append(result)
            print(index, {k: v for k, v in result.items() if k != 'keys_ms'}, flush=True)

        def compatibility():
            command('unicode', '中文终端')
            command('ansi', 'RED')
            command('size')
            expect(screen).to_contain_text(re.compile(r'\d+x\d+'))
            size = re.search(r'\d+x\d+', screen.inner_text())[0]
            assert screen.locator('span').filter(has_text='RED').first.evaluate(
                'e => getComputedStyle(e).color !== getComputedStyle(e.closest(".terminal-surface")).color')

            surface.screenshot(path=str(out / 'glitty.png'))
            command('screen-on', 'Screen-Alternate')
            expect(screen).not_to_contain_text('中文终端')
            command('screen-off', 'Screen-Restored')
            expect(screen).to_contain_text('中文终端')
            page.keyboard.press('Control+c')
            expect(screen).to_contain_text('^C')
            command('echo 中🚀文', re.compile(r'中🚀文\s*中🚀文'))
            keyboard.focus()
            page.keyboard.type('echo eraseX')
            page.keyboard.press('Backspace')
            page.keyboard.type('OK')
            page.keyboard.press('Enter')
            expect(screen).to_contain_text(re.compile(r'eraseOK\s*eraseOK'))
            # Verify that a remote application observes the geometry change.
            maximize = window.locator('.window-maximize')
            maximize.click()
            page.wait_for_timeout(600)
            command('size')
            expect(screen).to_contain_text(re.compile(r'\d+x\d+.*\d+x\d+', re.S))
            expanded = re.findall(r'\d+x\d+', screen.inner_text())[-1]
            assert expanded != size, (expanded, size)
            maximize.click()
            page.wait_for_timeout(600)
            command('size')
            # The first restore can snap a new window to the saved desktop bounds.
            expect(screen).to_contain_text(re.compile(expanded + r'.*\d+x\d+', re.S))
            size = re.findall(r'\d+x\d+', screen.inner_text())[-1]
            assert size != expanded, (expanded, size)
            print('Glitty', size, flush=True)
            assert not errors, errors
            return size

        try:
            size = compatibility()
            for index in range(ROUNDS):
                measure(index)
            last_marker = f'REDRAW-{ROUNDS - 1}'
            expect(screen).to_contain_text(last_marker)
            keyboard.focus()
            expect(keyboard).to_be_focused()
            page.keyboard.press('Shift+PageUp')
            expect(screen).not_to_contain_text(last_marker)
            keyboard.focus()
            page.keyboard.press('Shift+PageDown')
            expect(screen).to_contain_text(last_marker)
            command('echo final-check', re.compile(r'final-check\s*final-check'))
            assert not errors, errors
            keys = [sample for run in runs for sample in run['keys_ms']]
            summary = dict(size=size, keys=len(keys), **key_stats(keys))
            for case in ('burst', 'redraw'):
                # Median elapsed time and median longest animation-frame gap, in ms.
                summary[case] = [round(statistics.median(run[case][i] for run in runs), 1)
                                 for i in range(2)]
            print(summary, flush=True)
            report = dict(summary={'glitty': summary}, runs={'glitty': runs})
            (out / 'results.json').write_text(json.dumps(report, indent=2))
            print(out, flush=True)
        except Exception:
            print('Page errors', errors, out, flush=True)
            page.screenshot(path=str(out / 'failure.png'))
            raise


if __name__ == '__main__':
    main()
