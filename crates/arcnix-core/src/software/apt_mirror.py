"""Inspect or switch the main Debian/Ubuntu archive in a standard source file."""
import fcntl
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile

TUNA = "mirrors.tuna.tsinghua.edu.cn"
ARCHIVES = {
    "debian": ("deb.debian.org/debian",),
    "ubuntu": ("archive.ubuntu.com/ubuntu", "ports.ubuntu.com/ubuntu-ports"),
}


def rewrite(data, deb822, distro, choice):
    seen = set()

    def change(uri):
        match = re.fullmatch(r"https?://([^?#\s]+?)/?", uri)
        if not match:
            return uri
        location = match[1]
        for archive in ARCHIVES[distro]:
            path = archive.split("/", 1)[1]
            mirror = TUNA + "/" + path
            if (location in (archive, mirror) or
                    (archive == "archive.ubuntu.com/ubuntu" and
                     re.fullmatch(r"[a-z]{2}\.archive\.ubuntu\.com/ubuntu", location))):
                seen.add(uri)
                return uri if choice == "inspect" else "https://" + (
                    archive if choice == "official" else mirror)
        return uri

    if deb822:
        blocks = re.split(r"(\n[ \t]*\n)", data)
        for i in range(0, len(blocks), 2):
            block = blocks[i]
            # Leave disabled, mixed-security, and multiline fields intact.
            if re.search(r"^(?:Enabled:\s*no\b|Suites:[^\n]*-security\b)", block, re.I | re.M):
                continue
            if re.search(r"^(?:URIs|Suites):[^\n]*\n[ \t]", block, re.I | re.M):
                continue
            blocks[i] = re.sub(r"^(URIs:[ \t]+)(\S+)([ \t]*)$", lambda m:
                               m[1] + change(m[2]) + m[3], block, flags=re.I | re.M)
        return "".join(blocks), seen

    def line(m):
        return m[0] if m[3].strip().endswith("-security") else m[1] + change(m[2]) + m[3]

    return re.sub(r"^([ \t]*deb(?:-src)?[ \t]+(?:\[[^\]\n]*\][ \t]+)?)(\S+)([ \t]+\S+)",
                  line, data, flags=re.M), seen


def run(distro, choice, etc=Path("/etc/apt")):
    if distro not in ARCHIVES or choice not in ("inspect", "official", "tuna"):
        raise ValueError("Unsupported archive or mirror")
    with_dir = os.open(etc, os.O_RDONLY | os.O_DIRECTORY)
    try:
        if choice != "inspect":
            fcntl.flock(with_dir, fcntl.LOCK_EX)
        found = []
        for path in (etc / "sources.list", etc / "sources.list.d" / (distro + ".sources")):
            if path.is_symlink() or not path.is_file() or path.stat().st_size > 262144:
                continue
            original = path.read_bytes()
            changed, seen = rewrite(original.decode(), path.suffix == ".sources", distro, choice)
            if seen:
                found.append((path, original, changed.encode(), sorted(seen)))
        if choice == "inspect":
            print(json.dumps(found[0][3] if len(found) == 1 else []))
            return
        if len(found) != 1:
            raise ValueError("Expected one standard file containing a recognized main archive")
        path, original, changed, _ = found[0]
        if changed == original:
            print("The selected mirror is already configured.")
            return
        metadata = path.stat()
        # APT infers the parser from the suffix. Verify signed metadata using
        # this candidate before atomically installing it on the server.
        with tempfile.NamedTemporaryFile(dir=path.parent, prefix=".arcnix-",
                                         suffix=path.suffix, delete=False) as candidate:
            name = candidate.name
        try:
            with open(name, "wb") as output:
                output.write(changed)
                os.fchown(output.fileno(), metadata.st_uid, metadata.st_gid)
                os.fchmod(output.fileno(), stat.S_IMODE(metadata.st_mode))
            print("Refreshing package indexes from the selected archive…", flush=True)
            subprocess.run(["apt-get", "-o", "APT::Update::Error-Mode=any", "-o", "APT::Status-Fd=1",
                            "-o", "Dir::Etc::sourcelist=" + name,
                            "-o", "Dir::Etc::sourceparts=-", "-o", "APT::Get::List-Cleanup=0",
                            "update"], check=True)
            if path.is_symlink() or path.read_bytes() != original:
                raise ValueError("Source configuration changed during verification. Refresh and retry.")
            os.replace(name, path)
            print("Mirror saved:", path)
        finally:
            if os.path.exists(name):
                os.unlink(name)
    finally:
        os.close(with_dir)


if __name__ == "__main__":
    run(*sys.argv[1:])
