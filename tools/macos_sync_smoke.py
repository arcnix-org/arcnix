"""Run exported Rust sync commands on macOS, or emulate its utility surface on Unix.

Export: ARCNIX_SYNC_FIXTURE=... cargo test -p arcnix-core export_macos_sync_fixture -- --ignored
Run: python3 tools/macos_sync_smoke.py /path/to/fixture.json
Uses only a test-owned HOME; requires /bin/sh and /usr/bin/perl.
"""
import fcntl
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

fixture = json.loads(Path(sys.argv[1]).read_text())
with tempfile.TemporaryDirectory(prefix='arcnix-macos-sync-') as folder:
    root = Path(folder)
    tools = root / 'bin'
    tools.mkdir()
    # Exercise the Darwin branch even on a Linux development computer. Trap any
    # accidental invocation of GNU-only commands after the compatibility layer.
    (tools / 'uname').write_text('#!/bin/sh\nprintf "Darwin\\n"\n')
    (tools / 'uname').chmod(0o700)
    # BSD wc pads counts with spaces, unlike GNU wc when reading from stdin.
    (tools / 'wc').write_text('#!/bin/sh\nprintf "%8s\\n" "$(/usr/bin/wc "$@")"\n')
    (tools / 'wc').chmod(0o700)
    for name in ('flock', 'sha256sum', 'mv', 'ln', 'dd', 'sync', 'head'):
        path = tools / name
        path.write_text(f'#!/bin/sh\necho "Unexpected external {name}" >&2\nexit 99\n')
        path.chmod(0o700)
    home = root / 'home'
    home.mkdir()
    env = dict(os.environ, HOME=str(home), PATH=f'{tools}:/usr/bin:/bin')

    def run(command, data=b'', ok=True):
        result = subprocess.run(['/bin/sh', '-c', command], input=data, env=env,
                                capture_output=True, timeout=15)
        if ok:
            assert result.returncode == 0, result.stderr.decode(errors='replace')
        else:
            assert result.returncode != 0, 'unsafe operation succeeded'
        return result

    def commit(name, expected=b'OK\n'):
        operation = fixture[name]
        assert run(operation['command'], bytes(operation['input'])).stdout == expected

    def read():
        return run(fixture['read']).stdout

    assert read() == b'M\n'
    assert not (home / '.arcnix').exists(), 'read created storage'
    commit('initial')
    assert read() == b'F\n' + bytes(fixture['initial']['input'])
    commit('initial')  # retry is idempotent
    commit('file')  # optimized single-domain update
    assert read() == b'F\n' + bytes(fixture['update']['input'])
    commit('initial', b'STALE\n')
    commit('update')  # already-published revision is idempotent
    assert run(fixture['cookie_read']).stdout == b'M\n'
    commit('cookie')
    assert run(fixture['cookie_read']).stdout == b'F\n' + bytes(fixture['cookie']['input'])

    # Readers and writers must honor the same kernel lock, including after the
    # Perl subprocess exits and control returns to the parent shell.
    state = home / '.arcnix'
    lock = state / '.arcnix-sync.lock'
    with lock.open('r+') as held:
        fcntl.flock(held, fcntl.LOCK_EX)
        started = time.monotonic()
        assert b'timed out' in run(fixture['read'], ok=False).stderr
        assert 4 <= time.monotonic() - started <= 10
    command = fixture['read']
    # Hold a shell descriptor open after invoking the compatibility flock helper.
    prefix = command.split("exec /bin/sh -c ", 1)[1]
    import shlex
    script = shlex.split(prefix)[0]
    compatibility = script.split('limit=', 1)[0]
    holder = subprocess.Popen(['/bin/sh', '-c', compatibility + '\nexec 9>>"$HOME/.arcnix/.arcnix-sync.lock"\nflock -x -w 5 9\nprintf "locked\\n"\nsleep 2\n'],
                              env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert holder.stdout.readline() == b'locked\n'
    with lock.open('r+') as held:
        try:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            pass
        else:
            raise AssertionError('Perl released the parent shell lock')
    assert holder.wait(timeout=5) == 0

    # Reject unowned storage shapes and linked paths without changing live data.
    live = state / 'desktop'
    generation = live.resolve()
    target = generation / 'system.json'
    original = target.read_bytes()
    outside = root / 'outside'
    outside.write_bytes(b'private outside file')
    target.unlink(); target.symlink_to(outside)
    run(fixture['read'], ok=False)
    target.unlink(); target.write_bytes(original)
    run(fixture['initial']['command'], b'wrong checksum', ok=False)
    assert read() == b'F\n' + bytes(fixture['update']['input'])

    # Legacy desktop.json migrates without changing the wire-format revision.
    legacy_home = root / 'legacy-home'
    (legacy_home / '.arcnix').mkdir(parents=True)
    (legacy_home / '.arcnix/desktop.json').write_bytes(bytes(fixture['legacy_bytes']))
    env['HOME'] = str(legacy_home)
    assert read() == b'F\n' + bytes(fixture['legacy_bytes'])
    commit('legacy')
    assert read() == b'F\n' + bytes(fixture['initial']['input'])
    print('macOS compatibility: full/file/cookie commits, retry, stale revision, locks, unsafe paths, checksum failure, and legacy migration passed')
