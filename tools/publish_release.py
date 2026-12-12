"""Stage all Arcnix packages in a draft and verify their digests before publishing."""
import hashlib
import json
import os
from pathlib import Path
import subprocess


def gh(*args):
    return subprocess.check_output(["gh", *args], text=True)


def packages(tag):
    return {
        f"arcnix-{tag}-windows-amd64-setup.exe": f"Windows x64 installer ({tag})",
        f"arcnix-{tag}-windows-amd64.zip": f"Windows x64 portable ZIP ({tag})",
        f"arcnix-{tag}-macos-arm64.dmg": f"macOS Apple Silicon disk image ({tag})",
        f"arcnix-{tag}-macos-amd64.dmg": f"macOS Intel disk image ({tag})",
        f"arcnix-{tag}-linux-amd64.tar.gz": "",
        f"arcnix-{tag}-linux-arm64.tar.gz": "",
    }


def fingerprint(path):
    size = path.stat().st_size
    if not size:
        raise SystemExit(f"Empty release asset: {path.name}")
    with path.open("rb") as stream:
        return size, hashlib.file_digest(stream, "sha256").hexdigest()


def find_release(repo, tag):
    # The public tag endpoint can miss drafts. Fail on lookup errors.
    pages = json.loads(gh("api", "--paginate", "--slurp", f"repos/{repo}/releases?per_page=100"))
    matches = [r for page in pages for r in page if r["tag_name"] == tag]
    if len(matches) > 1:
        raise SystemExit(f"Ambiguous releases for {tag}")
    return matches[0] if matches else None


def missing_assets(release, tag, expected):
    if release["tag_name"] != tag or release["prerelease"] != ("-" in tag):
        raise SystemExit(f"Unexpected release tag or prerelease flag for {tag}")
    missing = set(expected)
    for asset in release["assets"]:
        name = asset["name"]
        if name not in missing:
            raise SystemExit(f"Unexpected or duplicate asset for {tag}: {name}")
        missing.remove(name)
        size, digest = expected[name]
        if (asset.get("state") != "uploaded" or asset.get("size") != size
                or asset.get("digest") != f"sha256:{digest}"):
            raise SystemExit(f"Refusing to replace {name}. Inspect the draft or publish a new version.")
    return missing


def publish(repo, tag, directory):
    labels = packages(tag)
    expected = {name: fingerprint(directory / name) for name in labels}
    sums = directory / "SHA256SUMS"
    sums.write_bytes("".join(f"{digest}  {name}\n" for name, (_, digest) in expected.items()).encode())
    expected[sums.name] = fingerprint(sums)
    labels[sums.name] = ""

    release = find_release(repo, tag)
    if release is None:
        flags = ["--prerelease"] if "-" in tag else []
        gh("release", "create", tag, "--repo", repo, "--draft", "--verify-tag",
           "--title", f"Arcnix {tag}", "--generate-notes", *flags)
        release = find_release(repo, tag)
        if release is None:
            raise SystemExit(f"Cannot locate the new draft for {tag}")

    missing = missing_assets(release, tag, expected)
    if not release["draft"]:
        if missing:
            raise SystemExit(f"Published release {tag} is incomplete. Publish a new version.")
        print(f"Published release {tag} already matches all local assets.")
        return

    endpoint = f"repos/{repo}/releases/{release['id']}"
    if missing:
        uploads = [str(directory / name) + (f"#{label}" if label else "")
                   for name, label in labels.items() if name in missing]
        gh("release", "upload", tag, "--repo", repo, *uploads)
    staged = json.loads(gh("api", endpoint))
    if not staged["draft"] or missing_assets(staged, tag, expected):
        raise SystemExit(f"Draft {tag} changed or is incomplete. Aborting publication.")
    published = json.loads(gh("api", "--method", "PATCH", endpoint, "-F", "draft=false"))
    if published["draft"] or missing_assets(published, tag, expected):
        raise SystemExit(f"Cannot verify published release {tag}")
    print(f"Published and verified {tag}.")


if __name__ == "__main__":
    publish(os.environ["GH_REPO"], os.environ["GITHUB_REF_NAME"], Path("dist"))
