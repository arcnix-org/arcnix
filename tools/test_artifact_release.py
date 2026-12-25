"""Exercise native packaging contracts without running a real installer."""
from pathlib import Path
import io
import json
import tarfile
import tempfile
import unittest
from unittest.mock import patch

from package_release import package
from publish_release import packages
from release_artifacts import dist, smoke
from release_targets import BY_TRIPLE


class ArtifactTests(unittest.TestCase):
    tag = "v1.2.3"

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name)

    @patch("publish_release.gh")
    def test_dist_only_writes_complete_local_manifest(self, gh):
        commit = "a" * 40
        manifest = self.directory / "release-manifest.json"
        with self.assertRaisesRegex(SystemExit, "Missing packages"):
            dist(self.tag, commit, self.directory)
        self.assertFalse(manifest.exists())
        for name in packages(self.tag):
            (self.directory / name).write_bytes(name.encode())
        dist(self.tag, commit, self.directory)
        self.assertEqual(json.loads(manifest.read_bytes())["commit"], commit)
        self.assertEqual(len((self.directory / "SHA256SUMS").read_text().splitlines()), 7)
        gh.assert_not_called()

    @patch("package_release.check_features")
    def test_linux_packager_and_smoke_agree(self, check_features):
        binary = self.directory / "arcnix"
        binary.write_bytes(b"fixture")
        for row in BY_TRIPLE.values():
            if "tarball" in row.kinds:
                package(binary, row.target, self.tag, self.directory, "1.2.3")
                check_features.assert_called_with(binary, row)
                smoke(row, self.tag, self.directory)

    def test_linux_rejects_non_executable(self):
        row = BY_TRIPLE["x86_64-unknown-linux-gnu"]
        path = self.directory / row.filename(self.tag, "tarball")
        with tarfile.open(path, "w:gz") as stream:
            entry = tarfile.TarInfo(f"arcnix-{self.tag}-{row.platform}/arcnix")
            entry.size = 1
            entry.mode = 0o644
            stream.addfile(entry, io.BytesIO(b"x"))
        with self.assertRaisesRegex(SystemExit, "executable"):
            smoke(row, self.tag, self.directory)

    @patch("release_artifacts.subprocess.run")
    def test_windows_checks_both_files_before_installing_and_both_scopes(self, run):
        row = BY_TRIPLE["x86_64-pc-windows-msvc"]
        (self.directory / row.filename(self.tag, "installer")).write_bytes(b"setup")
        with self.assertRaisesRegex(SystemExit, "Missing"):
            smoke(row, self.tag, self.directory)
        run.assert_not_called()
        (self.directory / row.filename(self.tag, "portable")).write_bytes(b"zip")
        smoke(row, self.tag, self.directory)
        self.assertEqual([c.args[0][-1] for c in run.call_args_list], ["CurrentUser", "AllUsers"])

    @patch("release_artifacts.subprocess.run")
    def test_mac_uses_matching_image(self, run):
        for row in BY_TRIPLE.values():
            if "disk-image" in row.kinds:
                image = self.directory / row.filename(self.tag, "disk-image")
                image.write_bytes(b"dmg")
                smoke(row, self.tag, self.directory)
                run.assert_called_with(["bash", "tools/macos_dmg_smoke.sh", str(image), self.tag], check=True)
