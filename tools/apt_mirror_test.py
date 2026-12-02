"""Exercise Software Update source changes on Linux using temporary APT files."""
import importlib.util
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

helper = Path(__file__).resolve().parents[1] / "crates/arcnix-core/src/software/apt_mirror.py"
spec = importlib.util.spec_from_file_location("apt_mirror", helper)
mirror = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mirror)


class MirrorTest(unittest.TestCase):
    def test_deb822(self):
        main = ("Types: deb\nURIs: http://ports.ubuntu.com/ubuntu-ports/\n"
                "Suites: noble noble-updates\nSigned-By: /usr/share/keyrings/ubuntu.gpg\n")
        security = main.replace("noble noble-updates", "noble-security")
        disabled = "Enabled: no\n" + main
        mixed = main.replace("noble noble-updates", "noble\n noble-security")
        config = "\n".join([main, security, disabled, mixed])
        updated, seen = mirror.rewrite(config, True, "ubuntu", "tuna")
        self.assertEqual(seen, {"http://ports.ubuntu.com/ubuntu-ports/"})
        self.assertEqual(updated, config.replace(next(iter(seen)),
                         "https://" + mirror.TUNA + "/ubuntu-ports", 1))

    def test_legacy(self):
        original = ("deb-src [signed-by=/keys/archive.gpg] http://us.archive.ubuntu.com/ubuntu "
                    "jammy main # comment\n"
                    "deb http://us.archive.ubuntu.com/ubuntu jammy-security main\n"
                    "# deb http://archive.ubuntu.com/ubuntu jammy main\n"
                    "deb https://vendor.example/ubuntu jammy main\n")
        switched, _ = mirror.rewrite(original, False, "ubuntu", "tuna")
        restored, _ = mirror.rewrite(switched, False, "ubuntu", "official")
        self.assertEqual(restored, original.replace("http://us.archive.", "https://archive.", 1))

    def test_apt_reads_candidate_as_the_only_source(self):
        # Ask the real APT parser for download URIs without fetching or installing.
        real_run = subprocess.run
        for suffix in (".list", ".sources"):
            with self.subTest(suffix=suffix), tempfile.TemporaryDirectory() as tmp:
                etc = Path(tmp)
                (etc / "sources.list.d").mkdir()
                if suffix == ".list":
                    source = etc / "sources.list"
                    source.write_text("deb http://deb.debian.org/debian trixie main\n")
                else:
                    source = etc / "sources.list.d/debian.sources"
                    source.write_text("Types: deb\nURIs: http://deb.debian.org/debian\n"
                                      "Suites: trixie\nComponents: main\n")

                def print_uris(command, **kwargs):
                    result = real_run([command[0], "--print-uris", *command[1:]],
                                      capture_output=True, text=True, **kwargs)
                    self.assertIn("https://" + mirror.TUNA + "/debian/dists/trixie/InRelease",
                                  result.stdout)

                with patch.object(subprocess, "run", side_effect=print_uris):
                    mirror.run("debian", "tuna", etc)
                self.assertIn(mirror.TUNA, source.read_text())

    def test_verification_and_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            etc = Path(tmp)
            path = etc / "sources.list"
            original = "deb http://deb.debian.org/debian trixie main\n"
            path.write_text(original)
            with patch.object(subprocess, "run", side_effect=subprocess.CalledProcessError(100, "apt-get")):
                with self.assertRaises(subprocess.CalledProcessError):
                    mirror.run("debian", "tuna", etc)
            self.assertEqual(list(etc.iterdir()), [path])
            self.assertEqual(path.read_text(), original)

            def concurrent_edit(*args, **kwargs):
                path.write_text(original + "# concurrent edit\n")

            with patch.object(subprocess, "run", side_effect=concurrent_edit):
                with self.assertRaises(ValueError):
                    mirror.run("debian", "tuna", etc)
            self.assertIn("# concurrent edit", path.read_text())
            with patch.object(subprocess, "run") as apt:
                mirror.run("debian", "tuna", etc)
                mirror.run("debian", "tuna", etc)
                apt.assert_called_once()
            self.assertIn(mirror.TUNA, path.read_text())
            self.assertIn("# concurrent edit", path.read_text())


if __name__ == "__main__":
    unittest.main()
