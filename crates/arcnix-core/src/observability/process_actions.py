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


SSH_DAEMONS = ('sshd', 'sshd-session', 'dropbear')
ZOMBIE = 'The process has already exited; it stays listed until its parent process collects it'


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
    """The SSH daemon process of the connection running this helper: its
    nearest sshd or dropbear ancestor (the listening daemon is further up)."""
    mine = ancestry(os.getpid())
    for pid, name in mine:
        if name in SSH_DAEMONS:
            return pid
    # The walk stopped at a process it can't read (a hidepid mount hides the
    # root-owned connection process): that process serves the connection.
    if mine:
        entry = parent_and_name(mine[-1][0])
        if entry is not None and entry[0] > 1:
            return entry[0]
    return None


def account_uid():
    """The account Arcnix signs in as, also when this runs through sudo."""
    try:
        return int(os.environ.get('SUDO_UID', os.getuid()))
    except ValueError:
        return os.getuid()


def serves_ssh(pid):
    """Whether `pid` serves an SSH session that ending it would cut off: the
    SFTP server or a terminal of the connection running this helper, or a
    terminal login of this account (Arcnix's terminals use their own
    connections). Commands run without a terminal, and programs started from
    a shell, can still be ended."""
    try:
        directory = os.open(PROC + '/' + str(pid), os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW)
    except OSError:
        return False
    try:
        fields = stat_fields(directory)
        parent, terminal = int(fields[1]), int(fields[4])
        name = text_at(directory, 'comm', 1024).rstrip('\n')
        owner = os.fstat(directory).st_uid
    except (OSError, ValueError, IndexError):
        return False
    finally:
        os.close(directory)
    if parent == connection_sshd() and (name == 'sftp-server' or terminal != 0):
        return True
    if terminal == 0 or owner != account_uid():
        return False
    daemon = parent_and_name(parent)
    return daemon is not None and daemon[1] in SSH_DAEMONS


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
    return pid == 1 or pid in session_chain() or serves_ssh(pid)


def quote(word):
    """One argument for bash or zsh. Printable UTF-8 uses plain POSIX quoting;
    anything else uses $'...' escapes, so a copied line keeps the exact bytes."""
    try:
        text = word.decode('utf-8')
        if text.isprintable():
            return shlex.quote(text)
    except UnicodeDecodeError:
        pass
    out = []
    for c in word.decode('utf-8', 'surrogateescape'):
        code = ord(c)
        if 0xDC80 <= code <= 0xDCFF:
            out.append('\\x%02x' % (code - 0xDC00))
        elif c in '\\\'':
            out.append('\\' + c)
        elif c.isprintable():
            out.append(c)
        else:
            # Each UTF-8 byte as \xHH: \u depends on the shell's locale.
            out.extend('\\x%02x' % byte for byte in c.encode('utf-8'))
    return "$'" + ''.join(out) + "'"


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
        words = raw.rstrip(b'\0').split(b'\0') if raw else []
        # Quoted like a shell would need it, so a copied line keeps its arguments.
        line = visible(' '.join(quote(word) for word in words), COMMAND_LINE_LIMIT)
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
        # Kernels before 4.2 cut the file at one page, mid-argument: a page
        # without its final NUL is incomplete. (A short line may lack it too,
        # when a process rewrites its title.)
        command_line_truncated=len(raw) >= 65536 or (len(raw) >= 4095 and not raw.endswith(b'\0'))
        or line.endswith('…'),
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
        raise ValueError('The system, the active connection and SSH sessions cannot be ended')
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
            # Exited. A zombie stays listed until its parent collects it.
            try:
                if stat_fields(directory)[0] == 'Z':
                    raise ValueError(ZOMBIE)
            except (OSError, IndexError):
                pass
            raise ProcessLookupError(EXITED)
        try:
            fields = stat_fields(directory)
            if int(fields[19]) != target['start_ticks']:
                raise ValueError(CHANGED)
            uid, command, executable = identity(directory)
            # The details may have been read without permission to see the
            # executable, and the signal sent as root, which can: compare the
            # executable only when the details showed one.
            if (uid, command) != (target['uid'], target['command']) or (
                    target['executable'] is not None and executable != target['executable']):
                # It may have exited just now, losing its executable link.
                if poller.poll(0):
                    raise ProcessLookupError(EXITED)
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
