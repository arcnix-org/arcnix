"""Archive support for remote_file_admin.py: ZIP and tar.gz creation and
checked extraction. Executed inside that helper's globals (see load_extension),
so it uses its path, staging and ownership helpers."""
import contextlib
import os
import stat
import time


def zip_time(info):
    return min(max(time.localtime(info.st_mtime)[:6], (1980, 1, 1, 0, 0, 0)),
               (2107, 12, 31, 23, 59, 58))


class ZipSink:
    def __init__(self, output):
        import zipfile
        self.zipfile = zipfile
        self.archive = zipfile.ZipFile(output, 'w', zipfile.ZIP_DEFLATED, allowZip64=True)

    def directory(self, relative, info):
        entry = self.zipfile.ZipInfo(relative + '/', zip_time(info))
        entry.external_attr = (stat.S_IFDIR | stat.S_IMODE(info.st_mode) & 0o777) << 16 | 0x10
        self.archive.writestr(entry, b'')

    def file(self, relative, info, blocks):
        entry = self.zipfile.ZipInfo(relative, zip_time(info))
        entry.compress_type = self.zipfile.ZIP_DEFLATED
        entry.external_attr = (stat.S_IFREG | stat.S_IMODE(info.st_mode) & 0o777) << 16
        with self.archive.open(entry, 'w', force_zip64=True) as output:
            for block in blocks:
                output.write(block)

    def close(self):
        self.archive.close()


class BlockReader:
    """A file object over a generator of byte blocks, for tarfile.addfile."""

    def __init__(self, blocks):
        self.blocks, self.pending = blocks, bytearray()

    def read(self, size=-1):
        while size < 0 or len(self.pending) < size:
            block = next(self.blocks, None)
            if block is None:
                break
            self.pending += block
        size = len(self.pending) if size < 0 else min(size, len(self.pending))
        data = bytes(self.pending[:size])
        del self.pending[:size]
        return data


class TarSink:
    def __init__(self, output):
        import tarfile
        self.tarfile = tarfile
        self.archive = tarfile.open(fileobj=output, mode='w:gz', compresslevel=6,
                                    format=tarfile.PAX_FORMAT)

    def entry(self, relative, info, kind):
        entry = self.tarfile.TarInfo(relative)
        entry.type, entry.mode, entry.mtime = kind, stat.S_IMODE(info.st_mode) & 0o777, info.st_mtime
        return entry

    def directory(self, relative, info):
        self.archive.addfile(self.entry(relative, info, self.tarfile.DIRTYPE))

    def file(self, relative, info, blocks):
        entry = self.entry(relative, info, self.tarfile.REGTYPE)
        entry.size = info.st_size
        self.archive.addfile(entry, BlockReader(blocks))

    def close(self):
        self.archive.close()


def archive_format(name):
    lower = name.lower()
    for ext, kind in (('.zip', 'zip'), ('.tar.gz', 'tar'), ('.tgz', 'tar'), ('.tar', 'tar')):
        if lower.endswith(ext) and len(name) > len(ext):
            return kind, name[:-len(ext)]
    raise ValueError(f'Not a ZIP, tar or tar.gz archive: {name!r}')


def member_parts(name):
    """Path components without '.' and empty parts. An empty result is the
    archive root itself ('./', written by `tar -C dir .`)."""
    require('\0' not in name and chr(92) not in name and not name.startswith('/'),
            f'Unsafe archive entry: {name!r}')
    parts = [part for part in name.split('/') if part not in ('', '.')]
    require(len(parts) <= 128, 'Archive paths are too deep')
    require('..' not in parts, f'Unsafe archive entry: {name!r}')
    return parts


def check_links(members, bound):
    """Every link must resolve inside the published folder, following the
    archive's own links (so a chain cannot step outside). `bound` is the
    number of leading components that must stay: 1 when the single top-level
    folder is published as itself, else 0."""
    links = {tuple(m.parts): m.target for m in members if m.kind == 'link'}
    for path, target in links.items():
        outside = f'Archive link points outside the folder: {"/".join(path)!r}'
        stack, pending, hops = list(path[:-1]), [target], 0
        while pending:
            text = pending.pop()
            require(text and '\0' not in text and not text.startswith('/'), outside)
            for index, part in enumerate(text.split('/')):
                if part in ('', '.'):
                    continue
                if part == '..':
                    require(len(stack) > bound, outside)
                    stack.pop()
                    continue
                stack.append(part)
                nested = links.get(tuple(stack))
                if nested is not None:
                    hops += 1
                    require(hops <= 40, f'Archive links form a loop: {"/".join(path)!r}')
                    stack.pop()
                    rest = '/'.join(text.split('/')[index + 1:])
                    if rest:
                        pending.append(rest)
                    pending.append(nested)
                    break


class Member:
    def __init__(self, parts, kind, size=0, mode=0o644, mtime=None, target=None, source=None):
        self.parts, self.kind, self.size, self.mode = parts, kind, size, mode
        self.mtime, self.target, self.source = mtime, target, source


def zip_members(archive):
    members = []
    require(len(archive.infolist()) <= ARCHIVE_ENTRY_LIMIT, 'Archive has too many entries')
    for entry in archive.infolist():
        check_client()
        require(not entry.flag_bits & 1, 'Encrypted ZIP entries are not supported')
        parts = member_parts(entry.orig_filename)
        mode = entry.external_attr >> 16
        if not parts:
            require(entry.is_dir(), f'Unsafe archive entry: {entry.filename!r}')
            continue
        mtime = time.mktime(entry.date_time + (0, 0, -1))
        if stat.S_ISLNK(mode):
            require(entry.file_size <= 4096, 'Archive link target is too long')
            target = archive.read(entry).decode('utf-8')
            members.append(Member(parts, 'link', target=target))
        elif entry.is_dir():
            members.append(Member(parts, 'dir', mode=stat.S_IMODE(mode) or 0o755, mtime=mtime))
        else:
            # Some tools store permission bits without a file type.
            require(stat.S_IFMT(mode) in (0, stat.S_IFREG),
                    f'Unsupported archive entry: {entry.filename!r}')
            members.append(Member(parts, 'file', entry.file_size, stat.S_IMODE(mode) if mode else 0o644,
                                  mtime, source=entry))
    return members


def tar_members(archive):
    members = []
    for entry in archive:
        check_client()
        parts = member_parts(entry.name)
        if not parts:
            require(entry.isdir(), f'Unsafe archive entry: {entry.name!r}')
            continue
        if entry.isdir():
            members.append(Member(parts, 'dir', mode=entry.mode, mtime=entry.mtime))
        elif entry.isreg():
            members.append(Member(parts, 'file', entry.size, entry.mode, entry.mtime, source=entry))
        elif entry.issym():
            members.append(Member(parts, 'link', target=entry.linkname))
        else:
            raise ValueError(f'Unsupported archive entry (hard link, device or FIFO): {entry.name!r}')
        require(len(members) <= ARCHIVE_ENTRY_LIMIT, 'Archive has too many entries')
    return members


def check_members(members):
    require(members, 'The archive is empty')
    require(len(members) <= ARCHIVE_ENTRY_LIMIT, 'Archive has too many entries')
    seen, parents = {}, set()
    for member in members:
        path = tuple(member.parts)
        require(path not in seen, f'Archive entry appears twice: {"/".join(path)!r}')
        seen[path] = member.kind
        parents.update(path[:index] for index in range(1, len(path)))
    for parent in parents:
        require(seen.get(parent, 'dir') == 'dir',
                f'Archive entry is used as a folder: {"/".join(parent)!r}')


def open_parent(root, parts):
    """Walk to parts[:-1] beneath root, creating private folders, never following links."""
    fd = os.dup(root)
    try:
        for name in parts[:-1]:
            with contextlib.suppress(FileExistsError):
                os.mkdir(name, 0o700, dir_fd=fd)
            child = os.open(name, DIRECTORY, dir_fd=fd)
            os.close(fd)
            fd = child
        return fd
    except BaseException:
        os.close(fd)
        raise


def entry_mode(member):
    if USER_MODE:
        return member.mode & 0o777 & ~UMASK
    return 0o700 if member.kind == 'dir' or member.mode & 0o100 else 0o600


def write_member(root, member, read):
    parent = open_parent(root, member.parts)
    try:
        name = member.parts[-1]
        if member.kind == 'dir':
            with contextlib.suppress(FileExistsError):
                os.mkdir(name, 0o700, dir_fd=parent)
        elif member.kind == 'link':
            os.symlink(member.target, name, dir_fd=parent)
            if not USER_MODE:
                os.chown(name, int(os.environ['SUDO_UID']), int(os.environ['SUDO_GID']),
                         dir_fd=parent, follow_symlinks=False)
        else:
            out = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600,
                          dir_fd=parent)
            with os.fdopen(out, 'wb') as output:
                written = 0
                with read(member) as source:
                    while True:
                        check_client()
                        block = source.read(256 * 1024)
                        if not block:
                            break
                        written += len(block)
                        require(written <= member.size, f'Archive entry is larger than recorded: {name!r}')
                        output.write(block)
                require(written == member.size, f'Archive entry is truncated: {name!r}')
                if not USER_MODE:
                    os.fchown(out, int(os.environ['SUDO_UID']), int(os.environ['SUDO_GID']))
                os.fchmod(out, entry_mode(member))
                if member.mtime is not None:
                    os.utime(out, (member.mtime, member.mtime))
    finally:
        os.close(parent)


def finish_folders(root, members):
    """Finalize implicit parents too, so sudo extraction leaves them usable by the SSH user."""
    folders = {}
    for member in members:
        for end in range(1, len(member.parts)):
            folders.setdefault(tuple(member.parts[:end]), None)
        if member.kind == 'dir':
            folders[tuple(member.parts)] = member
    for parts, member in sorted(folders.items(), key=lambda item: -len(item[0])):
        check_client()
        parent = open_parent(root, parts)
        try:
            fd = os.open(parts[-1], DIRECTORY, dir_fd=parent)
            try:
                if member is None:
                    set_folder_mode(fd)
                else:
                    if not USER_MODE:
                        os.fchown(fd, int(os.environ['SUDO_UID']), int(os.environ['SUDO_GID']))
                    os.fchmod(fd, entry_mode(member) | 0o700)
            finally:
                os.close(fd)
        finally:
            os.close(parent)


def set_folder_mode(fd):
    if not USER_MODE:
        os.fchown(fd, int(os.environ['SUDO_UID']), int(os.environ['SUDO_GID']))
    os.fchmod(fd, (0o777 & ~UMASK) if USER_MODE else 0o700)


def extract(source, info, work, dest):
    """Extract the archive at source = (parent fd, name) into work/'candidate'.

    Every entry is checked before anything is written. A single top-level
    folder or file is published as itself; anything else is wrapped in a
    folder named after the archive. Returns (stem, ext) for publish().
    """
    import tarfile
    import zipfile
    kind, stem = archive_format(source[1])
    fd = open_source(source[0], source[1], info)
    try:
        with os.fdopen(fd, 'rb') as stream:
            require(stamp(os.fstat(fd)) == stamp(info), 'Archive changed')
            if kind == 'zip':
                archive = zipfile.ZipFile(stream)
                members = zip_members(archive)
            else:
                with tarfile.open(fileobj=stream, mode='r|*') as listing:
                    members = tar_members(listing)
            check_members(members)
            space = os.statvfs(dest)
            require(sum(m.size for m in members) <= space.f_bavail * space.f_frsize,
                    'Not enough free space to extract the archive')
            tops = {m.parts[0] for m in members}
            top = next(iter(tops)) if len(tops) == 1 else None
            top_kind = next((m.kind for m in members if m.parts == [top]), 'dir') if top else None
            single = top_kind in ('dir', 'file')
            check_links(members, 1 if top_kind == 'dir' else 0)
            for member in members:
                member.parts = ['candidate'] + (member.parts[1:] if single else member.parts)
            if top_kind != 'file':
                os.mkdir('candidate', 0o700, dir_fd=work)
            if kind == 'zip':
                for member in members:
                    write_member(work, member, lambda m: archive.open(m.source))
                archive.close()
            else:
                # Second streaming pass: write regular files as they arrive.
                files = {m.source.name: m for m in members if m.kind == 'file'}
                stream.seek(0)
                with tarfile.open(fileobj=stream, mode='r|*') as archive:
                    for entry in archive:
                        check_client()
                        member = files.pop(entry.name, None)
                        if member is not None:
                            write_member(work, member,
                                         lambda m: contextlib.closing(archive.extractfile(entry)))
                require(not files, 'Archive changed while extracting')
                for member in members:
                    if member.kind != 'file':
                        write_member(work, member, None)
            require(stamp(os.fstat(fd)) == stamp(info), 'Archive changed while extracting')
    except (OSError, ValueError):
        raise
    except Exception as error:  # zipfile, tarfile, zlib, lzma and struct report damage variously
        raise ValueError(f'The archive is damaged or unsupported: {error!r}') from error
    finish_folders(work, members)
    if top_kind == 'file' and top.rfind('.') > 0:
        base, extension = top.rsplit('.', 1)
        return base, '.' + extension
    return (top if single else stem), ''
