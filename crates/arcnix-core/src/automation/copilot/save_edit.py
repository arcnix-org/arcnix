# Saves one approved file edit (Octos M2c; see server_edits.rs), as the account that signed in or, if
# the card said so, as root. Linux, Python 3.6 or later. It never gains a right by itself.
#
# It gets its request on standard input and only once it runs, for root after sudo agreed, so the
# change is in no argument, no log and no file before that. It says how it ended with the key the
# request came with.
#
# The file is replaced in one step or not at all, by a new file that was first given everything the
# old one has and then compared with it. What cannot be carried over for certain is refused before
# anything is replaced: a file with another hard link, special mode bits, inode flags that a new
# file here does not get, any extended attribute but the ones below, and a file system that may not
# show who can open a file. From the step that replaces
# the file on, it says "saved" only for what it read back, and nothing is tried twice or undone.
import base64
import contextlib
import errno
import fcntl
import hashlib
import json
import os
import select
import stat
import struct
import sys
import time

LIMIT = 1024 * 1024
REQUEST_LIMIT = 2 * LIMIT
# How a save ended. server_edits.rs has the same numbers.
SAVED = 0
CONFLICT = 10
HARD_LINKED = 11
ATTRIBUTES = 12
NOT_SAVED = 13
ACCESS_NOT_KEPT = 14
FILE_SYSTEM = 15
UNKNOWN = 20
DIFFERS = 21
ACCESS_DIFFERS = 22

DIRECTORY = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
FILE = os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
# Extended attributes that mean the same on a copy: the access control list, the SELinux label and
# what users noted. Others are tied to the file itself (signatures, capabilities) or unknown here.
ACL = 'system.posix_acl_access'
KEPT = (ACL, 'security.selinux')
# Inode flags that change how a file behaves, without those that only say how it is stored.
FLAGS = (0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40 | 0x80 | 0x4000 | 0x8000
         | 0x100000 | 0x800000 | 0x2000000 | 0x20000000 | 0x40000000)
IMMUTABLE_OR_APPEND = 0x10 | 0x20
# File systems that show every rule about who may open a file as its mode, owner and attributes.
# Network shares and FUSE can have rules of their own that nothing here shows.
FILE_SYSTEMS = (b'ext2', b'ext3', b'ext4', b'xfs', b'btrfs', b'f2fs', b'bcachefs', b'zfs', b'tmpfs', b'overlay')


class Ended(Exception):
    def __init__(self, code):
        super().__init__(code)
        self.code = code


def require(condition, code):
    if not condition:
        raise Ended(code)


def path_parts(path):
    parts = path.encode('utf-8').split(b'/')
    require(parts[0] == b'' and len(parts) >= 2
            and all(part not in (b'', b'.', b'..') and b'\0' not in part for part in parts[1:]), NOT_SAVED)
    return parts[1:]


@contextlib.contextmanager
def closing(fd):
    try:
        yield fd
    finally:
        os.close(fd)


@contextlib.contextmanager
def parent_of(parts):
    """The folder of the file, reached without following any link."""
    fd = os.open('/', DIRECTORY)
    try:
        for name in parts[:-1]:
            child = os.open(name, DIRECTORY, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


def read_whole(fd):
    data = b''
    while len(data) <= LIMIT:
        block = os.pread(fd, 256 * 1024, len(data))
        if not block:
            break
        data += block
    return data


def write_whole(fd, data):
    view = memoryview(data)
    while view:
        view = view[os.write(fd, view):]


def access(info):
    return stat.S_IMODE(info.st_mode), info.st_uid, info.st_gid


def stamp(info):
    """Changes with every write, link, and change of mode, owner or attributes."""
    return (info.st_dev, info.st_ino, info.st_mode, info.st_nlink, info.st_uid, info.st_gid,
            info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def file_system(fd):
    """The type of the mount the file is on, or None."""
    try:
        with open('/proc/self/fdinfo/%d' % fd, 'rb') as lines:
            mount = next(line.split()[1] for line in lines if line.startswith(b'mnt_id:'))
        with open('/proc/self/mountinfo', 'rb') as lines:
            fields = next(fields for fields in map(bytes.split, lines) if fields[0] == mount)
        return fields[fields.index(b'-') + 1]
    except (OSError, StopIteration, ValueError, IndexError):
        return None


def attributes(fd):
    """All that this user is shown. `trusted.*` is shown to root only, and gives nobody access."""
    try:
        names = os.listxattr(fd)
    except OSError as error:
        # Having none and not telling are not the same.
        raise Ended(FILE_SYSTEM) if error.errno in (errno.ENOTSUP, errno.ENOSYS) else error
    return {name: os.getxattr(fd, name) for name in names}


def inode_flags(fd):
    # FS_IOC_GETFLAGS, whose number has the direction bits and the size of a long.
    odd = os.uname().machine.startswith(('ppc', 'mips', 'sparc', 'alpha'))
    request = 2 << (29 if odd else 30) | struct.calcsize('l') << 16 | ord('f') << 8 | 1
    try:
        return struct.unpack('=I', fcntl.ioctl(fd, request, bytes(8))[:4])[0] & FLAGS
    except OSError as error:
        if error.errno in (errno.ENOTTY, errno.ENOTSUP, errno.EINVAL, errno.ENOSYS):
            return None
        raise


def give_everything(output, info, kept):
    """Gives the new file the owner, group, attributes and mode of the old one, and nothing else."""
    os.fchown(output, info.st_uid, info.st_gid)
    # A folder can give its new files an access control list and a label of its own.
    given = attributes(output)
    for name in given:
        if name not in kept:
            os.removexattr(output, name)
    for name, value in kept.items():
        if given.get(name) != value:
            os.setxattr(output, name, value)
    os.fchmod(output, stat.S_IMODE(info.st_mode))


class Save:
    def __init__(self, request, gone):
        self.parts = path_parts(request['path'])
        self.base = request['base']
        self.data = base64.b64decode(request['data'], validate=True)
        self.until = time.monotonic() + request['seconds']
        # What the card said about root: true, false, or null if nobody could tell.
        require(request['root'] in (None, os.geteuid() == 0), NOT_SAVED)
        # Whether nobody waits for the result any more.
        self.gone = gone
        # Whether the file may have been replaced. From then on nothing is "not saved".
        self.replacing = False
        require(len(self.data) <= LIMIT and hashlib.sha256(self.data).hexdigest() == request['hash'], NOT_SAVED)

    def matches(self, info, content):
        base = self.base
        return (access(info) == (base['mode'], base['uid'], base['gid'])
                and info.st_size == len(content) == base['size']
                and info.st_mtime_ns // 1000000000 == base['modified']
                and hashlib.sha256(content).hexdigest() == base['hash'])

    def run(self):
        with parent_of(self.parts) as parent:
            name = self.parts[-1]
            try:
                original = os.open(name, os.O_RDONLY | FILE, dir_fd=parent)
            except OSError as error:
                gone = error.errno in (errno.ENOENT, errno.ELOOP, errno.ENXIO)
                raise Ended(CONFLICT if gone else NOT_SAVED) from None
            with closing(original):
                info = os.fstat(original)
                require(stat.S_ISREG(info.st_mode) and self.matches(info, read_whole(original)), CONFLICT)
                require(file_system(original) in FILE_SYSTEMS, FILE_SYSTEM)
                require(info.st_nlink == 1, HARD_LINKED)
                require(not info.st_mode & (stat.S_ISUID | stat.S_ISGID | stat.S_ISVTX), ATTRIBUTES)
                kept, flags = attributes(original), inode_flags(original)
                require(all(key in KEPT or key.startswith('user.') for key in kept), ATTRIBUTES)
                require(not (flags or 0) & IMMUTABLE_OR_APPEND, ATTRIBUTES)
                with staging(parent) as work:
                    output = os.open('candidate', os.O_RDWR | os.O_CREAT | os.O_EXCL | FILE, 0o600, dir_fd=work)
                    with closing(output):
                        write_whole(output, self.data)
                        try:
                            give_everything(output, info, kept)
                        except OSError:
                            raise Ended(ACCESS_NOT_KEPT) from None
                        os.fsync(output)
                        require(read_whole(output) == self.data, NOT_SAVED)
                        require(access(os.fstat(output)) == access(info) and attributes(output) == kept,
                                ACCESS_NOT_KEPT)
                        require(inode_flags(output) == flags, ATTRIBUTES)
                        self.still_there(parent, name, original, info)
                        self.replace(parent, name, work, info)
            return self.read_back(info, kept, flags)

    def still_there(self, parent, name, original, info):
        """The last look, right before the file is replaced."""
        require(not self.gone() and time.monotonic() < self.until, NOT_SAVED)
        with parent_of(self.parts) as again:
            now, then = os.fstat(again), os.fstat(parent)
            require((now.st_dev, now.st_ino) == (then.st_dev, then.st_ino), CONFLICT)
        content = read_whole(original)
        latest = os.stat(name, dir_fd=parent, follow_symlinks=False)
        require(stamp(latest) == stamp(info) == stamp(os.fstat(original)) and self.matches(info, content), CONFLICT)

    def replace(self, parent, name, work, info):
        self.replacing = True
        try:
            os.replace('candidate', name, src_dir_fd=work, dst_dir_fd=parent)
        except OSError:
            # Refused, for certain only while the old file is still there.
            now = os.stat(name, dir_fd=parent, follow_symlinks=False)
            self.replacing = (now.st_dev, now.st_ino) != (info.st_dev, info.st_ino)
            raise
        try:
            os.fsync(parent)
        except OSError as error:
            if error.errno != errno.EINVAL:
                raise

    def read_back(self, info, kept, flags):
        with parent_of(self.parts) as parent:
            with closing(os.open(self.parts[-1], os.O_RDONLY | FILE, dir_fd=parent)) as saved:
                now = os.fstat(saved)
                if not stat.S_ISREG(now.st_mode) or read_whole(saved) != self.data:
                    return DIFFERS
                same = access(now) == access(info) and attributes(saved) == kept and inode_flags(saved) == flags
                return SAVED if same else ACCESS_DIFFERS


@contextlib.contextmanager
def staging(parent):
    """A folder beside the file that only this user and root can enter, gone afterwards."""
    name = '.arcnix-' + os.urandom(16).hex()
    os.mkdir(name, 0o700, dir_fd=parent)
    fd = os.open(name, DIRECTORY, dir_fd=parent)
    try:
        made = os.fstat(fd)
        require(made.st_uid == os.geteuid() and stat.S_IMODE(made.st_mode) & 0o777 == 0o700
                and not os.listdir(fd), NOT_SAVED)
        yield fd
    finally:
        # Cleaning up never changes how the save ended.
        with contextlib.suppress(OSError):
            os.unlink('candidate', dir_fd=fd)
        with contextlib.suppress(OSError):
            here, there = os.fstat(fd), os.stat(name, dir_fd=parent, follow_symlinks=False)
            if (here.st_dev, here.st_ino) == (there.st_dev, there.st_ino):
                os.rmdir(name, dir_fd=parent)
        os.close(fd)


def save(request, gone=lambda: False):
    attempt = None
    try:
        attempt = Save(request, gone)
        return attempt.run()
    except Ended as ended:
        return UNKNOWN if attempt and attempt.replacing else ended.code
    except Exception:
        # Nothing of the error is told: it could name the file.
        return UNKNOWN if attempt and attempt.replacing else NOT_SAVED


def main(name):
    def say(report):
        os.write(2, ('<%s %s>' % (name, report)).encode())

    client = select.poll()
    for fd in (1, 2):
        client.register(fd, select.POLLERR | select.POLLHUP)
    os.umask(0o077)
    say('ready')
    key = sys.stdin.buffer.readline(256)
    line = sys.stdin.buffer.readline(REQUEST_LIMIT)
    # A request cut short changes nothing.
    if not key.endswith(b'\n') or not line.endswith(b'\n'):
        return 125
    say('started')
    code = save(json.loads(line.decode()), lambda: bool(client.poll(0)))
    say('finished %d %s' % (code, key.strip().decode()))
    # Never 0: that is also what a lost connection looks like.
    return code or 97


if __name__ == '__main__':
    sys.exit(main(sys.argv[1]))
