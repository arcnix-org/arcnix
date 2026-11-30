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
        return int(value)
    try:
        return lookup(value)
    except KeyError:
        raise ValueError(f'Unknown {kind} on this server: {value!r}') from None


def set_mode(parent, name, info, mode):
    """chmod without following a link swapped in after the entry was read."""
    if hasattr(os, 'O_PATH'):
        fd = os.open(name, os.O_PATH | os.O_NOFOLLOW, dir_fd=parent)
        try:
            now = os.fstat(fd)
            require((now.st_dev, now.st_ino) == (info.st_dev, info.st_ino)
                    and not stat.S_ISLNK(now.st_mode), f'Entry changed: {name!r}')
            try:
                os.chmod(f'/proc/self/fd/{fd}', mode)
                return
            except FileNotFoundError:
                pass  # no /proc: fall back to the checked name
        finally:
            os.close(fd)
        os.chmod(name, mode, dir_fd=parent)
    else:
        os.chmod(name, mode, dir_fd=parent, follow_symlinks=False)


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

    def new_mode(info, directory):
        current = stat.S_IMODE(info.st_mode)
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
        counts['folders' if directory else 'files'] += 1
        mode = new_mode(info, directory)
        descend = directory and recursive and info.st_dev == device
        if not preview:
            if owning:
                os.chown(name, uid, gid, dir_fd=parent, follow_symlinks=False)
            if mode is not None and descend and mode & 0o700 != 0o700:
                # Keep the folder usable until its contents are changed.
                set_mode(parent, name, info, mode | 0o700)
            elif mode is not None:
                set_mode(parent, name, info, mode)
        if descend:
            fd = os.open(name, DIRECTORY, dir_fd=parent)
            try:
                require((os.fstat(fd).st_dev, os.fstat(fd).st_ino) == (info.st_dev, info.st_ino),
                        f'Folder changed: {name!r}')
                with os.scandir(fd) as entries:
                    children = [(entry.name, entry.stat(follow_symlinks=False)) for entry in entries]
                for child, child_info in children:
                    visit(fd, child, child_info, depth + 1, device)
            finally:
                os.close(fd)
            if not preview and mode is not None and mode & 0o700 != 0o700:
                set_mode(parent, name, info, mode)
        elif directory and recursive:
            counts['skipped'] += 1  # another filesystem is mounted here

    for target in targets:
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
