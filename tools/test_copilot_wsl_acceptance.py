"""What copilot_wsl_acceptance.py may remove, and when it may say that it did. Needs no WSL."""
import contextlib
import io
import json
import os
from pathlib import Path
import sys
import tempfile
import types
import unittest
from unittest import mock
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))
import copilot_wsl_acceptance as acceptance
from copilot_wsl_acceptance import Registered, Stop

ONE = "{0f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0}"
TWO = "{1f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0}"
OTHER = Registered("{2f1e2d3c-4b5a-6978-8796-a5b4c3d2e1f0}", "Ubuntu", r"C:\Users\someone\ubuntu")


class LauncherTests(unittest.TestCase):
    @mock.patch.dict(os.environ, {"SystemRoot": "Windows"})
    @mock.patch.object(acceptance.subprocess, "run")
    def test_warnings_are_not_part_of_the_account_name(self, run):
        run.return_value = types.SimpleNamespace(returncode=0, stdout=b"tester\n", stderr=b"mount warning\n")
        with contextlib.redirect_stderr(io.StringIO()) as warnings:
            self.assertEqual(acceptance.wsl("--exec", "id", "-un"), "tester")
        self.assertEqual(run.call_args.kwargs["stderr"], acceptance.subprocess.PIPE)
        self.assertIn("mount warning", warnings.getvalue())
        run.return_value.returncode = 1
        with self.assertRaisesRegex(Stop, "mount warning"):
            acceptance.wsl("--exec", "id", "-un")


class Windows:
    """Windows' registrations, and wsl.exe's part in them."""

    def __init__(self):
        self.entries = [OTHER]
        self.ids = [ONE, TWO]
        self.calls = []
        self.unreadable = False
        self.keeps = False
        self.after_import = lambda: None

    def registered(self, *_):
        if self.unreadable:
            raise Stop("Cannot read which distributions are registered")
        return list(self.entries)

    def wsl(self, *args, **_):
        self.calls.append(args)
        if args[0] == "--import":
            # Windows writes the place in its long form.
            self.entries.append(Registered(self.ids.pop(0), args[1], "\\\\?\\" + args[2]))
            self.after_import()
        elif args[0] == "--unregister" and not self.keeps:
            self.entries = [entry for entry in self.entries if entry.name != args[1]]
        return ""

    def unregistered(self):
        return [args[1] for args in self.calls if args[0] == "--unregister"]


class Cleanup(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.windows = Windows()
        for name, value in {"WORK": Path(folder.name).resolve(), "registered": self.windows.registered,
                            "wsl": self.windows.wsl}.items():
            patch = mock.patch.object(acceptance, name, value)
            patch.start()
            self.addCleanup(patch.stop)

    def made(self):
        distribution = acceptance.Distribution()
        distribution.install("image")
        return distribution

    def said(self, action, *args):
        """What `action` returned (or the Stop it raised), and what it said."""
        with contextlib.redirect_stdout(io.StringIO()) as out:
            try:
                result = action(*args)
            except Stop as problem:
                result = problem
        return result, out.getvalue()

    def change(self, distribution, **fields):
        self.windows.entries = [entry._replace(**fields) if entry.name == distribution.name else entry
                                for entry in self.windows.entries]

    def assert_left(self, distribution):
        """Neither way of cleaning up removes it or says that it did."""
        entries = list(self.windows.entries)
        result, said = self.said(acceptance.removed, distribution)
        self.assertIs(result, False)
        self.assertNotIn("Removed", said)
        result, said = self.said(acceptance.clean)
        self.assertIsInstance(result, Stop)
        self.assertNotIn("Removed", said)
        self.assertNotIn("Nothing to remove", said)
        self.assertNotIn("Done", said)
        self.assertEqual(self.windows.unregistered(), [])
        self.assertEqual(self.windows.entries, entries)
        self.assertTrue(distribution.folder.exists())

    def test_its_own_distribution_is_removed_and_no_other(self):
        distribution = self.made()
        self.assertEqual(acceptance.read_record(distribution.folder)["id"], ONE)
        result, said = self.said(acceptance.removed, distribution)
        self.assertIs(result, True)
        self.assertIn(f"Removed {distribution.name}.", said)
        self.assertEqual(self.windows.unregistered(), [distribution.name])
        self.assertEqual(self.windows.entries, [OTHER])
        self.assertFalse(distribution.folder.exists())

    def test_leftovers_of_a_run_that_was_cut_off_are_removed(self):
        distribution = self.made()
        result, said = self.said(acceptance.clean)
        self.assertIsNone(result)
        self.assertIn(f"Removed {distribution.name}.", said)
        self.assertEqual(self.windows.entries, [OTHER])
        self.assertEqual(self.said(acceptance.clean), (None, "Nothing to remove.\n"))

    def test_another_installation_under_its_name_and_place_is_left(self):
        distribution = self.made()
        self.change(distribution, id=TWO)
        self.assert_left(distribution)

    def test_its_name_or_id_in_another_place_is_left(self):
        for place in (r"C:\elsewhere", None):
            with self.subTest(place):
                self.windows.ids = [ONE]
                distribution = self.made()
                self.change(distribution, location=place)
                result, _ = self.said(acceptance.removed, distribution)
                self.assertIs(result, False)
                self.assertEqual(self.windows.unregistered(), [])
                self.windows.entries = [OTHER]

    def test_its_place_and_id_under_another_name_are_left(self):
        distribution = self.made()
        self.change(distribution, name="Debian")
        self.assert_left(distribution)

    def test_a_second_one_that_shares_its_name_is_left(self):
        distribution = self.made()
        self.windows.entries.append(Registered(TWO, distribution.name, r"C:\elsewhere"))
        self.assert_left(distribution)

    def test_a_missing_damaged_or_foreign_record_removes_nothing(self):
        distribution = self.made()
        path = distribution.folder / acceptance.RECORD
        record = json.loads(path.read_text())
        for content in (None, "", "[]", "{", json.dumps(dict(record, name="arcnix-acceptance-00000000")),
                        json.dumps(dict(record, disk=r"C:\elsewhere")), json.dumps(dict(record, id="x")),
                        json.dumps(dict(record, id=None)), json.dumps(dict(record, run=""))):
            with self.subTest(content):
                path.unlink(missing_ok=True)
                if content is not None:
                    path.write_text(content)
                self.assert_left(distribution)

    def test_another_runs_record_is_not_this_runs(self):
        distribution = self.made()
        path = distribution.folder / acceptance.RECORD
        path.write_text(json.dumps(dict(json.loads(path.read_text()), run="0" * 32)))
        self.assertIs(self.said(acceptance.removed, distribution)[0], False)
        self.assertEqual(self.windows.unregistered(), [])

    def test_registrations_that_cannot_be_read_are_never_a_success(self):
        distribution = self.made()
        self.windows.unreadable = True
        self.assert_left(distribution)
        # Also with no folder left that would say something is missing.
        with mock.patch.object(acceptance, "WORK", acceptance.WORK / "none"):
            result, said = self.said(acceptance.clean)
        self.assertIsInstance(result, Stop)
        self.assertEqual(said, "")

    def test_a_missing_run_folder_requires_proof_that_the_registration_is_gone(self):
        distribution = self.made()
        distribution.folder.rename(acceptance.WORK / "moved")
        for unreadable in (False, True):
            with self.subTest(unreadable=unreadable):
                self.windows.unreadable = unreadable
                result, said = self.said(acceptance.removed, distribution)
                self.assertIs(result, False)
                self.assertIn("CLEANUP FAILED", said)
                self.assertNotIn("Removed", said)
                self.assertEqual(self.windows.unregistered(), [])
        self.windows.unreadable = False
        self.windows.entries = [OTHER]
        self.assertIs(self.said(acceptance.removed, distribution)[0], True)
        self.assertEqual(self.windows.unregistered(), [])

    def test_one_that_windows_keeps_is_not_reported_as_removed(self):
        distribution = self.made()
        self.windows.keeps = True
        result, said = self.said(acceptance.removed, distribution)
        self.assertIs(result, False)
        self.assertIn("still registered", said)
        self.assertTrue((distribution.folder / acceptance.RECORD).exists())

    def test_one_from_another_checkout_is_left(self):
        self.windows.entries.append(Registered(ONE, "arcnix-acceptance-0a1b2c3d", r"C:\other\disk"))
        result, said = self.said(acceptance.clean)
        self.assertIsInstance(result, Stop)
        self.assertIn("Left arcnix-acceptance-0a1b2c3d alone", said)
        self.assertEqual(self.windows.unregistered(), [])

    def test_a_folder_that_cannot_be_deleted_is_said_and_can_be_cleaned_later(self):
        distribution = self.made()
        with mock.patch.object(acceptance.shutil, "rmtree", side_effect=PermissionError("in use")):
            result, said = self.said(acceptance.removed, distribution)
        self.assertIs(result, False)
        self.assertIn("not its folder", said)
        self.assertIsNone(self.said(acceptance.clean)[0])
        self.assertFalse(distribution.folder.exists())

    def test_an_import_that_fails_halfway_is_removed(self):
        def fail():
            raise Stop("the import failed")
        self.windows.after_import = fail
        distribution = acceptance.Distribution()
        self.assertIsInstance(self.said(distribution.install, "image")[0], Stop)
        self.assertIs(self.said(acceptance.removed, distribution)[0], True)
        self.assertEqual(self.windows.entries, [OTHER])

    def test_one_never_identified_is_left(self):
        def unreadable():
            self.windows.unreadable = True
        self.windows.after_import = unreadable
        distribution = acceptance.Distribution()
        self.assertIsInstance(self.said(distribution.install, "image")[0], Stop)
        self.windows.unreadable = False
        self.assert_left(distribution)

    def test_a_reinstalled_one_is_recorded_anew(self):
        distribution = self.made()
        previous = distribution.record["disk"]
        distribution.reinstall()
        self.assertNotEqual(previous, distribution.record["disk"])
        self.assertEqual(acceptance.read_record(distribution.folder)["id"], TWO)
        self.assertIs(self.said(acceptance.removed, distribution)[0], True)
        self.assertEqual(self.windows.entries, [OTHER])

    def test_a_registered_replacement_is_not_discarded(self):
        distribution = self.made()
        replacement = Registered(TWO, "Other", str(distribution.folder / "replacement"))
        self.windows.entries.append(replacement)
        self.assertIs(self.said(acceptance.removed, distribution)[0], False)
        self.assertIn(replacement, self.windows.entries)
        self.assertTrue(distribution.folder.exists())

    def test_one_that_is_not_its_own_is_not_reinstalled(self):
        distribution = self.made()
        self.change(distribution, id=TWO)
        self.assertIsInstance(self.said(distribution.reinstall)[0], Stop)
        self.assertEqual(self.windows.unregistered(), [])


class Run(unittest.TestCase):
    def test_both_phases_of_the_reinstall_test_are_named(self):
        calls = []

        def cargo(kind, target, *rest, env):
            calls.append((rest[3], env.get("ARCNIX_TEST_WSL_PHASE")))
            return types.SimpleNamespace(returncode=0, stdout=b"test result: ok. 1 passed")
        distribution = mock.Mock(run="r", password="p", port=1, folder=Path("f"))
        distribution.name = "n"
        with mock.patch.object(acceptance, "cargo", cargo), contextlib.redirect_stdout(io.StringIO()):
            acceptance.tests(distribution, "octos")
        phases = [phase for name, phase in calls if name == acceptance.INSTALLATION_TEST]
        self.assertEqual(phases, ["original", "reinstalled"])

    def test_a_cleanup_that_fails_fails_the_run(self):
        for arguments in ([], ["--manual"]):
            for gone in (True, False):
                with self.subTest(arguments=arguments, gone=gone), tempfile.TemporaryDirectory() as folder:
                    octos = Path(folder) / "octos.zip"
                    octos.write_bytes(b"")
                    reported = []
                    with mock.patch.multiple(
                        acceptance, WORK=Path(folder), image=mock.DEFAULT, build=mock.DEFAULT,
                        Distribution=mock.DEFAULT, manual=mock.DEFAULT, tests=lambda *_: [("one", True)],
                        removed=lambda _: gone, report=lambda _, results: reported.extend(results),
                    ), mock.patch.object(sys, "argv", ["run", "--octos", str(octos), *arguments]), \
                            mock.patch.object(sys, "platform", "win32"), \
                            mock.patch.object(acceptance.platform, "machine", return_value="AMD64"), \
                            contextlib.redirect_stdout(io.StringIO()):
                        self.assertEqual(acceptance.main(), 0 if gone else 1)
                    if not arguments:
                        self.assertIn(("the distribution is removed", gone), reported)


@unittest.skipUnless(sys.platform == "win32", "reads Windows' registry")
class Registry(unittest.TestCase):
    """The real registry, under a key of the test's own."""

    def setUp(self):
        import winreg
        self.winreg = winreg
        self.root = rf"Software\ArcnixTest-{uuid.uuid4()}"
        self.addCleanup(self.delete, self.root)

    def add(self, name, **values):
        self.addCleanup(self.delete, rf"{self.root}\{name}")
        with self.winreg.CreateKey(self.winreg.HKEY_CURRENT_USER, rf"{self.root}\{name}") as key:
            for value, text in values.items():
                self.winreg.SetValueEx(key, value, 0, self.winreg.REG_SZ, text)

    def delete(self, path):
        with contextlib.suppress(FileNotFoundError):
            self.winreg.DeleteKey(self.winreg.HKEY_CURRENT_USER, path)

    def test_registrations_are_read(self):
        self.assertEqual(acceptance.registered(self.root), [])
        self.add(ONE, DistributionName="Ubuntu", BasePath=r"\\?\C:\u")
        self.add(TWO, DistributionName="Half")
        self.add("Other", DistributionName="not one")
        self.assertEqual(sorted(acceptance.registered(self.root)),
                         [Registered(ONE, "Ubuntu", r"\\?\C:\u"), Registered(TWO, "Half", None)])

    def test_a_key_that_cannot_be_read_is_an_error(self):
        self.add(ONE, DistributionName="Ubuntu")
        for call in ("OpenKey", "QueryInfoKey", "EnumKey", "QueryValueEx"):
            with self.subTest(call), mock.patch.object(self.winreg, call, side_effect=PermissionError("no")):
                with self.assertRaises(Stop):
                    acceptance.registered(self.root)


if __name__ == "__main__":
    unittest.main()
