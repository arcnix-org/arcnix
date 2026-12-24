"""Local release checks. Never upload files or modify GitHub releases."""
import argparse
from pathlib import Path
import shutil
import subprocess
import tarfile

from publish_release import packages, release_files
from release_targets import BY_TRIPLE


def preflight(row):
    if "installer" in row.kinds and not shutil.which("ISCC.exe"):
        raise SystemExit("Windows packaging requires Inno Setup (ISCC.exe on PATH).")


def smoke(row, tag, directory):
    for kind in row.kinds:
        path = directory / row.filename(tag, kind)
        if not path.is_file() or not path.stat().st_size:
            raise SystemExit(f"Missing or empty package: {path}")
    if "installer" in row.kinds:
        for scope in ("CurrentUser", "AllUsers"):
            subprocess.run(["pwsh", "-NoProfile", "-File", "tools/windows_installer_smoke.ps1",
                            "-Tag", tag, "-Artifacts", str(directory), "-Scope", scope], check=True)
    elif "disk-image" in row.kinds:
        image = directory / row.filename(tag, "disk-image")
        subprocess.run(["bash", "tools/macos_dmg_smoke.sh", str(image), tag], check=True)
    elif "tarball" in row.kinds:
        archive = directory / row.filename(tag, "tarball")
        root = f"arcnix-{tag}-{row.platform}"
        with tarfile.open(archive, "r:gz") as stream:
            binary = stream.getmember(f"{root}/arcnix")
            if not binary.isfile() or not binary.size or not binary.mode & 0o111:
                raise SystemExit(f"Expected a non-empty executable in {archive}")
            for name in ("LICENSE", "README.md", "README.zh-CN.md"):
                if not stream.getmember(f"{root}/{name}").isfile():
                    raise SystemExit(f"Expected {name} in {archive}")
    else:
        raise SystemExit(f"No smoke check for {row.platform}")


def dist(tag, commit, directory):
    missing = [name for name in packages(tag) if not (directory / name).is_file()]
    if missing:
        raise SystemExit(f"Missing packages in {directory}: " + ", ".join(missing))
    release_files(tag, commit, directory)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="action", required=True)
    check = commands.add_parser("preflight")
    check.add_argument("target", choices=BY_TRIPLE)
    verify = commands.add_parser("smoke")
    verify.add_argument("target", choices=BY_TRIPLE)
    verify.add_argument("tag")
    prepare = commands.add_parser("dist")
    prepare.add_argument("tag")
    prepare.add_argument("commit")
    args = parser.parse_args()
    directory = Path("dist")
    if args.action == "preflight":
        preflight(BY_TRIPLE[args.target])
    elif args.action == "smoke":
        smoke(BY_TRIPLE[args.target], args.tag, directory)
    else:
        dist(args.tag, args.commit, directory)
        print("Created dist/release-manifest.json and dist/SHA256SUMS")


if __name__ == "__main__":
    main()
