"""Exercise the release workflow with an in-memory GitHub CLI."""
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import publish_release as publish
from release_targets import matrix


class PublishTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.directory = Path(directory.name)
        self.release = None
        self.writes = []
        mock = patch.object(publish, "gh", self.gh)
        mock.start()
        self.addCleanup(mock.stop)

    def gh(self, *args):
        if args[:2] == ("api", "--paginate"):
            return json.dumps([[], [self.release] if self.release else []])
        if args == ("api", "repos/org/app/releases/42"):
            return json.dumps(self.release)
        self.writes.append(args)
        if args[:2] == ("release", "create"):
            self.assertIn("--draft", args)
            self.assertIn("--verify-tag", args)
            self.release = dict(id=42, tag_name=args[2], draft=True,
                                prerelease="--prerelease" in args, assets=[])
        elif args[:2] == ("release", "upload"):
            self.assertTrue(self.release["draft"])
            for upload in args[5:]:
                path = Path(upload.split("#")[0])
                data = path.read_bytes()
                self.release["assets"].append(dict(name=path.name, state="uploaded", size=len(data),
                                                   digest="sha256:" + hashlib.sha256(data).hexdigest()))
        else:
            self.assertEqual(args, ("api", "--method", "PATCH", "repos/org/app/releases/42", "-F", "draft=false"))
            self.assertTrue(self.release["draft"])
            self.assertEqual(len(self.release["assets"]), 8)
            self.release["draft"] = False
        return json.dumps(self.release)

    def run_release(self, tag="v1.2.3"):
        for name in publish.packages(tag):
            (self.directory / name).write_bytes(name.encode())
        publish.publish("org/app", tag, self.directory, "a" * 40)

    def test_create_verify_publish_then_retry_without_writes(self):
        self.run_release()
        self.assertFalse(self.release["draft"])
        self.assertEqual(len(self.writes), 3)
        sums = (self.directory / "SHA256SUMS").read_bytes()
        raw = (self.directory / publish.MANIFEST).read_bytes()
        manifest = json.loads(raw)
        self.assertEqual(manifest["version"], "1.2.3")
        self.assertEqual(manifest["commit"], "a" * 40)
        self.assertEqual(manifest["schema"], 1)
        rows = manifest["packages"]
        self.assertEqual(len(rows), 6)
        self.assertEqual(
            {p["name"] for p in rows},
            {f"arcnix-v1.2.3-{suffix}" for suffix in (
                "windows-amd64-setup.exe", "windows-amd64.zip", "macos-arm64.dmg",
                "macos-amd64.dmg", "linux-amd64.tar.gz", "linux-arm64.tar.gz",
            )},
        )
        self.assertEqual({(p["platform"], p["target"]) for p in rows},
                         {(t["platform"], t["target"]) for t in matrix()["include"]})
        for package in rows:
            target = next(t for t in publish.TARGETS if t.platform == package["platform"])
            self.assertEqual(package["features"], list(target.features))
            data = package["name"].encode()
            self.assertEqual(package["size"], len(data))
            self.assertEqual(package["sha256"], hashlib.sha256(data).hexdigest())
        self.assertEqual(sums, b"".join(
            f"{hashlib.sha256(name.encode()).hexdigest()}  {name}\n".encode()
            for name in publish.packages("v1.2.3"))
            + f"{hashlib.sha256(raw).hexdigest()}  {publish.MANIFEST}\n".encode())
        self.writes.clear()
        self.run_release()
        self.assertEqual(self.writes, [])

    def test_changed_or_incomplete_public_release_is_never_modified(self):
        self.run_release()
        self.writes.clear()
        path = self.directory / self.release["assets"][0]["name"]
        path.write_bytes(b"X" + path.read_bytes()[1:])
        with self.assertRaisesRegex(SystemExit, "Refusing to replace"):
            publish.publish("org/app", "v1.2.3", self.directory, "a" * 40)
        self.release["assets"].pop()
        with self.assertRaisesRegex(SystemExit, "incomplete"):
            self.run_release()
        self.assertEqual(self.writes, [])

    def test_resume_draft_by_uploading_only_missing_files(self):
        tag = "v1.2.3-rc.1"
        self.run_release(tag)
        self.assertTrue(self.release["prerelease"])
        self.release["draft"] = True
        self.release["assets"].pop()
        self.writes.clear()
        self.run_release(tag)
        self.assertEqual(self.writes[0][5:], (str(self.directory / "SHA256SUMS"),))
        self.assertFalse(self.release["draft"])

    def test_staging_failure_keeps_draft_unpublished(self):
        perform = self.gh

        def corrupt_upload(*args):
            result = perform(*args)
            if args[:2] == ("release", "upload"):
                self.release["assets"][-1]["digest"] = None
            return result

        with patch.object(publish, "gh", corrupt_upload), self.assertRaises(SystemExit):
            self.run_release()
        self.assertTrue(self.release["draft"])
        self.writes.clear()
        with self.assertRaises(SystemExit):
            self.run_release()
        self.assertEqual(self.writes, [])

    def test_commit_and_package_bytes_are_required_before_publication(self):
        with self.assertRaisesRegex(SystemExit, "commit"):
            publish.publish("org/app", "v1.2.3", self.directory, "bad")
        with self.assertRaises(FileNotFoundError):
            publish.publish("org/app", "v1.2.3", self.directory, "a" * 40)
        self.run_release()
        self.writes.clear()
        with self.assertRaisesRegex(SystemExit, "Refusing to replace release-manifest"):
            publish.publish("org/app", "v1.2.3", self.directory, "b" * 40)
        self.assertEqual(self.writes, [])

    def test_lookup_failure_cannot_create_a_second_release(self):
        with patch.object(publish, "gh", side_effect=RuntimeError("offline")) as gh:
            with self.assertRaises(RuntimeError):
                self.run_release()
            gh.assert_called_once()

    def test_waits_for_new_draft_to_appear_in_release_listing(self):
        perform = self.gh
        lagging_reads = 2

        def eventually_consistent(*args):
            nonlocal lagging_reads
            if args[:2] == ("api", "--paginate") and self.release is not None and lagging_reads > 0:
                lagging_reads -= 1
                return json.dumps([[]])
            return perform(*args)

        with patch.object(publish, "gh", eventually_consistent), patch.object(publish.time, "sleep") as sleep:
            self.run_release()
        self.assertFalse(self.release["draft"])
        self.assertEqual([call[0][0] for call in sleep.call_args_list], [1, 2])
        self.assertEqual([w[:2] for w in self.writes], [("release", "create"), ("release", "upload"), ("api", "--method")])
