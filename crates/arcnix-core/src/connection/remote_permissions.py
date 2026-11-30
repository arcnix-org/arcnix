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
        if hasattr(os, 'O_PATH'):
            self.fd = os.open(name, os.O_PATH | os.O_NOFOLLOW, dir_fd=parent)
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

    def pinned(self):
        if PROC_FD:
            return f'/proc/self/fd/{self.fd}'
        require(USER_MODE, 'Changing permissions as administrator requires /proc on this server')
        return None

    def chown(self, uid, gid):
        if self.fd is not None and self.pinned():
            os.chown(self.pinned(), uid, gid)
        else:
            # lchown never follows a link; the SSH user cannot gain anything here.
            os.chown(self.name, uid, gid, dir_fd=self.parent, follow_symlinks=False)

    def chmod(self, mode):
        if self.fd is None:
            os.chmod(self.name, mode, dir_fd=self.parent, follow_symlinks=False)
        elif self.pinned():
            os.chmod(self.pinned(), mode)
        else:
            os.chmod(self.name, mode, dir_fd=self.parent)  # user mode only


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

    def visit(parent, name, info, depth, device):
        check_client()
        require(sum(counts.values()) < PERMISSION_LIMIT and depth <= DEPTH_LIMIT,
                'The selection has too many items to change at once')
        directory = stat.S_ISDIR(info.st_mode)
        if not (directory or stat.S_ISREG(info.st_mode)):
            counts['skipped'] += 1  # links, devices, sockets, FIFOs
            return
        if owning and not USER_MODE and not directory and info.st_nlink > 1:
            # A hard link may lead outside the selection; root never chowns it.
            counts['skipped'] += 1
            return
        counts['folders' if directory else 'files'] += 1
        descend = directory and recursive and info.st_dev == device
        mode = None
        if not preview:
            entry = Entry(parent, name, info)
            try:
                if owning:
                    entry.chown(uid, gid)
                # Computed after chown, which clears set-id bits on files.
                mode = new_mode(stat.S_IMODE(entry.stat().st_mode), directory)
                if mode is not None:
                    # Keep a folder usable until its contents are changed.
                    entry.chmod(mode | 0o700 if descend else mode)
            finally:
                entry.close()
        if descend:
            fd = os.open(name, DIRECTORY, dir_fd=parent)
            try:
                require(identity(os.fstat(fd))[:2] == identity(info)[:2], f'Folder changed: {name!r}')
                with os.scandir(fd) as entries:
                    children = [(entry.name, entry.stat(follow_symlinks=False)) for entry in entries]
                for child, child_info in children:
                    visit(fd, child, child_info, depth + 1, device)
            finally:
                os.close(fd)
            if mode is not None and mode & 0o700 != 0o700:
                entry = Entry(parent, name, info)
                try:
                    entry.chmod(mode)
                finally:
                    entry.close()
        elif directory and recursive:
            counts['skipped'] += 1  # another filesystem is mounted here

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
                    and (target['directory'] or info.st_size == target['size']),
                    f'Selection changed; reopen Properties: {name!r}')
            visit(fd, name, info, 0, info.st_dev)
    return counts
