"""The program that saves an approved copilot edit (save_edit.py), on real files, as root and as an account.

Run as root on Linux: sudo /usr/bin/python3 -m unittest discover -s tools -p test_copilot_save_edit.py
It writes only below a temporary folder of its own. Without root or Linux every test is skipped.
"""
import base64
import contextlib
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import stat
import struct
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

PROGRAM = Path(__file__).resolve().parents[1] / "crates/arcnix-core/src/automation/copilot/save_edit.py"
READY = sys.platform == "linux" and os.geteuid() == 0
if READY:
    spec = importlib.util.spec_from_file_location("save_edit", PROGRAM)
    program = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(program)

BEFORE = b"# app\nport = 80\n"
AFTER = b"# app\nport = 8080\n"


def acl(*entries):
    """The attribute's own format, so no tool is needed: (tag, rights, id)."""
    return struct.pack("<I", 2) + b"".join(struct.pack("<HHI", tag, rights, who) for tag, rights, who in entries)


NOBODY = 0xFFFFFFFF
# The owner reads and writes, user 12345 reads, the group reads, others nothing.
LISTED = acl((1, 6, NOBODY), (2, 4, 12345), (4, 4, NOBODY), (16, 4, NOBODY), (32, 0, NOBODY))
OPEN = acl((1, 7, NOBODY), (2, 7, 54321), (4, 7, NOBODY), (16, 7, NOBODY), (32, 7, NOBODY))


@unittest.skipUnless(READY, "needs Linux and root")
class SaveEdit(unittest.TestCase):
    def setUp(self):
        # Not below /tmp: a tmpfs there may keep no attributes.
        folder = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name).resolve()
        # The folder is the account's, and open to all: who can open the file is up to the file.
        os.chown(self.folder, 1234, 2345)
        self.folder.chmod(0o755)
        self.file = self.folder / "app.conf"
        self.file.write_bytes(BEFORE)
        os.chown(self.file, 1234, 2345)
        self.file.chmod(0o640)

    def request(self, path=None, data=AFTER, seconds=30, root=True):
        path = path or self.file
        info, content = path.lstat(), path.read_bytes()
        return dict(path=str(path), root=root, seconds=seconds, hash=hashlib.sha256(data).hexdigest(),
                    data=base64.b64encode(data).decode(),
                    base=dict(hash=hashlib.sha256(content).hexdigest(), size=len(content), modified=int(info.st_mtime),
                              mode=stat.S_IMODE(info.st_mode), uid=info.st_uid, gid=info.st_gid))

    def state(self, path=None):
        path = path or self.file
        info = path.stat()
        listed = {name: os.getxattr(path, name) for name in os.listxattr(path)}
        return stat.S_IMODE(info.st_mode), info.st_uid, info.st_gid, info.st_nlink, listed

    def check(self, code, request=None, content=None, **kwargs):
        """The save ends with `code`; without a success the file is untouched. Nothing is left behind."""
        before = self.file.stat(), self.state()
        self.assertEqual(program.save(request or self.request(), **kwargs), code)
        if content is None:
            content = AFTER if code == program.SAVED else BEFORE
        self.assertEqual(self.file.read_bytes(), content)
        if content == BEFORE:
            self.assertEqual((self.file.stat().st_ino, self.state()), (before[0].st_ino, before[1]))
        self.assertEqual([entry.name for entry in self.folder.iterdir() if entry.name.startswith(".arcnix-")], [])
        return before[1]

    def save_as_account(self, request=None):
        """Saves as user 1234 of group 2345, who has no other right, and returns the code."""
        line = json.dumps(request or self.request(root=False)).encode()
        status, said = self.talk(b"k1\n" + line + b"\n", user=1234, group=2345, extra_groups=[])
        code = int(said.split(b"finished ")[1].split()[0])
        self.assertEqual(status, code or 97)
        self.assertEqual([entry.name for entry in self.folder.iterdir() if entry.name.startswith(".arcnix-")], [])
        return code

    def readers(self):
        """The accounts that really can open the file now."""
        def reads(user, group):
            return subprocess.run(["/bin/cat", str(self.file)], user=user, group=group, extra_groups=[], check=False,
                                  capture_output=True).returncode == 0
        return {name for name, who in dict(owner=(1234, 1), group=(5000, 2345), listed=(12345, 12345),
                                           other=(5001, 5001)).items() if reads(*who)}

    def test_nobody_gains_or_loses_access(self):
        denied = acl((1, 6, NOBODY), (2, 0, 12345), (4, 4, NOBODY), (16, 4, NOBODY), (32, 4, NOBODY))
        allowed = acl((1, 6, NOBODY), (2, 4, 12345), (4, 0, NOBODY), (16, 4, NOBODY), (32, 0, NOBODY))
        for listed, mode, readers in (
                (denied, 0o644, {"owner", "group", "other"}),
                (allowed, 0o640, {"owner", "listed"}),
                (None, 0o640, {"owner", "group"}),
                (None, 0o600, {"owner"})):
            for save in (self.save_as_account, lambda: program.save(self.request())):
                self.file.write_bytes(BEFORE)
                with contextlib.suppress(OSError):
                    os.removexattr(self.file, program.ACL)
                self.file.chmod(mode)
                if listed:
                    os.setxattr(self.file, program.ACL, listed)
                before = self.state()
                self.assertEqual((before[0], self.readers()), (mode, readers))
                self.assertEqual(save(), program.SAVED)
                self.assertEqual((self.file.read_bytes(), self.state(), self.readers()), (AFTER, before, readers))
        # What a copy with only the mode, owner and group would do: the test can tell.
        os.setxattr(self.file, program.ACL, denied)
        self.assertNotIn("listed", self.readers())
        os.removexattr(self.file, program.ACL)
        self.file.chmod(0o644)
        self.assertIn("listed", self.readers())

    def test_an_account_saves_only_what_it_can_keep(self):
        before = self.state()
        self.assertEqual(self.save_as_account(), program.SAVED)
        self.assertEqual((self.state(), self.file.read_bytes()), (before, AFTER))
        self.file.write_bytes(BEFORE)

        def refused(code):
            now = self.file.stat().st_ino, self.state(), self.file.read_bytes()
            self.assertEqual(self.save_as_account(), code)
            self.assertEqual((self.file.stat().st_ino, self.state(), self.file.read_bytes()), now)
        # Another account's file, or one of a group this account is not in, though the folder is its own.
        for owner in ((0, 2345), (1234, 0)):
            os.chown(self.file, *owner)
            self.file.chmod(0o644)
            refused(program.ACCESS_NOT_KEPT)
        os.chown(self.file, 1234, 2345)
        os.link(self.file, self.folder / "other")
        refused(program.HARD_LINKED)
        (self.folder / "other").unlink()
        os.setxattr(self.file, "security.capability", struct.pack("<IIIII", 0x02000001, 1 << 10, 0, 0, 0))
        refused(program.ATTRIBUTES)
        os.removexattr(self.file, "security.capability")
        os.chown(self.folder, 0, 0)
        refused(program.NOT_SAVED)

    def test_it_runs_as_who_the_card_named(self):
        self.check(program.NOT_SAVED, self.request(root=False))
        self.assertEqual(self.save_as_account(self.request(root=True)), program.NOT_SAVED)
        self.assertEqual(self.file.read_bytes(), BEFORE)
        # The card said that nobody could tell.
        self.assertEqual(self.save_as_account(self.request(root=None)), program.SAVED)
        self.file.write_bytes(BEFORE)
        self.check(program.SAVED, self.request(root=None))

    def test_a_file_system_with_rules_of_its_own_is_refused(self):
        with self.file.open("rb") as here, open("/proc/version", "rb") as there:
            self.assertIn(program.file_system(here.fileno()), program.FILE_SYSTEMS)
            self.assertEqual(program.file_system(there.fileno()), b"proc")
        for kind in (b"nfs4", b"cifs", b"fuse.sshfs", b"9p", None):
            with mock.patch.object(program, "file_system", return_value=kind):
                self.check(program.FILE_SYSTEM)
        with mock.patch.object(os, "listxattr", side_effect=OSError(95, "not supported")):
            self.assertEqual(program.save(self.request()), program.FILE_SYSTEM)
        self.assertEqual(self.file.read_bytes(), BEFORE)

    def test_everything_the_file_has_is_kept(self):
        os.setxattr(self.file, "user.note", b"kept")
        os.setxattr(self.file, program.ACL, LISTED)
        before = self.check(program.SAVED)
        self.assertEqual(self.state(), before)
        self.assertEqual(before[4][program.ACL], LISTED)
        self.assertEqual(before[:4], (0o640, 1234, 2345, 1))

    def test_modes_that_deny_everyone_are_kept(self):
        for mode in (0o000, 0o400, 0o600, 0o644, 0o666, 0o755):
            self.file.write_bytes(BEFORE)
            self.file.chmod(mode)
            self.assertEqual(self.state(), self.check(program.SAVED), oct(mode))

    def test_a_folders_default_list_opens_nothing(self):
        os.setxattr(self.folder, "system.posix_acl_default", OPEN)
        before = self.check(program.SAVED)
        self.assertEqual(self.state(), before)
        self.assertNotIn(program.ACL, self.state()[4])

    def test_a_file_with_another_link_is_left_alone(self):
        os.link(self.file, self.folder / "other")
        self.check(program.HARD_LINKED)
        self.assertEqual((self.folder / "other").stat().st_ino, self.file.stat().st_ino)

    def test_what_cannot_be_carried_over_is_refused(self):
        capability = struct.pack("<IIIII", 0x02000001, 1 << 10, 0, 0, 0)
        for name, value in (("security.capability", capability), ("trusted.note", b"x")):
            os.setxattr(self.file, name, value)
            self.check(program.ATTRIBUTES)
            os.removexattr(self.file, name)
        for mode in (0o4755, 0o2755, 0o1644):
            self.file.chmod(mode)
            self.check(program.ATTRIBUTES)
        self.file.chmod(0o640)
        self.check(program.SAVED)

    def test_inode_flags_are_refused(self):
        get = 2 << 30 | struct.calcsize("l") << 16 | ord("f") << 8 | 1
        put = 1 << 30 | struct.calcsize("l") << 16 | ord("f") << 8 | 2
        with self.file.open("rb") as stream:
            try:
                before = fcntl.ioctl(stream, get, bytes(8))
            except OSError as error:
                self.skipTest(f"no inode flags here: {error}")
            flags = struct.unpack("=I", before[:4])[0]
            for flag in (0x10, 0x20, 0x40):  # immutable, append only, no dump
                fcntl.ioctl(stream, put, struct.pack("=II", flags | flag, 0))
                try:
                    self.check(program.ATTRIBUTES)
                finally:
                    fcntl.ioctl(stream, put, before)

    def test_another_version_is_a_conflict(self):
        for change in (dict(hash="0" * 64), dict(size=1), dict(modified=1), dict(mode=0o644), dict(uid=0), dict(gid=0),
                       dict(uid=None)):
            request = self.request()
            request["base"].update(change)
            self.check(program.CONFLICT, request)

    def test_links_and_other_kinds_are_not_followed(self):
        request = self.request()
        target = self.folder / "target"
        self.file.rename(target)
        self.assertEqual(program.save(request), program.CONFLICT)
        self.file.symlink_to(target)
        self.assertEqual(program.save(request), program.CONFLICT)
        self.file.unlink()
        os.mkfifo(self.file)
        self.assertEqual(program.save(request), program.CONFLICT)
        self.file.unlink()
        target.rename(self.file)
        # A folder on the way is a link.
        (self.folder / "way").symlink_to(self.folder)
        request["path"] = str(self.folder / "way" / "app.conf")
        self.check(program.NOT_SAVED, request)
        for path in ("app.conf", "/", "/etc/../etc/hosts", str(self.folder) + "//app.conf"):
            self.check(program.NOT_SAVED, dict(self.request(), path=path))

    def test_a_damaged_request_changes_nothing(self):
        for change in (dict(hash="0" * 64), dict(data="!"), dict(seconds=0), dict(base={})):
            self.check(program.NOT_SAVED, dict(self.request(), **change))
        self.check(program.NOT_SAVED, gone=lambda: True)

    def during(self, act):
        """`act` happens after the new file is ready, right before the last look."""
        last = program.Save.still_there

        def still_there(save, *args):
            act()
            return last(save, *args)
        return mock.patch.object(program.Save, "still_there", still_there)

    def test_someone_else_at_the_last_moment(self):
        theirs = b"# app\nport = 81\n"

        def rewritten():
            info = self.file.stat()
            self.file.write_bytes(theirs)
            os.utime(self.file, ns=(info.st_atime_ns, info.st_mtime_ns))

        def replaced():
            other = self.folder / "theirs"
            other.write_bytes(theirs)
            other.rename(self.file)
        for act in (rewritten, replaced):
            with self.during(act):
                self.check(program.CONFLICT, content=theirs)
            self.file.write_bytes(BEFORE)
        for act in (lambda: self.file.chmod(0o600), lambda: os.setxattr(self.file, "user.a", b"b"),
                    lambda: os.link(self.file, self.folder / "late")):
            with self.during(act):
                self.assertEqual(program.save(self.request()), program.CONFLICT)
            self.assertEqual(self.file.read_bytes(), BEFORE)

    def test_a_folder_moved_away_is_a_conflict(self):
        inner, moved = self.folder / "inner", self.folder / "moved"
        inner.mkdir()
        file = inner / "app.conf"
        file.write_bytes(BEFORE)

        def move():
            inner.rename(moved)
            inner.mkdir()
            (inner / "app.conf").write_bytes(BEFORE)
        request = self.request(file)
        with self.during(move):
            self.assertEqual(program.save(request), program.CONFLICT)
        self.assertEqual({path.read_bytes() for path in (file, moved / "app.conf")}, {BEFORE})
        self.assertEqual(os.listdir(moved), ["app.conf"])

    def test_what_is_not_kept_before_the_step_changes_nothing(self):
        os.setxattr(self.file, "user.note", b"kept")
        for name in ("fchown", "fchmod", "setxattr"):
            # Refused, or said to be done and not done.
            for effect in (OSError(1, "denied"), None):
                with mock.patch.object(os, name, side_effect=effect):
                    self.check(program.ACCESS_NOT_KEPT)

    def test_a_refused_step_is_not_saved_and_a_doubtful_one_unknown(self):
        real = os.replace

        def after(*args, **kwargs):
            real(*args, **kwargs)
            raise OSError(5, "input/output error")
        with mock.patch.object(os, "replace", side_effect=OSError(16, "busy")):
            self.check(program.NOT_SAVED)
        with mock.patch.object(os, "replace", after):
            self.check(program.UNKNOWN, content=AFTER)

    def test_only_what_is_read_back_is_saved(self):
        real = os.replace
        for act, code, content in (
                (lambda: self.file.chmod(0o644), program.ACCESS_DIFFERS, AFTER),
                (lambda: os.chown(self.file, 0, -1), program.ACCESS_DIFFERS, AFTER),
                (lambda: os.chown(self.file, -1, 0), program.ACCESS_DIFFERS, AFTER),
                (lambda: os.setxattr(self.file, program.ACL, LISTED), program.ACCESS_DIFFERS, AFTER),
                (lambda: self.file.write_bytes(b"other\n"), program.DIFFERS, b"other\n")):
            self.file.write_bytes(BEFORE)
            with contextlib.suppress(OSError):
                os.removexattr(self.file, program.ACL)
            os.chown(self.file, 1234, 2345)
            self.file.chmod(0o600)

            def replace(*args, **kwargs):
                real(*args, **kwargs)
                act()
            with mock.patch.object(os, "replace", replace):
                self.check(code, content=content)

    def talk(self, sent, **who):
        # As the launcher starts it: an account may not be able to read this checkout.
        loader = "import base64,sys;exec(base64.b64decode(sys.argv[2]))"
        code = base64.b64encode(PROGRAM.read_bytes()).decode()
        done = subprocess.run([sys.executable, "-I", "-c", loader, "run-1", code], input=sent, capture_output=True,
                              check=False, cwd="/", **who)
        self.assertEqual(done.stdout, b"")
        return done.returncode, done.stderr

    def test_it_reports_with_the_key_it_was_given(self):
        line = json.dumps(self.request()).encode()
        for cut in (b"", b"k1\n", b"k1\n" + line, b"k1\n" + line[:40]):
            self.assertEqual(self.talk(cut), (125, b"<run-1 ready>"))
        self.assertEqual(self.file.read_bytes(), BEFORE)
        said = b"<run-1 ready><run-1 started><run-1 finished %d k1>"
        self.assertEqual(self.talk(b"k1\n" + line + b"\n"), (97, said % 0))
        self.assertEqual(self.file.read_bytes(), AFTER)
        self.assertEqual(self.talk(b"k1\n" + line + b"\n"), (program.CONFLICT, said % program.CONFLICT))


if __name__ == "__main__":
    unittest.main()
