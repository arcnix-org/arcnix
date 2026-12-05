"""Reads one Linux process for Monitor, or signals it through a revalidated pidfd."""
import json
import os
import select
import shlex
import signal
import stat
import sys
import time

PROC = '/proc'
COMMAND_LINE_LIMIT = 4096
EXITED = 'The process has exited; refresh the list'
CHANGED = 'The process changed since its details were read; refresh and try again'


def visible(value, maximum):
    value = ''.join(c if c.isprintable() else '\\u%04x' % ord(c) for c in value)
    raw = value.encode('utf-8')
    return value if len(raw) <= maximum else raw[:maximum - 3].decode('utf-8', 'ignore') + '…'


def read_at(directory, name, maximum):
    fd = os.open(name, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC | os.O_NOFOLLOW, dir_fd=directory)
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise ValueError('Process metadata is not a regular file')
        return os.read(fd, maximum)
    finally:
        os.close(fd)


def text_at(directory, name, maximum):
    data = read_at(directory, name, maximum + 1)
    if len(data) > maximum:
        raise ValueError('Process metadata exceeds its read limit')
    return data.decode('utf-8', 'backslashreplace')


def boot_id():
    with open(PROC + '/sys/kernel/random/boot_id', 'r', encoding='ascii') as stream:
        value = stream.read(64).strip()
    if len(value) != 36 or any(c not in '0123456789abcdef-' for c in value):
        raise ValueError('Cannot identify this server boot')
    return value


def boot_time():
    with open(PROC + '/stat', 'r', encoding='ascii') as stream:
        for line in stream:
            if line.startswith('btime '):
                return int(line.split()[1])
    raise ValueError('Cannot read the server boot time')


def stat_fields(directory):
    """Fields after the command name: index 0 is field 3 (state) of proc(5)."""
    value = text_at(directory, 'stat', 8192)
    return value[value.rfind(')') + 2:].split()


def identity(directory):
    status = text_at(directory, 'status', 16384).splitlines()
    uid = next((line.split()[2] for line in status if line.startswith('Uid:') and len(line.split()) > 2), None)
    if uid is None:
        raise ValueError('Cannot read the process owner')
    command = visible(text_at(directory, 'comm', 1024).rstrip('\n'), 64)
    executable = None
    try:
        executable = visible(os.readlink('exe', dir_fd=directory), 1024)
    except OSError:
        pass
    return int(uid), command, executable


def open_process(pid):
    if not isinstance(pid, int) or isinstance(pid, bool) or pid <= 0:
        raise ValueError('Invalid process ID')
    try:
        return os.open(PROC + '/' + str(pid), os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW)
    except FileNotFoundError:
        raise ProcessLookupError(EXITED)


SSHD = ('sshd', 'sshd-session')


def parent_and_name(pid):
    """The parent PID and command name, or None when the process can't be read
    (gone, or hidden by a hidepid mount)."""
    try:
        directory = os.open(PROC + '/' + str(pid), os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW)
    except OSError:
        return None
    try:
        return int(stat_fields(directory)[1]), text_at(directory, 'comm', 1024).rstrip('\n')
    except (OSError, ValueError, IndexError):
        return None
    finally:
        os.close(directory)


def ancestry(pid):
    """`pid` and its readable ancestors, nearest first, as (pid, name) pairs."""
    chain = []
    seen = set()
    current = pid
    for _ in range(256):
        if current <= 0 or current in seen:
            break
        seen.add(current)
        entry = parent_and_name(current)
        if entry is None:
            break
        chain.append((current, entry[1]))
        if current == 1:
            break
        current = entry[0]
    return chain


def session_chain():
    """This helper and the processes that run it, up to init."""
    return {pid for pid, _ in ancestry(os.getpid())}


def connection_sshd():
    """The sshd process of the connection running this helper: the nearest
    sshd ancestor whose own parent is an sshd too (the listening sshd's isn't)."""
    mine = ancestry(os.getpid())
    for (pid, name), (_, parent) in zip(mine, mine[1:]):
        if name in SSHD and parent in SSHD:
            return pid
    return None


def same_connection(pid):
    """Whether `pid` serves the SSH connection running this helper: the SFTP
    server or a terminal shell, which are children of that connection's sshd.
    Programs started from such a shell can still be ended."""
    entry = parent_and_name(pid)
    sshd = connection_sshd()
    return entry is not None and sshd is not None and entry[0] == sshd


def pidfd_supported():
    """Python has the pidfd calls and the kernel (Linux 5.3+) implements them."""
    if not hasattr(os, 'pidfd_open') or not hasattr(signal, 'pidfd_send_signal'):
        return False
    try:
        os.close(os.pidfd_open(os.getpid(), 0))
        return True
    except OSError:
        return False


def protected(pid):
    return pid == 1 or pid in session_chain() or same_connection(pid)


def describe(pid):
    directory = open_process(pid)
    try:
        fields = stat_fields(directory)
        uid, command, executable = identity(directory)
        user = None
        try:
            import pwd
            user = visible(pwd.getpwuid(uid).pw_name, 64)
        except (ImportError, KeyError):
            pass
        folder = None
        try:
            folder = visible(os.readlink('cwd', dir_fd=directory), 4096)
        except OSError:
            pass
        raw = b''
        try:
            raw = read_at(directory, 'cmdline', 65536)
        except OSError:
            pass
        words = [word.decode('utf-8', 'backslashreplace') for word in raw.rstrip(b'\0').split(b'\0') if raw]
        # Quoted like a shell would need it, so a copied line keeps its arguments.
        line = visible(' '.join(shlex.quote(word) for word in words), COMMAND_LINE_LIMIT)
        start_ticks = int(fields[19])
        started = boot_time() + start_ticks // os.sysconf('SC_CLK_TCK')
        # Re-read the start time: the PID must still name the same process.
        if int(stat_fields(directory)[19]) != start_ticks:
            raise ProcessLookupError(EXITED)
    except FileNotFoundError:
        raise ProcessLookupError(EXITED)
    finally:
        os.close(directory)
    return dict(
        version=1,
        boot_id=boot_id(),
        pid=pid,
        start_ticks=start_ticks,
        started=started,
        ppid=int(fields[1]),
        uid=uid,
        user=user,
        state=visible(fields[0], 8),
        threads=int(fields[17]),
        nice=int(fields[16]),
        command=command,
        executable=executable,
        directory=folder if folder and folder.startswith('/') else None,
        command_line=line,
        command_line_truncated=len(raw) >= 65536 or line.endswith('…'),
        protected=protected(pid),
        signals=pidfd_supported(),
    )


PIDFD_REQUIRED = 'Ending processes requires Linux pidfd support and Python 3.9 or newer on the server'


def send(target):
    if not pidfd_supported():
        raise RuntimeError(PIDFD_REQUIRED)
    pid = target['pid']
    number = {'term': signal.SIGTERM, 'kill': signal.SIGKILL}[target['signal']]
    if pid == 1:
        raise ValueError('The system init process cannot be ended')
    if boot_id() != target['boot_id']:
        raise ValueError('The server restarted; refresh the list')
    if protected(pid):
        raise ValueError('The active connection and its parent processes cannot be ended')
    pidfd = directory = None
    try:
        try:
            # The handle stays tied to this process even if its PID is reused later.
            pidfd = os.pidfd_open(pid, 0)
        except ProcessLookupError:
            raise ProcessLookupError(EXITED)
        directory = open_process(pid)
        poller = select.poll()
        poller.register(pidfd, select.POLLIN)
        # An exited process that isn't reaped yet has lost its executable link:
        # report it as exited before comparing identities.
        if poller.poll(0):
            raise ProcessLookupError(EXITED)
        try:
            if int(stat_fields(directory)[19]) != target['start_ticks']:
                raise ValueError(CHANGED)
            uid, command, executable = identity(directory)
            # The details may have been read without permission to see the
            # executable, and the signal sent as root, which can: compare the
            # executable only when the details showed one.
            if (uid, command) != (target['uid'], target['command']) or (
                    target['executable'] is not None and executable != target['executable']):
                raise ValueError(CHANGED)
        except FileNotFoundError:
            raise ProcessLookupError(EXITED)
        signal.pidfd_send_signal(pidfd, number, None, 0)
        deadline = time.monotonic() + (3 if number == signal.SIGTERM else 2)
        exited = False
        while not exited:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            exited = bool(poller.poll(int(remaining * 1000) + 1))
    finally:
        if directory is not None:
            os.close(directory)
        if pidfd is not None:
            os.close(pidfd)
    return dict(version=1, pid=pid, start_ticks=target['start_ticks'], signal=int(number), exited=exited)


if __name__ == '__main__':
    try:
        request = json.loads(sys.argv[1])
        if request['action'] == 'describe':
            result = describe(request['pid'])
        elif request['action'] == 'signal':
            result = send(request['target'])
        else:
            raise ValueError('Unknown process action')
        print(json.dumps(result, separators=(',', ':')))
    except ProcessLookupError:
        print(EXITED, file=sys.stderr)
        sys.exit(3)
    except PermissionError:
        print('Permission denied. Use End as administrator for processes of other users.', file=sys.stderr)
        sys.exit(4)
    except (KeyError, TypeError, ValueError, IndexError, StopIteration, RuntimeError, OSError) as error:
        print(str(error) or type(error).__name__, file=sys.stderr)
        sys.exit(2)
