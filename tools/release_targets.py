"""Build matrix and release filenames shared by the packaging and publication jobs."""
import json
from typing import NamedTuple


class Target(NamedTuple):
    platform: str
    runner: str
    target: str
    kinds: tuple[str, ...]

    def filename(self, tag, kind):
        if kind not in self.kinds:
            raise ValueError(f"{self.platform} does not produce {kind}")
        return f"arcnix-{tag}-{self.platform}{SUFFIXES[kind]}"


SUFFIXES = {"installer": "-setup.exe", "portable": ".zip", "disk-image": ".dmg", "tarball": ".tar.gz"}
TARGETS = (
    Target("windows-amd64", "windows-2025", "x86_64-pc-windows-msvc", ("installer", "portable")),
    Target("macos-arm64", "macos-15", "aarch64-apple-darwin", ("disk-image",)),
    Target("macos-amd64", "macos-15-intel", "x86_64-apple-darwin", ("disk-image",)),
    Target("linux-amd64", "ubuntu-24.04", "x86_64-unknown-linux-gnu", ("tarball",)),
    Target("linux-arm64", "ubuntu-24.04-arm", "aarch64-unknown-linux-gnu", ("tarball",)),
)
BY_TRIPLE = {row.target: row for row in TARGETS}


def matrix():
    if len(BY_TRIPLE) != len(TARGETS) or len({row.platform for row in TARGETS}) != len(TARGETS):
        raise ValueError("Duplicate build target or platform")
    return {"include": [dict(platform=row.platform, target=row.target, runner=row.runner) for row in TARGETS]}


if __name__ == "__main__":
    print(json.dumps(matrix(), separators=(",", ":")))
