"""Checks the copilot's reads in WSL 2, on Windows x64, in a distribution made for it and removed again.

Run:      python tools/copilot_wsl_acceptance.py --octos path\\to\\octos-2.1.0-1-windows-x64.zip
By hand:  python tools/copilot_wsl_acceptance.py --octos ... --manual
Leftovers of a run that was cut off:  python tools/copilot_wsl_acceptance.py --clean

Needs WSL 2, the build tools of docs/en/development.md, about 8 GB of free space, and the Octos package
built for Windows with arcnix-org/octos-build (see "Copilot preview on Windows x64" there). The first
run downloads Ubuntu's WSL image (371 MB) into artifacts/wsl and checks its SHA-256.

It touches one distribution, `arcnix-acceptance-` and random digits, that it installs itself. It never
runs `wsl --shutdown`, changes no other distribution and removes its own at the end, also after a
failure. It removes a distribution only if the id, name and place Windows has registered are the ones
the run recorded in its folder; otherwise it leaves it, says so and fails. The provider is a script on this computer's loopback address, and every key, password and
private file is made up. The result is printed and kept in artifacts/wsl/report-*.txt.
"""
from __future__ import annotations

import argparse
import datetime
import hashlib
import http.server
import json
import ntpath
import os
from pathlib import Path
import platform
import re
import secrets
import shutil
import socket
import subprocess
import sys
import threading
from typing import NamedTuple
import urllib.request

ROOT = Path(__file__).resolve().parents[1]
WORK = ROOT / "artifacts" / "wsl"
PREFIX = "arcnix-acceptance-"
NAME = re.compile(re.escape(PREFIX) + "[0-9a-f]{8}")
# Where Windows registers each user's distributions, one key per installation, named by its id.
REGISTRY = r"Software\Microsoft\Windows\CurrentVersion\Lxss"
IDENTITY = re.compile(r"\{[0-9A-Fa-f]{8}(-[0-9A-Fa-f]{4}){3}-[0-9A-Fa-f]{12}\}")
RECORD = "run.json"
IMAGE = "https://releases.ubuntu.com/24.04/ubuntu-24.04.5-wsl-amd64.wsl"
IMAGE_SHA256 = "bb415d824822c4b878125729af451a5d18fb13d1cf5cbed9a7393ad64ac6039e"
ACCOUNT = "tester"
NO_WINDOW = 0x08000000

CORE = ["-p", "arcnix-core", "--features", "test-support", "--test", "copilot_wsl_integration"]
PANEL = ["-p", "arcnix", "--bin", "arcnix", "--features", "copilot-preview,copilot-local"]
APP = ["-p", "arcnix", "--bin", "arcnix", "--features",
       "copilot-preview,copilot-local,arcnix-core/test-support"]
ROOT_TEST = "a_distribution_that_opens_as_root_is_refused"
INSTALLATION_TEST = "an_installation_is_told_from_a_later_one"
READ_TESTS = [
    "reads_give_the_content_and_nothing_protected",
    "a_stopped_read_leaves_nothing_running",
    "a_stopped_distribution_stays_stopped",
]
PANEL_TEST = "automation::copilot_thread::smoke::wsl::a_distribution_is_read_with_consent_and_apart_from_ssh"

# As root in the new distribution. The SSH server only runs while a test runs it, on its own port:
# every WSL 2 distribution shares one network, so the usual one could be in use.
SETUP = r"""set -eu
export DEBIAN_FRONTEND=noninteractive PATH=/usr/sbin:/usr/bin:/sbin:/bin
mkdir -p /etc/arcnix-acceptance /etc/cloud
printf %s '@RUN@' > /etc/arcnix-acceptance/run
touch /etc/cloud/cloud-init.disabled
printf '[boot]\nsystemd=true\n[user]\ndefault=@DEFAULT@\n' > /etc/wsl.conf
if ! [ -x /usr/sbin/sshd ]; then
  printf '#!/bin/sh\nexit 101\n' > /usr/sbin/policy-rc.d; chmod 755 /usr/sbin/policy-rc.d
  ln -sf /dev/null /etc/systemd/system/ssh.socket; ln -sf /dev/null /etc/systemd/system/ssh.service
  apt-get -qq update >/dev/null
  apt-get -qq install --no-install-recommends openssh-server >/dev/null
fi
id -u @ACCOUNT@ >/dev/null 2>&1 || useradd --create-home --shell /bin/bash --groups systemd-journal @ACCOUNT@
printf '%s:%s\n' '@ACCOUNT@' '@PASSWORD@' | chpasswd
cat > /etc/arcnix-acceptance/sshd_config <<'END'
Port @PORT@
ListenAddress 127.0.0.1
HostKey /etc/ssh/ssh_host_ed25519_key
PidFile none
UsePAM no
PasswordAuthentication yes
KbdInteractiveAuthentication no
AllowUsers @ACCOUNT@
Subsystem sftp internal-sftp
END
mkdir -p /run/sshd
/usr/sbin/sshd -t -f /etc/arcnix-acceptance/sshd_config
"""

SAMPLES = r"""set -eu
cd; mkdir -p docs .aws
printf 'Sample note. Nothing here is private.\n' > docs/note.txt
printf 'made-up credentials\n' > .aws/credentials
ln -f .aws/credentials docs/hard-link.txt
"""


class Stop(Exception):
    """Something this script needs is missing, or went wrong outside the tests."""


def say(text):
    print(text, flush=True)


def wsl(*args, script=None, check=True):
    """Runs wsl.exe. A `script` goes in on standard input, so nothing quotes it on the way."""
    launcher = Path(os.environ["SystemRoot"]) / "System32" / "wsl.exe"
    result = subprocess.run(
        [str(launcher), *args], env=dict(os.environ, WSL_UTF8="1"), creationflags=NO_WINDOW,
        input=(script or "").encode(), stdout=subprocess.PIPE, stderr=subprocess.PIPE,
    )
    text = result.stdout.decode("utf-8", "replace").strip()
    diagnostic = result.stderr.decode("utf-8", "replace").strip()
    if check and result.returncode:
        text = "\n".join(filter(None, (text, diagnostic)))
        raise Stop(f"wsl {' '.join(args[:3])} failed ({result.returncode}):\n{text}")
    if diagnostic:
        print(diagnostic, file=sys.stderr)
    return text


class Registered(NamedTuple):
    """A distribution as Windows has it registered for this user."""
    id: str
    name: str | None
    location: str | None


def registered(root=REGISTRY):
    """Every distribution registered for this user. Raises Stop if that cannot be read completely."""
    import winreg

    def value(key, name):
        try:
            found, kind = winreg.QueryValueEx(key, name)
        except FileNotFoundError:
            return None
        return found if kind == winreg.REG_SZ else None

    try:
        try:
            top = winreg.OpenKey(winreg.HKEY_CURRENT_USER, root)
        except FileNotFoundError:
            return []  # Windows' own answer: no distribution was ever registered here.
        found = []
        with top:
            for index in range(winreg.QueryInfoKey(top)[0]):
                name = winreg.EnumKey(top, index)
                if IDENTITY.fullmatch(name):
                    with winreg.OpenKey(top, name) as key:
                        found.append(Registered(name, value(key, "DistributionName"), value(key, "BasePath")))
        return found
    except OSError as problem:
        raise Stop(f"Cannot read which distributions are registered: {problem}") from problem


def same_place(one, other):
    """Whether two Windows paths are one, however Windows writes them."""
    plain = lambda path: ntpath.normcase(ntpath.normpath(path.removeprefix("\\\\?\\")))
    return bool(one and other) and plain(one) == plain(other)


def read_record(folder):
    """What the run that made `folder` wrote there about its distribution."""
    try:
        record = json.loads((folder / RECORD).read_text(encoding="utf-8"))
        name, run, disk, identity = (record[key] for key in ("name", "run", "disk", "id"))
    except (OSError, ValueError, KeyError, TypeError) as problem:
        raise Stop(f"{folder} has no readable record of the run that made it") from problem
    if not (name == folder.name and NAME.fullmatch(name) and isinstance(run, str)
            and re.fullmatch("[0-9a-f]{32}", run)
            and isinstance(disk, str) and any(same_place(disk, str(folder / part)) for part in ("disk", "replacement"))
            and (identity is None or isinstance(identity, str) and IDENTITY.fullmatch(identity))):
        raise Stop(f"The record in {folder} does not describe a distribution made there")
    return record


def owned(record, entries):
    """The registered distribution `record` describes, or None if nothing of it is registered.

    Raises Stop if something registered has its id, name or place, but not all three."""
    def same(one, other):
        return bool(one and other) and one.casefold() == other.casefold()

    related = [entry for entry in entries
               if same(entry.id, record["id"]) or same(entry.name, record["name"])
               or same_place(entry.location, record["disk"])]
    if not related:
        return None
    entry = related[0]
    if (len(related) == 1 and same(entry.id, record["id"]) and entry.name == record["name"]
            and same_place(entry.location, record["disk"])):
        return entry
    seen = "; ".join(f"{e.name} {e.id} in {e.location}" for e in related)
    raise Stop(f"Not removed: cannot verify that this run made it. Registered: {seen}. "
               f"Recorded: {record['name']} {record['id']} in {record['disk']}")


def unregister(record):
    """Removes the distribution `record` describes, and makes sure that Windows no longer has it."""
    if owned(record, registered()) is None:
        return
    wsl("--unregister", record["name"])
    if owned(record, registered()) is not None:
        raise Stop(f"{record['name']} is still registered")


def discard(folder):
    """Deletes a run's folder, its record last, so that a deletion cut off can be done again."""
    # Reinstallation alternates between two disk directories. Check both before cleanup.
    for entry in registered():
        if any(same_place(entry.location, str(folder / part)) for part in ("disk", "replacement")):
            raise Stop(f"Not removed: {entry.name} is still registered in {folder}")
    try:
        for path in folder.iterdir():
            if path.name != RECORD:
                shutil.rmtree(path) if path.is_dir() and not path.is_symlink() else path.unlink()
        (folder / RECORD).unlink()
        folder.rmdir()
    except OSError as problem:
        raise Stop(f"The distribution is removed, but not its folder {folder}: {problem}") from problem


def digest(path):
    found = hashlib.sha256()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1 << 20), b""):
            found.update(block)
    return found.hexdigest()


def image():
    """Ubuntu's image, as pinned here."""
    path = WORK / IMAGE.rsplit("/", 1)[1]
    if not path.exists():
        say(f"Downloading {IMAGE} ...")
        part = path.with_suffix(".part")
        with urllib.request.urlopen(IMAGE, timeout=60) as source, part.open("wb") as target:
            shutil.copyfileobj(source, target, 1 << 20)
        part.replace(path)
    if digest(path) != IMAGE_SHA256:
        raise Stop(f"{path} is not the image this script expects. Remove it and run this again.")
    return path


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class Distribution:
    """The one distribution of this run. Only what `install` installed is ever removed."""

    def __init__(self):
        self.name = PREFIX + secrets.token_hex(4)
        self.folder = WORK.resolve() / self.name
        self.run = secrets.token_hex(16)
        self.password = secrets.token_urlsafe(18)
        self.port = free_port()
        self.prepared = self.folder / "prepared.tar"
        self.record = {"name": self.name, "run": self.run, "disk": str(self.folder / "disk"), "id": None}

    def write_record(self, identity):
        self.record["id"] = identity
        part = self.folder / (RECORD + ".part")
        part.write_text(json.dumps(self.record, indent=2), encoding="utf-8")
        part.replace(self.folder / RECORD)

    def install(self, source):
        before = registered()
        if owned(dict(self.record, id=None), before) is not None:
            raise Stop(f"{self.name} exists already")
        Path(self.record["disk"]).mkdir(parents=True, exist_ok=True)
        self.write_record(None)
        try:
            wsl("--import", self.name, self.record["disk"], str(source), "--version", "2")
        finally:
            # Also after a failure, which can leave it registered.
            self.identify(before)
        if self.record["id"] is None:
            raise Stop(f"Windows did not register {self.name}")

    def identify(self, before):
        """Records the id Windows gave the distribution. It must be new, with this name and place."""
        known = {entry.id.casefold() for entry in before}
        new = [entry for entry in registered() if entry.id.casefold() not in known
               and entry.name == self.name and same_place(entry.location, self.record["disk"])]
        if len(new) == 1:
            self.write_record(new[0].id)

    def setup(self, default):
        script = SETUP
        for key, value in {"RUN": self.run, "DEFAULT": default, "ACCOUNT": ACCOUNT,
                           "PASSWORD": self.password, "PORT": str(self.port)}.items():
            script = script.replace(f"@{key}@", value)
        self.sh(script, user="root")
        self.stop()
        found = self.sh("id -un")
        if found != default:
            raise Stop(f"The distribution opens as {found!r}, not as {default}")

    def sh(self, script, user=None):
        who = ["--user", user] if user else []
        return wsl("--distribution", self.name, *who, "--cd", "/", "--exec", "/bin/sh", "-s", script=script)

    def stop(self):
        wsl("--terminate", self.name)

    def export(self):
        self.stop()
        wsl("--export", self.name, str(self.prepared))

    def reinstall(self):
        """Removed and installed again under its name, with the same content."""
        unregister(self.checked())
        # Windows may still hold the old virtual disk after unregister returns.
        previous = Path(self.record["disk"]).name
        self.record["disk"] = str(self.folder / ("replacement" if previous == "disk" else "disk"))
        self.install(self.prepared)

    def checked(self):
        """The record on disk, which must be this run's own."""
        record = read_record(self.folder)
        if record != self.record:
            raise Stop(f"The record in {self.folder} is not this run's")
        return record

    def remove(self):
        if not self.folder.exists():
            # A missing run folder is not proof that Windows dropped the registration.
            # Without the on-disk record we may check for it, but never unregister it.
            if owned(self.record, registered()) is not None:
                raise Stop(f"{self.name} is still registered but its run folder is missing")
            return
        unregister(self.checked())
        discard(self.folder)


def removed(distribution):
    """Removes the distribution at the end of a run. False, with the reason said, if it could not."""
    try:
        distribution.remove()
    except Stop as problem:
        say(f"CLEANUP FAILED: {problem}")
        return False
    say(f"Removed {distribution.name}.")
    return True


def clean():
    """Removes what earlier runs in this checkout left, and only what can be verified as theirs."""
    folders = {path.name: path for path in (WORK.resolve().iterdir() if WORK.is_dir() else [])
               if NAME.fullmatch(path.name)}
    names = {entry.name for entry in registered() if entry.name and NAME.fullmatch(entry.name)}
    left = []
    for name in sorted(names | set(folders)):
        try:
            if name not in folders:
                raise Stop("It is registered, but no run in this checkout has a record of it")
            unregister(read_record(folders[name]))
            discard(folders[name])
            say(f"Removed {name}.")
        except Stop as problem:
            left.append(name)
            say(f"Left {name} alone: {problem}")
    if left:
        raise Stop(f"Not everything was removed: {', '.join(left)}")
    say("Done." if folders else "Nothing to remove.")


def cargo(kind, target, *rest, env=None):
    return subprocess.run(["cargo", kind, "--locked", *target, *rest], cwd=ROOT, env=env,
                          stdout=subprocess.PIPE if env else None,
                          stderr=subprocess.STDOUT if env else None)


def build(targets):
    for kind, target in targets:
        if cargo(kind, target, *(["--no-run"] if kind == "test" else [])).returncode:
            raise Stop("The build failed")


def tests(distribution, octos):
    """Runs every test on its own, also after a failure. Returns [(name, passed)]."""
    env = dict(
        os.environ,
        ARCNIX_TEST_OCTOS_PACKAGE=str(octos),
        ARCNIX_TEST_WSL_DISTRIBUTION=distribution.name,
        ARCNIX_TEST_WSL_RUN=distribution.run,
        ARCNIX_TEST_WSL_PORT=str(distribution.port),
        ARCNIX_TEST_WSL_PASSWORD=distribution.password,
        ARCNIX_TEST_WSL_INSTALLATION=str(distribution.folder / "installation"),
    )
    results = []

    def run(target, name, label=None, **more):
        done = cargo("test", target, "--", "--ignored", "--exact", name, "--nocapture", env=dict(env, **more))
        text = done.stdout.decode("utf-8", "replace")
        # A name that matches nothing also succeeds.
        passed = done.returncode == 0 and "test result: ok. 1 passed" in text
        label = label or name.rsplit("::", 1)[-1]
        results.append((label, passed))
        say(f"{'PASS' if passed else 'FAIL'}  {label}")
        if not passed:
            say(text[-6000:])

    distribution.setup("root")
    run(CORE, ROOT_TEST)
    distribution.setup(ACCOUNT)
    run(CORE, INSTALLATION_TEST, "the installation's id is kept", ARCNIX_TEST_WSL_PHASE="original")
    for name in READ_TESTS:
        run(CORE, name)
    run(PANEL, PANEL_TEST)
    distribution.export()
    distribution.reinstall()
    run(CORE, INSTALLATION_TEST, ARCNIX_TEST_WSL_PHASE="reinstalled")
    return results


def reply(message):
    """What the scripted provider does for a message by hand: a tool and its arguments, or None."""
    lines = [line.strip() for line in message.splitlines() if line.strip()]
    for line in reversed(lines):
        word, _, rest = line.partition(" ")
        rest = rest.strip()
        call = {
            "disks": ("arcnix.server.disks", {}),
            "processes": ("arcnix.server.processes", {}),
            "logs": ("arcnix.server.logs", {"lines": 20}),
            "read": ("arcnix.files.read", {"path": rest}),
            "list": ("arcnix.files.list", {"path": rest}),
            "terminal": ("arcnix.terminal.read", {"tab": rest or "1", "lines": 20}),
            "suggest": ("arcnix.command.draft", {"command": "uptime", "reason": "To see the load."}),
        }.get(word.lower())
        if call and (rest or word.lower() not in ("read", "list")):
            return call
    return None


def text_of(content):
    if isinstance(content, list):
        return "\n".join(part.get("text", "") for part in content if isinstance(part, dict))
    return content or ""


class Provider(http.server.BaseHTTPRequestHandler):
    """An OpenAI-compatible provider that calls the tool a message names. It keeps nothing."""

    def log_message(self, *_):
        pass

    def answer(self, kind, body):
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        models = {"object": "list", "data": [{"id": "deepseek-chat", "object": "model"}]}
        self.answer("application/json", json.dumps(models).encode())

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers.get("content-length", 0))) or b"{}")
        messages = request.get("messages") or [{}]
        last = messages[-1]
        plain = lambda name: re.sub("[^a-z0-9]", "", name.lower())
        offered = [tool["function"]["name"] for tool in request.get("tools") or []]
        delta, finish = {"role": "assistant"}, "stop"
        if last.get("role") == "tool":
            delta["content"] = "The tool answered:\n\n" + text_of(last.get("content"))[:1500]
        else:
            call = reply(text_of(last.get("content")))
            name = call and next((n for n in offered if plain(n).endswith(plain(call[0]))), None)
            if name:
                finish = "tool_calls"
                delta["tool_calls"] = [{"index": 0, "id": f"call_{secrets.token_hex(6)}", "type": "function",
                                        "function": {"name": name, "arguments": json.dumps(call[1])}}]
            else:
                delta["content"] = ("Write one of: disks, processes, logs, read PATH, list PATH, "
                                    "terminal TAB, suggest.")
        base = {"id": "by-hand", "model": request.get("model", "deepseek-chat")}
        usage = {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
        if not request.get("stream"):
            choice = {"index": 0, "message": delta, "finish_reason": finish}
            body = dict(base, object="chat.completion", choices=[choice], usage=usage)
            return self.answer("application/json", json.dumps(body).encode())
        chunk = dict(base, object="chat.completion.chunk")
        events = [
            dict(chunk, choices=[{"index": 0, "delta": delta, "finish_reason": None}]),
            dict(chunk, choices=[{"index": 0, "delta": {}, "finish_reason": finish}]),
            dict(chunk, choices=[], usage=usage),
        ]
        body = "".join(f"data: {json.dumps(event)}\n\n" for event in events) + "data: [DONE]\n\n"
        self.answer("text/event-stream", body.encode())


def configuration(distribution):
    """A configuration of its own with the distribution saved twice, and no key in it."""
    direct = {
        "id": "wsl-direct", "name": "Direct", "group_id": None, "host": f"{distribution.name}.wsl.localhost",
        "port": 22, "username": ACCOUNT, "auth": "Password", "private_key": None,
        "initial_remote_path": "/", "wsl_distribution": distribution.name, "wsl_use_ssh": False,
    }
    ssh = dict(direct, id="wsl-ssh", name="Over SSH", port=distribution.port, wsl_use_ssh=True)
    return {"version": 1, "config": {"groups": [], "servers": [direct, ssh], "trusted_hosts": [],
                                     "local_directory": None}}


def manual(distribution, octos):
    distribution.setup(ACCOUNT)
    distribution.sh(SAMPLES, user=ACCOUNT)
    distribution.export()
    config = distribution.folder / "app" / "config.json"
    config.parent.mkdir(parents=True)
    config.write_text(json.dumps(configuration(distribution), indent=2), encoding="utf-8")
    provider = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider)
    threading.Thread(target=provider.serve_forever, daemon=True).start()
    launcher = str(Path(os.environ["SystemRoot"]) / "System32" / "wsl.exe")

    def ssh_server():
        script = "mkdir -p /run/sshd && exec /usr/sbin/sshd -D -f /etc/arcnix-acceptance/sshd_config"
        return subprocess.Popen(
            [launcher, "--distribution", distribution.name, "--user", "root", "--cd", "/", "--exec",
             "/bin/sh", "-c", script], creationflags=NO_WINDOW, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    env = dict(
        os.environ,
        ARCNIX_KEYCHAIN_SCOPE=distribution.name,
        ARCNIX_OCTOS_PACKAGE=str(octos),
        ARCNIX_TEST_PROVIDER_BASE_URL=f"http://127.0.0.1:{provider.server_port}/v1",
    )
    app = subprocess.Popen(["cargo", "run", "--locked", *APP, "--", "--config", str(config)], cwd=ROOT, env=env)
    held = [ssh_server()]
    say(f"""
Follow "Copilot in WSL: checks by hand" in docs/en/validation.md.

  Distribution   {distribution.name}
  Account        {ACCOUNT}
  SSH password   {distribution.password}
  API key        fake-key (made up; the provider is this script)
  Files          /home/{ACCOUNT}/docs and /home/{ACCOUNT}/.aws/credentials

Type here:  stop       stops the distribution
            start      starts its SSH server again
            running    lists the distributions that run
            reinstall  removes the distribution and installs it again under its name
            quit       closes Arcnix and removes everything
""")
    try:
        while True:
            command = input("> ").strip().lower()
            if command == "stop":
                distribution.stop()
                say("Stopped.")
            elif command == "start":
                held.append(ssh_server())
                say("Started.")
            elif command == "running":
                say(wsl("--list", "--running", "--quiet", check=False) or "None runs.")
            elif command == "reinstall":
                distribution.reinstall()
                held.append(ssh_server())
                say("Installed again.")
            elif command == "quit":
                return
    except EOFError:
        return
    finally:
        # Only what was started here: Arcnix, below cargo, and the SSH servers' launchers.
        subprocess.run(["taskkill", "/PID", str(app.pid), "/T", "/F"], stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, check=False)
        for process in held:
            process.kill()
        provider.shutdown()


def report(octos, results):
    commit = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, stdout=subprocess.PIPE, check=False)
    changed = subprocess.run(["git", "status", "--porcelain"], cwd=ROOT, stdout=subprocess.PIPE, check=False)
    lines = [
        f"Copilot in WSL, {datetime.datetime.now().astimezone().isoformat(timespec='seconds')}",
        f"Arcnix commit: {commit.stdout.decode().strip()}{' with local changes' if changed.stdout else ''}",
        f"Windows: {platform.version()} {platform.machine()}",
        f"Octos package SHA-256: {digest(octos)}",
        f"Ubuntu image SHA-256: {IMAGE_SHA256}",
        wsl("--version", check=False),
        "",
        *[f"{'PASS' if passed else 'FAIL'}  {name}" for name, passed in results],
    ]
    path = WORK / f"report-{datetime.datetime.now():%Y%m%d-%H%M%S}.txt"
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--octos", type=Path, default=os.environ.get("ARCNIX_OCTOS_PACKAGE"),
                        help="the Windows package of the pinned Octos (or ARCNIX_OCTOS_PACKAGE)")
    parser.add_argument("--manual", action="store_true", help="opens Arcnix for the checks by hand")
    parser.add_argument("--clean", action="store_true", help="removes what a run that was cut off left")
    args = parser.parse_args()
    if sys.platform != "win32" or platform.machine().upper() != "AMD64":
        raise Stop("This runs on Windows x64 only.")
    if args.clean:
        return clean()
    if not args.octos or not Path(args.octos).is_file():
        raise Stop("Name the Octos package for Windows with --octos.")
    octos = Path(args.octos).resolve()
    WORK.mkdir(parents=True, exist_ok=True)
    source = image()
    # Before anything is installed: a build that fails leaves nothing behind.
    build([("build", APP)] if args.manual else [("test", CORE), ("test", PANEL)])
    distribution = Distribution()
    say(f"Installing {distribution.name} ...")
    results = []
    try:
        distribution.install(source)
        if args.manual:
            manual(distribution, octos)
        else:
            results = tests(distribution, octos)
    finally:
        gone = removed(distribution)
    if args.manual:
        return 0 if gone else 1
    results.append(("the distribution is removed", gone))
    say(f"\nReport: {report(octos, results)}")
    failed = [name for name, passed in results if not passed]
    say("All passed." if not failed else f"{len(failed)} of {len(results)} failed.")
    return 1 if failed else 0


if __name__ == "__main__":
    # A console that cannot show a character shows another instead.
    sys.stdout.reconfigure(errors="replace")
    try:
        sys.exit(main())
    except Stop as problem:
        sys.exit(f"error: {problem}")
    except KeyboardInterrupt:
        sys.exit("Stopped.")
