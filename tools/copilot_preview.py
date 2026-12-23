"""Starts a development build of Arcnix to try the copilot's commands and file edits (Octos M2b, M2c) on
the disposable VM.

Run: python tools/copilot_preview.py [--binary PATH]

It keeps the VM of tools/copilot_command_vm.py if it answers, and makes or prepares it otherwise. The
app gets a configuration and keychain entries of its own, so nothing of an installed Arcnix is read or
changed. The configuration lists the VM's accounts, never their passwords: those are printed here.
The files to try edits on are put back as they were each time.

Without --binary it builds the app with the features for both, which no release has.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
READY = ROOT / "artifacts" / "command-vm.json"
HOME = ROOT / "artifacts" / "m2b-preview"
SCOPE = "m2b-preview"
# The version of the configuration file written here: SCHEMA_VERSION in config/store.rs.
SCHEMA = 1
ACCOUNTS = {
    "deploy": "sudo with its password",
    "free": "sudo without a password",
    "denied": "no sudo",
    "noterm": "sudo only from a terminal",
    "root": "root",
    "ops": "root under another name",
    "opaque": "does not tell its user id",
}

FILES = {
    "own.conf": "deploy's own",
    "shared.conf": "deploy's own; its access control list keeps denied out",
    "root.conf": "root's; others can only read it",
    "linked.conf": "deploy's own, with a hard link, so it is not saved",
}


def answers(address):
    host, port = address.rsplit(":", 1)
    try:
        socket.create_connection((host, int(port)), timeout=3).close()
    except OSError:
        return False
    return True


def vm():
    ready = json.loads(READY.read_text()) if READY.exists() else None
    if not ready or set(ready["accounts"]) != set(ACCOUNTS) or not answers(ready["address"]):
        script = ROOT / "tools" / "copilot_command_vm.py"
        subprocess.run([sys.executable, str(script), "up", "--ready", str(READY)], check=True)
        return json.loads(READY.read_text())
    subprocess.run([sys.executable, str(ROOT / "tools" / "copilot_command_vm.py"), "samples"], check=True)
    return ready


def configure(path, address):
    """Lists the VM's accounts where they are not listed, at the address it has now."""
    host, port = address.rsplit(":", 1)
    if path.exists():
        document = json.loads(path.read_text())
    else:
        config = {"groups": [], "servers": [], "trusted_hosts": [], "local_directory": None}
        document = {"version": SCHEMA, "config": config}
        config["servers"] = [
            {
                "id": f"m2b-{name}",
                "name": f"VM {name}",
                "group_id": None,
                "username": name,
                "auth": "Password",
                "private_key": None,
                "initial_remote_path": "/",
            }
            for name in ACCOUNTS
        ]
    before = json.dumps(document)
    for server in document["config"]["servers"]:
        if server["id"].startswith("m2b-"):
            server.update(host=host, port=int(port))
    if not path.exists() or json.dumps(document) != before:
        path.write_text(json.dumps(document, indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=Path, help="an app built before, with these features")
    args = parser.parse_args()
    HOME.mkdir(parents=True, exist_ok=True)
    ready = vm()
    config = HOME / "config.json"
    configure(config, ready["address"])

    print(f"\nTest accounts at {ready['address']} (disposable VM):\n")
    for name, what in ACCOUNTS.items():
        print(f"  {name:<8} {ready['accounts'][name]:<26} {what}")
    print("\nFiles to try edits on, in /srv/arcnix-try:\n")
    for name, what in FILES.items():
        print(f"  {name:<12} {what}")
    print("\nThis window shows the app's messages. Closing it ends the app.\n", flush=True)

    env = dict(os.environ, ARCNIX_KEYCHAIN_SCOPE=SCOPE)
    # The published package, if it is here already; otherwise the app downloads the same one.
    packages = sorted((ROOT / "artifacts").glob("octos-*-macos-arm64.zip"))
    if packages and "ARCNIX_OCTOS_PACKAGE" not in env:
        env["ARCNIX_OCTOS_PACKAGE"] = str(packages[-1])
    if args.binary:
        command = [str(args.binary.resolve())]
    else:
        features = "copilot-preview,copilot-tasks,copilot-commands,copilot-edits"
        command = ["cargo", "run", "--locked", "-p", "arcnix", "--bin", "arcnix", "--features", features, "--"]
    os.chdir(ROOT)
    os.execvpe(command[0], [*command, "--config", str(config)], env)


if __name__ == "__main__":
    main()
