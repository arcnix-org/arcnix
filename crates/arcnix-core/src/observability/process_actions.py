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
SHELLS = ('sh', 'bash', 'zsh', 'fish', 'dash', 'ash', 'ksh', 'mksh', 'oksh', 'yash', 'tcsh', 'csh',
          'nu', 'xonsh', 'elvish', 'pwsh')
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


def account_uid():
    """The account Arcnix signs in as, also when this runs through sudo."""
    try:
        return int(os.environ.get('SUDO_UID', os.getuid()))
    except ValueError:
        return os.getuid()


def facts(pid):
    """(parent, terminal, name, real uid, interactive) of `pid`, or None when
    it can't be read. `interactive` is whether it is a login shell (argv[0]
    starting with '-', as an SSH daemon starts for a terminal session) or a
    shell started with -i (Arcnix's terminals opened in a folder)."""
    try:
        directory = os.open(PROC + '/' + str(pid), os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC | os.O_NOFOLLOW)
    except OSError:
        return None
    try:
        fields = stat_fields(directory)
        status = text_at(directory, 'status', 16384).splitlines()
        uid = int(next(line.split()[1] for line in status if line.startswith('Uid:')))
        name = text_at(directory, 'comm', 1024).rstrip('\n')
        words = read_at(directory, 'cmdline', 4096).rstrip(b'\0').split(b'\0')
        # Exactly `<shell> -i`, as Arcnix runs it: other programs' -i flags
        # (`ssh -t host grep -i …`) don't count.
        interactive = words[0].startswith(b'-') or (name in SHELLS and words[1:] == [b'-i'])
        return int(fields[1]), int(fields[4]), name, uid, interactive
    except (OSError, ValueError, IndexError, StopIteration):
        return None
    finally:
        os.close(directory)


def hidden_daemon(pid):
    """Whether `pid`'s parent can't be read though it isn't init: a hidepid
    mount hides a root-owned SSH daemon (Dropbear) from the account."""
    entry = parent_and_name(pid)
    return entry is not None and entry[0] > 1 and parent_and_name(entry[0]) is None


def sftp_sessions(account):
    """The SFTP servers of this account under an SSH daemon, with the
    processes between each and its daemon (a login shell such as fish runs
    `$SHELL -c sftp-server` without exec'ing it)."""
    found = set()
    try:
        entries = os.listdir(PROC)
    except OSError:
        return found
    for entry in entries:
        if not entry.isdigit():
            continue
        pid = int(entry)
        named = parent_and_name(pid)
        if named is None or named[1] != 'sftp-server':
            continue
        known = facts(pid)
        if known is None or known[3] != account:
            continue
        chain = []
        for ancestor, name in ancestry(pid):
            if name in SSH_DAEMONS:
                found.update(chain)
                break
            chain.append(ancestor)
        else:
            if chain and hidden_daemon(chain[-1]):
                found.update(chain)
    return found


def serves_ssh(pid):
    """Whether ending `pid` would cut off an SSH session: an SFTP server of
    this account (Arcnix's file connections), or a terminal login of this
    account (Arcnix's terminals use their own connections). Commands run
    without a terminal, `ssh -t host command`, and programs started from a
    shell can still be ended."""
    known = facts(pid)
    if known is None:
        return False
    parent, terminal, _, uid, interactive = known
    account = account_uid()
    if uid != account:
        return False
    if terminal != 0 and interactive:
        daemon = parent_and_name(parent)
        return daemon is not None and daemon[1] in SSH_DAEMONS or hidden_daemon(pid)
    return pid in sftp_sessions(account)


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
        terminated = raw[:-1] if raw.endswith(b'\0') else raw
        words = terminated.split(b'\0') if raw else []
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
