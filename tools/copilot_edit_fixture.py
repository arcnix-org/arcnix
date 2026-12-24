"""The server's side of a copilot file edit, for sftp_fixture.py: how save_edit.py talks, not what it does.

The program itself needs Linux and replaces files by their real path, so here it is only recognized. A
stand-in reads the same request, compares the same version and replaces a file of the fixture's own
folder. test_copilot_save_edit.py tests the real one. A test names one fault for one file in a file
beside it, `<name>.save-fault` (see copilot_edits_integration.rs):

  code-<n>        ends with that code, and changes nothing
  hold            waits with the new file ready until the fault file is gone
  lost-before, lost-after       the connection ends before or after the replacement
  doubtful        replaces the file, and says it does not know
  overwritten, mode-changed, owner-changed, group-changed
                  says it saved, and the file is something else
"""
import base64
import hashlib
import json
import os
import shlex
import stat
import time
import uuid


def words_of(text):
    """The launcher's words if it starts a save as the account, else None."""
    if "arcnix-copilot-run" not in text or "nopython" not in text:
        return None
    words = shlex.split(text)
    assert len(words) == 7 and words[:2] == ["sh", "-c"] and words[3] == "arcnix-copilot-run"
    assert "sudo" not in words[2], "no test here saves as administrator"
    assert b"def still_there" in base64.b64decode(words[6])
    return words


def reply(server, channel, files, words):
    def say(report):
        channel.sendall_stderr(f"<{words[4]} {report}>".encode())

    say("ready")
    sent = b""
    while sent.count(b"\n") < 2:
        block = channel.recv(65536)
        if not block:
            channel.send_exit_status(125)
            return
        sent += block
    key, line = sent.split(b"\n")[:2]
    say("started")
    request = json.loads(line)
    code = save(server, channel, files, request)
    if code is None:
        server.transport.close()
        return
    say(f"finished {code} {key.decode()}")
    channel.send_exit_status(code or 97)


def save(server, channel, files, request):
    """The code of save_edit.py, or None to end the connection."""
    target = files.path(request["path"])
    data, base = base64.b64decode(request["data"], validate=True), request["base"]
    assert hashlib.sha256(data).hexdigest() == request["hash"] and request["root"] is not True
    marker = target.with_name(target.name + ".save-fault")
    fault = marker.read_text() if marker.exists() else ""

    def same():
        if target.is_symlink() or not target.is_file():
            return False
        info, content = files.attributes(target), target.read_bytes()
        return (dict(hash=hashlib.sha256(content).hexdigest(), size=len(content), modified=int(info.st_mtime),
                     mode=stat.S_IMODE(info.st_mode), uid=info.st_uid, gid=info.st_gid) == base)

    if fault.startswith("code-"):
        marker.unlink()
        return int(fault[5:])
    if not same():
        return 10
    candidate = target.with_name(f".arcnix-{uuid.uuid4().hex}")
    try:
        candidate.write_bytes(data)
        candidate.chmod(stat.S_IMODE(target.stat().st_mode))
        if fault == "hold":
            marker.with_suffix(".held").touch()
            deadline = time.monotonic() + 20
            while marker.exists() and time.monotonic() < deadline:
                time.sleep(.01)
        elif fault:
            marker.unlink()
        if channel.closed or not server.transport.is_active():
            return 13
        if not same():
            return 10
        if fault == "lost-before":
            return None
        os.replace(candidate, target)
    finally:
        candidate.unlink(missing_ok=True)
    if fault == "lost-after":
        return None
    if fault == "doubtful":
        return 20
    if fault == "overwritten":
        target.write_text("third\n")
    if fault == "mode-changed":
        files.modes[str(target)] = 0o644
    if fault in ("owner-changed", "group-changed"):
        info = target.stat()
        files.owners[str(target)] = (info.st_uid + (fault == "owner-changed"), info.st_gid + (fault == "group-changed"))
    return 0
