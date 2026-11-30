"""Permission and ownership changes for remote_file_admin.py, optionally
recursive. Executed inside that helper's globals (see load_extension), so it
uses its path walking, snapshot and heartbeat helpers.

Links are never followed or changed, entries on other filesystems are not
entered, and top-level folders are refused for recursive or ownership
changes."""
import os
import stat

PERMISSION_LIMIT = 1000000
DEPTH_LIMIT = 128
# Kernel and device trees are never changed recursively.
VIRTUAL_TREES = ('proc', 'sys', 'dev', 'run')
PROC_FD = os.path.isdir('/proc/self/fd')
WHO = {'u': 0o4700, 'g': 0o2070, 'o': 0o1007, 'a': 0o7777}
PERMS = {'r': 0o444, 'w': 0o222, 'x': 0o111, 's': 0o6000, 't': 0o1000}


def parse_symbolic(expression):
    require(0 < len(expression) <= 200, 'Enter a symbolic mode such as u+x or go-w')
    clauses = []
    for clause in expression.split(','):
        who = ''
        while len(who) < len(clause) and clause[len(who)] in 'ugoa':
            who += clause[len(who)]
        rest, actions = clause[len(who):], []
        require(rest, f'Invalid symbolic mode: {clause!r}')
        while rest:
            require(rest[0] in '+-=', f'Invalid symbolic mode: {clause!r}')
            op, rest = rest[0], rest[1:]
            perms = ''
            while rest and rest[0] in 'rwxXst':
                perms, rest = perms + rest[0], rest[1:]
            actions.append((op, perms))
        clauses.append((who or 'a', actions))
    return clauses


def apply_symbolic(mode, directory, clauses):
    for who, actions in clauses:
        mask = 0
        for name in who:
            mask |= WHO[name]
        for op, perms in actions:
            bits = 0
            for perm in perms:
                if perm == 'X':
                    if directory or mode & 0o111:
                        bits |= 0o111
                else:
                    bits |= PERMS[perm]
            bits &= mask
            if op == '+':
                mode |= bits
            elif op == '-':
                mode &= ~bits
            else:
                # Like chmod, '=' keeps a folder's set-id bits unless 's' is given.
                keep = mode & 0o6000 & mask if directory and 's' not in perms else 0
                mode = (mode & ~mask) | bits | keep
    return mode & 0o7777


def account(value, lookup, kind):
    """A user or group name or number resolved on this server; -1 keeps it."""
    if value is None:
        return -1
    if value.isdigit():
        number = int(value)
        require(number < 2**32 - 1, f'Invalid {kind} id: {value!r}')
        return number
    try:
        return lookup(value)
    except KeyError:
        raise ValueError(f'Unknown {kind} on this server: {value!r}') from None


class Entry:
    """A checked handle on one directory entry. On Linux an O_PATH descriptor
    pins the inode, and changes go through /proc/self/fd so a link swapped in
    after the check cannot redirect them. As root without /proc the change
    fails closed; elsewhere it uses the no-follow calls of the platform."""

    def __init__(self, parent, name, info):
        self.parent, self.name, self.fd = parent, name, None
        if hasattr(os, 'O_PATH') or hasattr(os, 'O_EVTONLY') or not USER_MODE:
            flags = getattr(os, 'O_PATH', getattr(os, 'O_EVTONLY', os.O_RDONLY | os.O_NONBLOCK))
            self.fd = os.open(name, flags | os.O_NOFOLLOW, dir_fd=parent)
            now = os.fstat(self.fd)
            if identity(now)[:2] != identity(info)[:2] or stat.S_IFMT(now.st_mode) != stat.S_IFMT(info.st_mode):
                os.close(self.fd)
                raise ValueError(f'Entry changed: {name!r}')

    def close(self):
        if self.fd is not None:
            os.close(self.fd)

    def stat(self):
        if self.fd is not None:
            return os.fstat(self.fd)
        return os.stat(self.name, dir_fd=self.parent, follow_symlinks=False)

    def mount_id(self):
        if self.fd is not None and PROC_FD and hasattr(os, 'O_PATH'):
            with open(f'/proc/self/fdinfo/{self.fd}') as details:
                for line in details:
                    if line.startswith('mnt_id:'):
                        return int(line.split()[1])
            raise ValueError('Cannot determine the mount of the selected item')

    def pinned(self):
        if PROC_FD:
            return f'/proc/self/fd/{self.fd}'
        require(USER_MODE, 'Changing permissions as administrator requires /proc on this server')
        return None

    def chown(self, uid, gid):
        if self.fd is not None and not hasattr(os, 'O_PATH'):
            os.fchown(self.fd, uid, gid)
        elif self.fd is not None and self.pinned():
            os.chown(self.pinned(), uid, gid)
        else:
            # lchown never follows a link; the SSH user cannot gain anything here.
            os.chown(self.name, uid, gid, dir_fd=self.parent, follow_symlinks=False)

    def chmod(self, mode):
        if self.fd is not None and not hasattr(os, 'O_PATH'):
            os.fchmod(self.fd, mode)
        elif self.fd is not None and self.pinned():
            os.chmod(self.pinned(), mode)
        else:
            os.chmod(self.name, mode, dir_fd=self.parent, follow_symlinks=False)


def change_permissions(targets, change, preview):
    import grp
    import pwd
    require(1 <= len(targets) <= 1000, 'Invalid file selection')
    recursive = bool(change['recursive'])
    modes = change['modes']
    kind = modes['kind']
    require(kind in ('keep', 'set', 'symbolic'), 'Invalid permission change')
    clauses = parse_symbolic(modes['expression']) if kind == 'symbolic' else None
    uid = account(change.get('owner'), lambda name: pwd.getpwnam(name).pw_uid, 'user')
    gid = account(change.get('group'), lambda name: grp.getgrnam(name).gr_gid, 'group')
    owning = uid != -1 or gid != -1
    require(kind != 'keep' or owning, 'Nothing to change')
    counts = {'files': 0, 'folders': 0, 'skipped': 0}

    def new_mode(current, directory):
        if kind == 'symbolic':
            return apply_symbolic(current, directory, clauses)
        if kind == 'set':
            value = modes['folder' if directory else 'file']
            require(value is None or 0 <= value <= 0o7777, 'Invalid mode')
            return value
        return None

    def visit(parent, name, info, depth, device, mount):
        check_client()
        require(sum(counts.values()) < PERMISSION_LIMIT and depth <= DEPTH_LIMIT,
                'The selection has too many items to change at once')
        directory = stat.S_ISDIR(info.st_mode)
        if (info.st_dev != device or not (directory or stat.S_ISREG(info.st_mode))
                or (not directory and info.st_nlink > 1)):
            # A mount or hard link can refer to data outside the selection.
            counts['skipped'] += 1
            return
        entry = Entry(parent, name, info)
        try:
            current_mount = entry.mount_id() if recursive else None
            if depth and current_mount != mount:
                counts['skipped'] += 1
                return
            counts['folders' if directory else 'files'] += 1
            if directory and recursive:
                # Open the pinned directory itself where Linux exposes its descriptor.
                path = entry.pinned() if entry.fd is not None and PROC_FD and hasattr(os, 'O_PATH') else None
                fd = os.open(path, os.O_DIRECTORY) if path else os.open(name, DIRECTORY, dir_fd=parent)
                try:
                    require(identity(os.fstat(fd))[:2] == identity(info)[:2], f'Folder changed: {name!r}')
                    with os.scandir(fd) as children:
                        for child in children:
                            visit(fd, child.name, child.stat(follow_symlinks=False), depth + 1, device, current_mount)
                finally:
                    os.close(fd)
            if preview:
                return
            # Apply directory changes after visiting children. Cancellation or
            # a failed child must never leave a temporary permission grant.
            current = entry.stat()
            require(directory or current.st_nlink == 1, f'Entry changed: {name!r}')
            if owning:
                entry.chown(uid, gid)
            mode = new_mode(stat.S_IMODE(entry.stat().st_mode), directory)
            if mode is not None:
                entry.chmod(mode)
        finally:
            entry.close()

    paths = [target['path'].rstrip('/') for target in targets]
    for target, path in zip(targets, paths):
        # A selection inside another selected folder is already covered.
        if recursive and any(path.startswith(other + '/') for other in paths if other != path):
            continue
        parts = path_parts(target['path'])
        if recursive or owning:
            require(len(parts) >= 2, f'Refusing to change a top-level folder: {target["path"]!r}')
        if recursive:
            require(parts[0] not in VIRTUAL_TREES,
                    f'Refusing to change a system folder recursively: {target["path"]!r}')
        with parent_directory(parts) as (fd, name):
            info = metadata(fd, name)
            require((stat.S_ISDIR(info.st_mode) if target['directory'] else stat.S_ISREG(info.st_mode))
                    and (target['directory'] or info.st_size == target['size'])
                    and (target.get('modified') is None or mtime(info) == target['modified']),
                    f'Selection changed; reopen Properties: {name!r}')
            visit(fd, name, info, 0, info.st_dev, None)
    return counts
