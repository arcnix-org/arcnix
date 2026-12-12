"""Offline checks for the Explorer fixture. No real mouse or window APIs."""
import ctypes
import io
import tempfile
import time
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import Mock, call, patch

import files_explorer_drop_smoke as smoke


class DropTests(unittest.TestCase):
    def test_overlap_and_unfinished_reads(self):
        def event(handle, action):
            return dict(handle=handle, event=action, name='fixture')

        first = [event(1, 'start'), event(1, 'end')]
        second = [event(2, 'start'), event(2, 'end')]
        self.assertEqual(smoke.read_peak(first + second), 1)
        self.assertEqual(smoke.read_peak([first[0], *second, first[1]]), 2)
        for invalid in (first[:1], first[1:], [first[0], *first]):
            with self.assertRaises(AssertionError):
                smoke.read_peak(invalid)

    def test_staging_probe_observes_only_the_named_copy_and_never_removes_it(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            stage = root / '.tmp123456'
            slot = stage / '0'
            slot.mkdir(parents=True)
            path = slot / 'file-123.txt'
            path.write_bytes(b'fixture')
            self.assertIsNone(smoke.staging_directory(root, 'file-456.txt'))
            self.assertEqual(smoke.staging_directory(root, path.name), stage)
            self.assertEqual(path.read_bytes(), b'fixture')

    def test_no_mouse_down_on_unrelated_foreground_window_or_held_key(self):
        user = Mock()
        user.GetForegroundWindow.return_value = 77
        user.GetAncestor.return_value = 1
        with patch.object(ctypes, 'windll', Mock(user32=user), create=True), patch.object(time, 'sleep'):
            with self.assertRaises(RuntimeError):
                smoke.drag((1, 2), (3, 4), 1, 1)
            user.GetForegroundWindow.return_value = 1
            user.GetAsyncKeyState.return_value = -32768
            with self.assertRaises(RuntimeError):
                smoke.drag((1, 2), (3, 4), 1, 1)
        user.mouse_event.assert_not_called()
        user.keybd_event.assert_not_called()

    def test_focus_change_releases_synthetic_buttons(self):
        user = Mock()
        user.GetForegroundWindow.side_effect = [1, 1, 44]
        user.GetAncestor.return_value = 1
        user.GetAsyncKeyState.return_value = 0
        with patch.object(ctypes, 'windll', Mock(user32=user), create=True), patch.object(time, 'sleep'):
            with self.assertRaises(RuntimeError):
                smoke.drag((1, 2), (3, 4), 1, 1, copy=True)
        self.assertEqual(user.mouse_event.call_args_list, [call(2, 0, 0, 0, 0), call(4, 0, 0, 0, 0)])
        self.assertEqual(user.keybd_event.call_args_list, [call(17, 0, 0, 0), call(17, 0, 2, 0)])

    def test_delayed_handle_records_one_read_interval_and_resumes(self):
        try:
            from sftp_fixture import DelayedHandle
        except ModuleNotFoundError as error:
            if error.name != 'paramiko':
                raise
            self.skipTest('Paramiko is required for the SFTP fixture')
        with tempfile.TemporaryDirectory() as tmp, ThreadPoolExecutor(max_workers=1) as pool:
            probe = Path(tmp)
            handle = DelayedHandle()
            handle.readfile = io.BytesIO(b'abcd')
            handle.read_probe = probe, 'ordinary'
            gate = probe / 'ordinary.hold'
            gate.touch()
            try:
                pending = pool.submit(handle.read, 0, 2)
                deadline = time.monotonic() + 5
                while not smoke.read_events(probe) and time.monotonic() < deadline:
                    time.sleep(.01)
                self.assertEqual(smoke.read_events(probe)[0]['event'], 'start')
                self.assertFalse(pending.done())
            finally:
                gate.unlink()
            self.assertEqual(pending.result(timeout=2), b'ab')
            self.assertEqual(handle.read(2, 2), b'cd')
            handle.close()
            events = smoke.read_events(probe)
            self.assertEqual(len(events), 2)
            self.assertEqual(smoke.read_peak(events), 1)
