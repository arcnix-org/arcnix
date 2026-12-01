"""Read-only Caddy facts for Arcnix: each Caddy on the server, installed on the
server itself or running in a Docker container, with its state and Caddyfile.

Runs as the SSH account. Containers are read with the docker command, which
needs the account to be allowed to use Docker."""
import concurrent.futures
import datetime
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess

FILE_LIMIT = 128 * 1024
CONTAINER_LIMIT = 20
DEFAULT_CONFIG = '/etc/caddy/Caddyfile'
# Where packages put the Caddyfile, when the service doesn't name one.
HOST_CONFIGS = (DEFAULT_CONFIG, '/var/snap/caddy/common/Caddyfile')


def run(argv, timeout=10, limit=FILE_LIMIT * 2, stdin=None):
    try:
        done = subprocess.run(argv, input=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                              stdin=None if stdin is not None else subprocess.DEVNULL, timeout=timeout)
    except (OSError, subprocess.SubprocessError):
        return None
    done.stdout = done.stdout[:limit]
    return done


def decode(data):
    if len(data) > FILE_LIMIT:
        return None, 'large'
    try:
        text = data.decode('utf-8')
    except UnicodeDecodeError:
        return None, 'encoding'
    if '\0' in text:
        return None, 'encoding'
    return text, ''


def read_file(path):
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_CLOEXEC)
    except FileNotFoundError:
        return None, 'missing'
    except PermissionError:
        return None, 'permission'
    except OSError:
        return None, 'unreadable'
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            return None, 'unreadable'
        data = os.read(fd, FILE_LIMIT + 1)
    finally:
        os.close(fd)
    return decode(data)


def version_line(done):
    if done is None or done.returncode != 0:
        return ''
    line = done.stdout.decode('utf-8', 'replace').strip().split('\n')[0]
    # "v2.8.4 h1:..." -> "2.8.4"
    return line.split()[0].lstrip('v') if line else ''


def config_option(argv):
    """The file Caddy was told to read and the adapter, from `caddy run`."""
    path, adapter = '', ''
    for index, part in enumerate(argv):
        for flag in ('--config', '--adapter'):
            value = None
            if part == flag and index + 1 < len(argv):
                value = argv[index + 1]
            elif part.startswith(flag + '='):
                value = part[len(flag) + 1:]
            if value is not None:
                if flag == '--config':
                    path = value
                else:
                    adapter = value
    return path, adapter


def caddyfile(path, adapter):
    """Whether Caddy reads `path` as a Caddyfile."""
    if adapter:
        return adapter == 'caddyfile'
    name = os.path.basename(path)
    return name.startswith('Caddyfile') or name.endswith('.caddyfile')


def service():
    """The systemd unit that runs Caddy on the server, and its start command."""
    units = ['caddy.service']
    listed = run(['systemctl', 'list-units', '--all', '--plain', '--no-legend', '--no-pager', 'snap.caddy*.service'])
    if listed is not None and listed.returncode == 0:
        units += [line.split()[0] for line in listed.stdout.decode('utf-8', 'replace').splitlines() if line.split()]
    for unit in units:
        shown = run(['systemctl', 'show', '--no-pager', '--property=LoadState,ActiveState,SubState,UnitFileState,WorkingDirectory,ExecStart', '--', unit])
        if shown is None or shown.returncode != 0:
            continue
        values = {}
        for line in shown.stdout.decode('utf-8', 'replace').splitlines():
            key, _, value = line.partition('=')
            values[key] = value
        if values.get('LoadState') != 'loaded':
            continue
        argv = []
        match = re.search(r'argv\[\]=([^;]*)', values.get('ExecStart', ''))
        if match:
            argv = match.group(1).split()
        path, _ = config_option(argv)
        if path and not os.path.isabs(path) and path != '-':
            base = values.get('WorkingDirectory') or '/'
            if os.path.isabs(base):
                argv += ['--config', os.path.normpath(os.path.join(base, path))]
        return {
            'unit': unit,
            'active': values.get('ActiveState', ''),
            'sub': values.get('SubState', ''),
            'enabled': values.get('UnitFileState', ''),
        }, argv
    return None, []


def host():
    tool = shutil.which('caddy') or next((p for p in ('/usr/bin/caddy', '/usr/local/bin/caddy', '/snap/bin/caddy')
                                          if os.access(p, os.X_OK)), '')
    unit, argv = service()
    if not tool and unit is None:
        return None
    path, adapter = config_option(argv)
    if not path:
        path = next((p for p in HOST_CONFIGS if os.path.exists(p)), DEFAULT_CONFIG)
    text, error = read_file(path) if caddyfile(path, adapter) else (None, 'adapter')
    return {
        'version': version_line(run([tool, 'version'])) if tool else '',
        'service': unit,
        'docker': None,
        'config': {'path': path, 'target': path, 'text': text, 'error': error},
    }


def docker_cli():
    for candidate in (shutil.which('docker'), '/snap/bin/docker'):
        if candidate and os.access(candidate, os.X_OK):
            return candidate
    return ''


def command_of(details):
    return [details.get('Path') or ''] + list(details.get('Args') or [])


def is_caddy(details):
    image = (details.get('Config') or {}).get('Image') or ''
    name = image.split('@')[0].rsplit('/', 1)[-1].split(':')[0]
    return 'caddy' in name.lower() or any(os.path.basename(part) == 'caddy' for part in command_of(details))


def started(value):
    # Docker reports nanoseconds, which older Pythons cannot parse.
    match = re.match(r'(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d)(?:\.\d+)?(Z|[+-]\d\d:\d\d)?$', value or '')
    if not match or match.group(1).startswith('0001'):
        return None
    zone = match.group(2) or 'Z'
    moment = datetime.datetime.fromisoformat(match.group(1) + ('+00:00' if zone == 'Z' else zone))
    return max(0, int((datetime.datetime.now(datetime.timezone.utc) - moment).total_seconds()))


def mapped(mounts, path):
    """The server file that a path in the container comes from, and whether
    the file itself is the mount."""
    for mount in sorted(mounts, key=lambda m: len(m['dst']), reverse=True):
        dst = mount['dst'].rstrip('/')
        if path == dst:
            return mount['src'], True
        if path.startswith(dst + '/'):
            return mount['src'].rstrip('/') + path[len(dst):], False
    return '', False


def container(docker, details):
    state = details.get('State') or {}
    config = details.get('Config') or {}
    labels = config.get('Labels') or {}
    running = bool(state.get('Running'))
    identifier = details.get('Id', '')
    argv = command_of(details)
    path, adapter = config_option(argv)
    path = os.path.normpath(os.path.join(config.get('WorkingDir') or '/', path or 'Caddyfile'))
    mounts = [{'src': m.get('Source', ''), 'dst': m.get('Destination', ''), 'type': m.get('Type', '')}
              for m in details.get('Mounts') or []
              if m.get('Type') in ('bind', 'volume') and m.get('Source') and m.get('Destination', '').startswith('/')]
    target, whole = mapped(mounts, path)
    text, error = None, ''
    if not caddyfile(path, adapter):
        error = 'adapter'
    elif target:
        text, error = read_file(target)
    elif running:
        # Inside the image: readable, not changeable.
        shown = run([docker, 'exec', identifier, 'cat', '--', path], limit=FILE_LIMIT + 1)
        if shown is not None and shown.returncode == 0:
            text, error = decode(shown.stdout)
        else:
            error = 'unreadable'
    else:
        error = 'stopped'
    version = version_line(run([docker, 'exec', identifier, 'caddy', 'version'])) if running else ''
    ports = []
    for port, bindings in sorted(((details.get('NetworkSettings') or {}).get('Ports') or {}).items()):
        for binding in bindings or []:
            if binding.get('HostPort'):
                ports.append(binding['HostPort'] + ':' + port)
    # An Arcnix Compose project: its manifest and the digest of its Compose
    # file, so the app can offer to mount the Caddyfile from the folder.
    directory = labels.get('com.docker.compose.project.working_dir', '')
    manifest, compose = '', ''
    if directory.startswith('/') and not target:
        text_manifest, _ = read_file(os.path.join(directory, 'arcnix.json'))
        try:
            with open(os.path.join(directory, 'compose.yaml'), 'rb') as stream:
                compose = hashlib.sha256(stream.read(FILE_LIMIT)).hexdigest()
        except OSError:
            compose = ''
        manifest = (text_manifest or '')[:4096]
    return {
        'version': version,
        'service': None,
        'docker': {
            'id': identifier,
            'name': (details.get('Name') or '').lstrip('/'),
            'image': config.get('Image') or '',
            'state': state.get('Status') or '',
            'uptime': started(state.get('StartedAt')) if running else None,
            'restart': ((details.get('HostConfig') or {}).get('RestartPolicy') or {}).get('Name') or '',
            'project': labels.get('com.docker.compose.project', ''),
            'service': labels.get('com.docker.compose.service', ''),
            'directory': labels.get('com.docker.compose.project.working_dir', ''),
            'ports': sorted(set(ports))[:16],
            'mounted': bool(target),
            'whole': whole,
            'manifest': manifest,
            'compose_sha256': compose,
        },
        'config': {'path': path, 'target': target, 'text': text, 'error': error},
    }


def containers():
    docker = docker_cli()
    if not docker:
        return [], ''
    listed = run([docker, 'ps', '-a', '--no-trunc', '--format', '{{.ID}}'])
    if listed is None:
        return [], 'unavailable'
    if listed.returncode != 0:
        denied = b'permission denied' in listed.stderr.lower()
        return [], 'permission' if denied else 'unavailable'
    ids = [i for i in listed.stdout.decode().split() if re.fullmatch(r'[0-9a-f]{64}', i)][:200]
    if not ids:
        return [], ''
    inspected = run([docker, 'inspect', '--', *ids], timeout=15, limit=8 * 1024 * 1024)
    if inspected is None or inspected.returncode != 0:
        return [], 'unavailable'
    found = [d for d in json.loads(inspected.stdout) if is_caddy(d)]
    found.sort(key=lambda d: (not (d.get('State') or {}).get('Running'), d.get('Name', '')))
    chosen = found[:CONTAINER_LIMIT]
    if not chosen:
        return [], ''
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(10, len(chosen))) as pool:
        return list(pool.map(lambda d: container(docker, d), chosen)), ''


def main():
    instances = []
    server = host()
    if server is not None:
        instances.append(server)
    found, docker_error = containers()
    instances.extend(found)
    print(json.dumps({'version': 1, 'instances': instances, 'docker_error': docker_error}, ensure_ascii=False))


if __name__ == '__main__':
    main()
