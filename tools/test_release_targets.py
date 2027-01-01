"""Which features a release is built with, and that nothing but release_targets.py decides it."""
from pathlib import Path
import subprocess
import sys
import tomllib
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import package_release
import release_targets

ROOT = Path(__file__).resolve().parents[1]
READ_ONLY = {"copilot-preview", "copilot-local", "copilot-key-relay"}
CHANGES = {"copilot-tasks", "copilot-commands", "copilot-edits", "copilot-local-commands", "octoscode", "native-desktop"}


class ReleaseFeatures(unittest.TestCase):
    def test_only_apple_silicon_has_the_copilot_and_only_read_only(self):
        for row in release_targets.TARGETS:
            with self.subTest(row.platform):
                expected = READ_ONLY if row.target == "aarch64-apple-darwin" else set()
                self.assertEqual(set(row.features), expected)

    def test_every_feature_is_known_and_none_that_changes_something_ships(self):
        # A new feature has to be put on one side here before CI passes.
        manifest = tomllib.loads((ROOT / "crates/arcnix/Cargo.toml").read_text(encoding="utf-8"))
        self.assertEqual(set(manifest["features"]), READ_ONLY | CHANGES)
        shipped = {feature for row in release_targets.TARGETS for feature in row.features}
        self.assertFalse(shipped & CHANGES)

    def test_the_matrix_carries_them(self):
        matrix = {row["platform"]: row["features"] for row in release_targets.matrix()["include"]}
        self.assertEqual(matrix.pop("macos-arm64"),
                         "arcnix/copilot-key-relay,arcnix/copilot-local,arcnix/copilot-preview")
        self.assertEqual(set(matrix.values()), {""})

    def test_the_command_line_agrees(self):
        script = str(ROOT / "tools/release_targets.py")
        ask = lambda *args: subprocess.check_output([sys.executable, script, *args], text=True).strip()
        self.assertEqual(ask("--features", "macos-arm64"),
                         "arcnix/copilot-key-relay,arcnix/copilot-local,arcnix/copilot-preview")
        self.assertEqual(ask("--features", "linux-amd64"), "")
        for row in release_targets.TARGETS:
            self.assertEqual(ask("--features", row.target), row.cargo_features())
        self.assertTrue(ask().startswith('{"include":['))

    def test_no_workflow_names_a_feature_itself(self):
        scripts = [ROOT / "tools/copilot_release_check.sh", *(ROOT / ".github").rglob("*.yml")]
        self.assertGreater(len(scripts), 3)
        for path in scripts:
            text = path.read_text(encoding="utf-8")
            for feature in READ_ONLY | CHANGES | {"--all-features"}:
                with self.subTest(path=path.name, feature=feature):
                    self.assertNotIn(feature, text)

    def test_a_release_is_tested_and_built_with_the_matrix_features(self):
        text = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        self.assertIn("run: cargo xtask release-test --target ${{ matrix.target }}\n", text)
        self.assertIn('run: cargo xtask package --target "${{ matrix.target }}" --tag "$GITHUB_REF_NAME"\n', text)
        self.assertNotRegex(text, r"run: cargo (test|build) ")


class Packager(unittest.TestCase):
    def check(self, platform, *built):
        row = next(row for row in release_targets.TARGETS if row.platform == platform)
        answer = subprocess.CompletedProcess([], 0, stdout="".join(f"{name}\n" for name in built))
        with mock.patch.object(package_release.subprocess, "run", return_value=answer):
            package_release.check_features(Path("arcnix"), row)

    def test_a_build_with_other_features_is_not_packaged(self):
        released = sorted(READ_ONLY)
        self.check("macos-arm64", *released)
        self.check("macos-amd64")
        self.check("windows-amd64")
        for platform, built in [
            ("macos-arm64", []), ("macos-arm64", released[1:]),
            ("macos-arm64", sorted([*released, "copilot-commands"])),
            ("macos-arm64", [*released, "test-support"]),
            ("macos-arm64", sorted([*released, "octoscode"])),
            ("macos-amd64", released), ("windows-amd64", ["copilot-preview"]),
        ]:
            with self.subTest(platform=platform, built=built), self.assertRaises(SystemExit):
                self.check(platform, *built)

    def test_every_package_is_checked(self):
        with mock.patch.object(package_release, "check_features", side_effect=SystemExit("no")) as check:
            for row in release_targets.TARGETS:
                with self.assertRaises(SystemExit):
                    package_release.package(Path("arcnix"), row.target, "v1.2.3", ROOT / "dist", "1.2.3")
        self.assertEqual(check.call_count, len(release_targets.TARGETS))


if __name__ == "__main__":
    unittest.main()
