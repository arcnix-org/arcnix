"""Validate a Caddyfile using the systemd service account and its environment."""
import grp
import os
import pwd
import re
import shlex
import shutil
import subprocess
import sys
import tempfile


def caddy_tool():
    for tool in (shutil.which('caddy'), '/usr/bin/caddy', '/usr/local/bin/caddy', '/snap/bin/caddy'):
        if tool and os.access(tool, os.X_OK): return tool
    raise RuntimeError('Caddy is not installed')

ENV_NAME = re.compile(r'[A-Za-z_][A-Za-z0-9_]*')

def env_file(path):
    # KEY=VALUE lines as systemd reads them, with optional quotes.
    found = {}
    try:
        with open(path, 'rb') as stream: data = stream.read(65536)
    except FileNotFoundError: return found
    for line in data.decode('utf-8', 'replace').splitlines():
        line = line.strip()
        if not line or line[0] in '#;': continue
        name, sep, value = line.partition('=')
        name, value = name.strip(), value.strip()
        if len(value) >= 2 and value[0] == value[-1] and value[0] in '"\'': value = value[1:-1]
        if sep and ENV_NAME.fullmatch(name): found[name] = value
    return found

def unit_environment(unit):
    # The variables systemd gives the service, from Environment= and its
    # EnvironmentFiles=, so {$VAR} placeholders validate as the service sees
    # them.
    found = {}
    shown = subprocess.run(['systemctl', 'show', '--no-pager', '--all', '--property=User,Group,SupplementaryGroups,Environment,EnvironmentFiles', '--', unit],
                               stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, timeout=10)
    shown.check_returncode()
    props = {}
    files = []
    for line in shown.stdout.decode('utf-8', 'replace').splitlines():
        key, _, value = line.partition('=')
        props[key] = value
        if key == 'EnvironmentFiles' and value:
            for path in re.split(r' \(ignore_errors=(?:yes|no)\)(?: |$)', value):
                if path: files.append(path)
        elif key == 'Environment':
            try: items = shlex.split(value)
            except ValueError: items = []
            for item in items:
                name, sep, setting = item.partition('=')
                if sep and ENV_NAME.fullmatch(name): found[name] = setting
    for path in files:
        found.update(env_file(path))
    if 'User' not in props or 'Group' not in props:
        raise RuntimeError('Cannot determine the Caddy service account')
    user = props['User'] or 'root'
    account = pwd.getpwuid(int(user)) if user.isdecimal() else pwd.getpwnam(user)
    def group_id(group):
        return int(group) if group.isdecimal() else grp.getgrnam(group).gr_gid
    gid = group_id(props['Group']) if props['Group'] else account.pw_gid
    groups = set(os.getgrouplist(account.pw_name, gid))
    groups.update(group_id(group) for group in props.get('SupplementaryGroups', '').split())
    return found, account.pw_uid, gid, sorted(groups)

def validate(unit, config, candidate_fd):
    # Validate as a Caddyfile next to the live file, so relative imports
    # resolve as they do for it, with the service's environment. A throwaway
    # home keeps root's validation from creating storage that the caddy user
    # then cannot write.
    home = tempfile.mkdtemp(prefix='arcnix-caddy-check-')
    try:
        variables, uid, gid, groups = unit_environment(unit)
        os.chown(home, uid, gid)
        # Both paths are disposable. Only the Caddy account needs to read the candidate.
        if candidate_fd is not None:
            os.fchmod(candidate_fd, 0o400)
            os.fchown(candidate_fd, uid, gid)
        variables.update({'PATH': '/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:/snap/bin',
                          'HOME': home, 'XDG_DATA_HOME': home, 'XDG_CONFIG_HOME': home})
        argv = [caddy_tool(), 'validate', '--adapter', 'caddyfile', '--config', config]
        def service_account():
            os.setgroups(groups)
            os.setgid(gid)
            os.setuid(uid)
        subprocess.run(argv, stdin=subprocess.DEVNULL, env=variables, preexec_fn=service_account, check=True, timeout=30)
    finally: shutil.rmtree(home, ignore_errors=True)


if __name__ == '__main__':
    validate(sys.argv[1], sys.argv[2], int(sys.argv[3]) if len(sys.argv) > 3 else None)
