"""Build matrix, build features and release filenames shared by the packaging and publication jobs."""
import argparse
import json
from typing import NamedTuple


class Target(NamedTuple):
    platform: str
    runner: str
    target: str
    kinds: tuple[str, ...]
    features: tuple[str, ...] = ()

    def filename(self, tag, kind):
        if kind not in self.kinds:
            raise ValueError(f"{self.platform} does not produce {kind}")
        return f"arcnix-{tag}-{self.platform}{SUFFIXES[kind]}"

    def cargo_features(self):
        """For cargo's --features, also from the workspace root. Empty when there are none."""
        return ",".join(f"arcnix/{feature}" for feature in self.features)


# The read-only copilot: chat, reads that ask before anything private is sent, and the provider's key
# kept in Arcnix. Nothing here lets it change a server or this Mac. This is the only place that turns
# a feature on in a release; test_release_targets.py holds it to this.
COPILOT = ("copilot-key-relay", "copilot-local", "copilot-preview")
SUFFIXES = {"installer": "-setup.exe", "portable": ".zip", "disk-image": ".dmg", "tarball": ".tar.gz"}
TARGETS = (
    Target("windows-amd64", "windows-2025", "x86_64-pc-windows-msvc", ("installer", "portable")),
    Target("macos-arm64", "macos-15", "aarch64-apple-darwin", ("disk-image",), COPILOT),
    Target("macos-amd64", "macos-15-intel", "x86_64-apple-darwin", ("disk-image",)),
    Target("linux-amd64", "ubuntu-24.04", "x86_64-unknown-linux-gnu", ("tarball",)),
    Target("linux-arm64", "ubuntu-24.04-arm", "aarch64-unknown-linux-gnu", ("tarball",)),
)
BY_TRIPLE = {row.target: row for row in TARGETS}


def matrix():
    if len(BY_TRIPLE) != len(TARGETS) or len({row.platform for row in TARGETS}) != len(TARGETS):
        raise ValueError("Duplicate build target or platform")
    return {"include": [dict(platform=row.platform, target=row.target, runner=row.runner,
                             features=row.cargo_features()) for row in TARGETS]}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--features", metavar="PLATFORM", choices=[row.platform for row in TARGETS] + list(BY_TRIPLE),
                        help="print the cargo features of one platform's release, not the matrix")
    platform = parser.parse_args().features
    if platform:
        print(next(row for row in TARGETS if platform in (row.platform, row.target)).cargo_features())
    else:
        print(json.dumps(matrix(), separators=(",", ":")))
