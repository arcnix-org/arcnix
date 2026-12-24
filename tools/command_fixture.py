"""Loopback-only SSH fixture that really runs commands, for the copilot's command tests.

Install: python -m pip install --target artifacts/python paramiko
Run: python tools/command_fixture.py --ready artifacts/command-fixture.json

Unlike sftp_fixture.py, it runs what it is asked to in /bin/sh, as the account that started it, in a
temporary home. Every account name that starts with `arcnix-test-` signs in and gets an empty home
of its own, so tests share nothing and clean up nothing: the homes go when the fixture stops. So it
listens on 127.0.0.1 only, and its password is random and written only to the
ready file, which only that account can read. Never run it on a shared or production server.

A `sudo` of its own comes first in PATH. It never becomes another user: it asks for a password as
sudo -S does, and runs the rest as the same account.

Files in an account's home, `homes`/<account>, choose what goes wrong. `fault` names one:
  split          stderr arrives one byte at a time
  lost-ready     the connection ends when the helper says it is ready
  lost-line      the connection ends once half of the command line arrived
  lost-sent      the connection ends once the whole command line reached the server
  lost-started   the connection ends when the helper says the command started
  lost-finished  the connection ends when the helper says the command finished
  cut-finished   the connection ends after half of that report arrived
  lost-status    the connection ends once all of that report arrived, without an exit status
  false-status   the exit status contradicts that report
  no-finished    that report is withheld, and the exit status is sent
  never-ready    the helper's reports before the command are withheld
`sudo-mode` names one: password (the default), free, denied, missing.
`login-shell` is the path of the account's shell instead of /bin/sh.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "artifacts" / "python"))
import paramiko

ACCOUNT = re.compile(r"arcnix-test-[a-z0-9-]{1,64}")
SUDO = r"""#!/bin/sh
mode=$(cat "$HOME/sudo-mode" 2>/dev/null || echo password)
prompt="Password:"
while [ $# -gt 0 ]; do
  case "$1" in
    -S) shift ;;
    -p) prompt=$2; shift 2 ;;
    --) shift; break ;;
    *) echo "sudo: unexpected $1" >&2; exit 1 ;;
  esac
done
[ "$mode" = free ] && exec "$@"
tries=0
while [ $tries -lt 3 ]; do
  printf "%s" "$prompt" >&2
  IFS= read -r given || { echo "sudo: no password was provided" >&2; exit 1; }
  echo asked >> "$HOME/sudo-asked"
  if [ "$given" = "$(cat "$HOME/../../sudo-secret")" ]; then
    [ "$mode" = denied ] && { echo "arcnix is not in the sudoers file." >&2; exit 1; }
    exec "$@"
  fi
  echo "Sorry, try again." >&2
  tries=$((tries + 1))
done
echo "sudo: 3 incorrect password attempts" >&2
exit 1
"""


class Server(paramiko.ServerInterface):
    def __init__(self, fixture):
        self.fixture = fixture

    def get_allowed_auths(self, username):
        return "password"

    def check_auth_password(self, username, password):
        if not ACCOUNT.fullmatch(username) or not secrets.compare_digest(password, self.fixture.password):
            return paramiko.AUTH_FAILED
        self.home = self.fixture.homes / username
        self.home.mkdir(exist_ok=True)
        return paramiko.AUTH_SUCCESSFUL

    def check_channel_request(self, kind, chanid):
        allowed = kind == "session"
        return paramiko.OPEN_SUCCEEDED if allowed else paramiko.OPEN_FAILED_ADMINISTRATIVELY_PROHIBITED

    def check_channel_exec_request(self, channel, command):
        run = threading.Thread(target=self.fixture.run, daemon=True,
                               args=(self.home, channel, command.decode("utf-8", "surrogateescape")))
        run.start()
        return True


class Fixture:
    def __init__(self, base, password):
        self.password = password
        self.homes = base / "homes"
        self.bin = base / "bin"
        self.homes.mkdir()
        self.bin.mkdir()

    def run(self, home, channel, command):
        def setting(name):
            path = home / name
            return path.read_text(encoding="utf-8").strip() if path.exists() else ""

        helper = "arcnix-copilot-run" in command
        fault = setting("fault") if helper else ""
        missing = helper and setting("sudo-mode") == "missing"
        path = "/usr/bin:/bin:/usr/sbin:/sbin"
        if missing:
            # A PATH without any sudo, for `command -v`.
            path = str(self.bin.parent / "nosudo")
        shell = setting("login-shell") or "/bin/sh"
        # `key` and `line` are the names of the helper's own variables, exported as an account could.
        env = {"HOME": str(home), "key": "exported", "line": "exported", "PATH": path if missing else f"{self.bin}:{path}",
               "SHELL": shell, "USER": home.name, "LANG": "en_US.UTF-8"}
        if helper:
            with (home / "launched").open("a", encoding="utf-8") as launched:
                launched.write(json.dumps(command) + "\n")
        child = subprocess.Popen([shell, "-c", command], cwd=home, env=env,
                                 stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                 start_new_session=True)
        lost = threading.Event()
        ready = threading.Event()

        def lose():
            lost.set()
            channel.get_transport().close()

        def feed():
            line = b""
            try:
                while True:
                    data = channel.recv(4096)
                    if not data:
                        break
                    if ready.is_set() and fault in ("lost-line", "lost-sent"):
                        line += data
                        if not line.endswith(b"\n"):
                            continue
                        if fault == "lost-line":
                            child.stdin.write(line[:len(line) // 2])
                            child.stdin.flush()
                        else:
                            child.stdin.write(line)
                            child.stdin.flush()
                        lose()
                        break
                    child.stdin.write(data)
                    child.stdin.flush()
            except (OSError, ValueError):
                pass
            try:
                child.stdin.close()
            except OSError:
                pass

        def pump(stream, send, reports):
            seen = b""
            try:
                while True:
                    data = os.read(stream.fileno(), 4096)
                    if not data:
                        break
                    if reports:
                        seen = (seen + data)[-65536:]
                        if re.search(rb"<arcnix-[0-9a-f]+ ready>", seen):
                            ready.set()
                            if fault == "never-ready":
                                continue
                        for name, report in (("lost-ready", b" ready>"), ("lost-started", b" started>"),
                                             ("lost-finished", b" finished ")):
                            if fault == name and report in seen:
                                lose()
                        finished = re.search(rb"<arcnix-[0-9a-f]{32} finished [^>]*>", data)
                        if finished and fault in ("cut-finished", "lost-status", "no-finished"):
                            start, end = finished.span()
                            if fault == "cut-finished":
                                send(data[:(start + end) // 2])
                            elif fault == "lost-status":
                                send(data)
                            if fault == "no-finished":
                                data = data[:start] + data[end:]
                            else:
                                # What was sent arrives before the connection ends.
                                time.sleep(0.3)
                                lose()
                    if lost.is_set():
                        continue
                    if reports and fault == "split":
                        for byte in data:
                            send(bytes([byte]))
                            time.sleep(0.001)
                    else:
                        send(data)
            except (OSError, EOFError):
                # The other side is gone; the command goes on, as under a real server.
                while os.read(stream.fileno(), 4096):
                    pass

        threading.Thread(target=feed, daemon=True).start()
        pumps = [threading.Thread(target=pump, daemon=True, args=args)
                 for args in ((child.stdout, channel.sendall, False), (child.stderr, channel.sendall_stderr, helper))]
        for thread in pumps:
            thread.start()
        code = child.wait()
        for thread in pumps:
            thread.join(10)
        try:
            os.killpg(child.pid, signal.SIGTERM)
        except (ProcessLookupError, PermissionError):
            pass
        if not lost.is_set():
            try:
                status = code if code >= 0 else 128 - code
                channel.send_exit_status(3 if fault == "false-status" else status)
                channel.close()
            except (OSError, EOFError):
                pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ready", type=Path, required=True)
    args = parser.parse_args()
    host_key = paramiko.RSAKey.generate(2048)
    transports = []
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    with tempfile.TemporaryDirectory(prefix="arcnix-command-fixture-") as directory, socket.socket() as listener:
        base = Path(directory).resolve()
        fixture = Fixture(base, secrets.token_urlsafe(24))
        sudo = fixture.bin / "sudo"
        sudo.write_text(SUDO, encoding="utf-8")
        sudo.chmod(0o755)
        sudo_secret = secrets.token_urlsafe(18)
        (base / "sudo-secret").write_text(sudo_secret, encoding="utf-8")
        nosudo = base / "nosudo"
        nosudo.mkdir()
        for name in ("sh", "id"):
            real = next(p for p in (Path("/bin") / name, Path("/usr/bin") / name) if p.exists())
            (nosudo / name).symlink_to(real)
        listener.bind(("127.0.0.1", 0))
        listener.listen(16)
        args.ready.parent.mkdir(parents=True, exist_ok=True)
        args.ready.unlink(missing_ok=True)
        ready = dict(address="127.0.0.1:%d" % listener.getsockname()[1], homes=str(fixture.homes),
                     password=fixture.password, sudo_password=sudo_secret)
        staged = args.ready.with_suffix(".tmp")
        with os.fdopen(os.open(staged, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as output:
            json.dump(ready, output)
        staged.replace(args.ready)
        print("Command fixture ready", flush=True)

        def serve(peer):
            transport = paramiko.Transport(peer)
            transport.get_security_options().kex = ("ecdh-sha2-nistp256", "diffie-hellman-group14-sha256")
            transports.append(transport)
            transport.add_server_key(host_key)
            try:
                transport.start_server(server=Server(fixture))
                while transport.is_active():
                    time.sleep(0.05)
            except (EOFError, paramiko.SSHException):
                pass
            finally:
                transport.close()

        try:
            while True:
                peer, _ = listener.accept()
                threading.Thread(target=serve, args=(peer,), daemon=True).start()
        except KeyboardInterrupt:
            pass
        finally:
            for transport in transports:
                transport.close()
            args.ready.unlink(missing_ok=True)


if __name__ == "__main__":
    main()
