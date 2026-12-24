"""A disposable Ubuntu VM with real sshd and sudo, for the copilot's command tests and for trying them.

Run: python tools/copilot_command_vm.py up --ready artifacts/command-vm.json
     python tools/copilot_command_vm.py samples
     python tools/copilot_command_vm.py down --ready artifacts/command-vm.json

Needs Multipass (https://multipass.run). It uses one VM of a fixed name, and only one it made itself:
a VM without its mark is never changed or deleted. Every password is random, made on each `up`, and
written only to the ready file, which only your account can read. Commands really run in the VM, some
as root. It holds nothing but these accounts:

  deploy    sudo with its password
  free      sudo without a password
  denied    no sudo
  noterm    sudo only from a terminal (requiretty), which the copilot never has
  root      signs in directly
  ops       has user id 0 under a name that does not say so
  opaque    an ordinary account on which the server does not tell its user id

`up` and `samples` put the files to try edits on in /srv/arcnix-try as they were:

  own.conf      deploy's own
  shared.conf   deploy's own, open to all by its mode, but its access control list keeps "denied" out
  root.conf     root's, which others can only read
  linked.conf   deploy's own, with a hard link beside it
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import secrets
import subprocess
import sys

NAME = "arcnix-m2b-commands"
MARK = "/etc/arcnix-disposable"
ACCOUNTS = ("deploy", "free", "denied", "noterm", "root", "ops", "opaque")
SETUP = r"""set -eu
[ "$(id -u)" = 0 ]
umask 077
while IFS=: read -r name password; do
  case "$name" in
    root) ;;
    ops) id ops >/dev/null 2>&1 || useradd --non-unique --uid 0 --gid 0 --create-home --shell /bin/bash ops ;;
    *) id "$name" >/dev/null 2>&1 || useradd --create-home --shell /bin/bash "$name" ;;
  esac
  printf '%s:%s\n' "$name" "$password" | chpasswd
done
cat > /etc/sudoers.d/90-arcnix-test <<'S'
deploy ALL=(ALL:ALL) ALL
free ALL=(ALL:ALL) NOPASSWD: ALL
noterm ALL=(ALL:ALL) NOPASSWD: ALL
Defaults:noterm requiretty
S
chmod 440 /etc/sudoers.d/90-arcnix-test
visudo -cq
printf 'PasswordAuthentication yes\nPermitRootLogin yes\nMaxStartups 100\n' > /etc/ssh/sshd_config.d/10-arcnix-test.conf
cat > /usr/local/bin/arcnix-opaque <<'S'
#!/bin/sh
case "$SSH_ORIGINAL_COMMAND" in
  *arcnix-euid*) exit 1 ;;
  "") exec /bin/bash -l ;;
esac
exec /bin/bash -c "$SSH_ORIGINAL_COMMAND"
S
chmod 755 /usr/local/bin/arcnix-opaque
printf 'Match User opaque\n  ForceCommand /usr/local/bin/arcnix-opaque\nMatch all\n' > /etc/ssh/sshd_config.d/20-arcnix-opaque.conf
sshd -t
systemctl restart ssh
"""

SAMPLES = r"""set -eu
[ "$(id -u)" = 0 ]
umask 022
mkdir -p /srv/arcnix-try
cd /srv/arcnix-try
rm -rf ./* ./.arcnix-*
for name in own shared root linked; do
  printf '# %s\nport = 80\nname = example\n' "$name" > "$name.conf"
done
ln linked.conf linked-too.conf
chown -h deploy:deploy . own.conf shared.conf linked.conf
python3 - <<'S'
import os, pwd, struct
entry = lambda tag, rights, who=0xffffffff: struct.pack("<HHI", tag, rights, who)
denied = pwd.getpwnam("denied").pw_uid
os.setxattr("shared.conf", "system.posix_acl_access", struct.pack("<I", 2)
            + entry(1, 6) + entry(2, 0, denied) + entry(4, 4) + entry(16, 4) + entry(32, 4))
S
"""


def multipass(*args, **kwargs):
    return subprocess.run(["multipass", *args], text=True, **kwargs)


def exists():
    return multipass("info", NAME, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0


def ours():
    return multipass("exec", NAME, "--", "test", "-e", MARK).returncode == 0


def samples():
    if not exists() or not ours():
        sys.exit(f"There is no VM {NAME} of this script. Run it with `up` first.")
    multipass("exec", NAME, "--", "sudo", "bash", "-c", SAMPLES, stdin=subprocess.DEVNULL, check=True)


def up(ready):
    if not exists():
        multipass("launch", "24.04", "--name", NAME, "--cpus", "2", "--memory", "1G", "--disk", "5G", check=True)
        multipass("exec", NAME, "--", "sudo", "touch", MARK, check=True)
    elif not ours():
        sys.exit(f"The VM {NAME} was not made by this script. Nothing was changed.")
    passwords = {name: secrets.token_hex(12) for name in ACCOUNTS}
    # Through standard input: no password is in an argument.
    lines = "".join(f"{name}:{password}\n" for name, password in passwords.items())
    multipass("exec", NAME, "--", "sudo", "bash", "-c", SETUP, input=lines, check=True)
    samples()
    info = json.loads(multipass("info", NAME, "--format", "json", check=True, stdout=subprocess.PIPE).stdout)
    address = info["info"][NAME]["ipv4"][0]
    ready.parent.mkdir(parents=True, exist_ok=True)
    staged = ready.with_suffix(".tmp")
    with os.fdopen(os.open(staged, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as output:
        json.dump({"address": f"{address}:22", "accounts": passwords}, output, indent=2)
    staged.replace(ready)
    print(f"{NAME} is ready at {address}. The accounts and passwords are in {ready}.")


def down(ready):
    if exists():
        if not ours():
            sys.exit(f"The VM {NAME} was not made by this script. Nothing was deleted.")
        multipass("delete", "--purge", NAME, check=True)
    ready.unlink(missing_ok=True)
    print(f"{NAME} is gone.")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", choices=("up", "samples", "down"))
    parser.add_argument("--ready", type=Path, default=Path("artifacts/command-vm.json"))
    args = parser.parse_args()
    if args.action == "samples":
        samples()
    else:
        (up if args.action == "up" else down)(args.ready.resolve())


if __name__ == "__main__":
    main()
