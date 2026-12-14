"""Remote Linux transaction, sent over SSH stdin. Only constant status codes leave the host."""
import hashlib
import hmac
import os
from pathlib import Path
import re
import signal
import socket
import stat
import subprocess
import tempfile
import time

HOME = Path(os.environ['HOME'])
HUB = HOME / '.codex-hub'
SHARED = HUB / 'env'
PRIVATE = HUB / 'proxy.env'
LAUNCHER = HOME / '.local/bin/codex'
HEADER = b'# CodexHub scoped proxy v1 '
PAUSED = b'# CodexHub paused login proxy v1: '
BYPASS = b'localhost,127.0.0.1,::1'
LEGACY = b'http://127.0.0.1:17892'
ASSIGN = re.compile(rb"""[ \t]*(?:export[ \t]+)?(https?_proxy|all_proxy|no_proxy)=(['"]?)(.*?)\2[ \t]*(?:\r?\n)?""", re.I)
RECORD = re.compile(re.escape(HEADER) + rb'([0-9a-f]{64})\nHTTPS_PROXY=http://codexhub:([0-9a-f]{64})@127\.0\.0\.1:([1-9][0-9]{3,4})\nNO_PROXY=' + re.escape(BYPASS) + rb'\n')


def fail(code):
    print('CODEXHUB_PROXY=' + code)
    raise SystemExit(1)


def read(path):
    # Never follow an arbitrary file, pipe or hard link into the backup transaction.
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        return None
    with os.fdopen(fd, 'rb') as f:
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or
                info.st_nlink != 1 or info.st_size > 1024 * 1024 or
                (path == PRIVATE and stat.S_IMODE(info.st_mode) != 0o600)):
            fail('unsafe')
        return f.read()


def assignments(lines):
    for i, line in enumerate(lines):
        m = ASSIGN.fullmatch(line)
        if m:
            yield i, m[1].lower(), m[3].rstrip(b'/') if m[1].lower() != b'no_proxy' else m[3]


def available(port):
    if port == 0:
        return True
    with socket.socket() as s:
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            s.bind(('127.0.0.1', port))
            return True
        except OSError:
            return False


def login_launcher():
    shell = os.environ.get('SHELL') or '/bin/sh'
    return (os.path.isabs(shell) and LAUNCHER.is_file() and os.access(LAUNCHER, os.X_OK)
            and subprocess.run([shell, '-lc', 'test "$(command -v codex)" = "$HOME/.local/bin/codex"'],
                               stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL, timeout=10).returncode == 0)


def write_new(path, data):
    with path.open('xb') as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())


def commit(changes):
    # Stage both files on the same filesystem, retaining every original for recovery.
    if not changes:
        return 'unchanged'
    folder = Path(tempfile.mkdtemp(prefix=time.strftime('proxy-backup-%Y%m%d-%H%M%S-'), dir=HUB))
    for path, old, new in changes:
        if old is not None:
            write_new(folder / path.name, old)
        if new is not None:
            write_new(folder / (path.name + '.new'), new)

    def interrupt(*_):
        raise InterruptedError()

    signals = (signal.SIGHUP, signal.SIGINT, signal.SIGTERM)
    for sig in signals:
        signal.signal(sig, interrupt)
    armed = []
    try:
        for path, old, new in changes:
            if read(path) != old:
                fail('conflict')
            armed.append((path, old, new))
            if new is None:
                os.replace(path, folder / (path.name + '.retired'))
            else:
                os.replace(folder / (path.name + '.new'), path)
        if any(read(path) != new for path, _, new in changes):
            fail('conflict')
    except BaseException:
        for sig in signals:
            signal.signal(sig, signal.SIG_IGN)
        for path, old, new in reversed(armed):
            if read(path) != new:
                continue
            if old is None:
                os.replace(path, folder / (path.name + '.failed'))
            else:
                restore = folder / (path.name + '.rollback')
                write_new(restore, old)
                os.replace(restore, path)
        raise
    return 'changed'


def transaction(action, port, token):
    os.umask(0o077)
    if HUB.is_symlink() or (HUB.exists() and (not HUB.is_dir() or HUB.stat().st_uid != os.getuid()
                                            or HUB.stat().st_mode & 0o022)):
        fail('unsafe')
    shared = read(SHARED)
    private = read(PRIVATE)
    managed = RECORD.fullmatch(private) if private is not None else None
    if private is not None and (not managed or not 1024 <= int(managed[3]) <= 65535):
        fail('unsafe')
    if managed and action != 'inspect' and not hmac.compare_digest(managed[2], token):
        fail('owner')
    lines = (shared or b'').splitlines(keepends=True)
    active = list(assignments(lines))
    legacy = [i for i, key, val in active if key != b'no_proxy' and val == LEGACY]
    if action == 'inspect':
        with socket.socket() as probe:
            probe.settimeout(1)
            # A new authenticated tunnel may reuse the old port.
            listening = not (managed and int(managed[3]) == 17892) and probe.connect_ex(('127.0.0.1', 17892)) == 0
        flags = (bool(managed), bool(legacy), listening, available(port), login_launcher())
        return 'inspect:' + ''.join('1' if flag else '0' for flag in flags)

    # Keep paused lines in place so a profile update can edit unrelated values.
    paused = {i: line[len(PAUSED):] for i, line in enumerate(lines) if line.startswith(PAUSED)}
    digest = hashlib.sha256(b''.join(paused.values())).hexdigest().encode('ascii')
    if managed:
        if not hmac.compare_digest(managed[1], digest):
            fail('conflict')
        names = {key for _, key, _ in assignments(paused.values())}
        if any(key in names for _, key, _ in active):
            fail('conflict')
    elif paused:
        fail('conflict')

    if action == 'restore':
        if not managed:
            return 'unchanged'
        for i, original in paused.items():
            lines[i] = original
        new_private = None
    else:
        if not login_launcher():
            fail('launcher')
        if any(key != b'no_proxy' and val != LEGACY for _, key, val in active):
            fail('conflict')
        if managed and legacy:
            fail('conflict')
        if legacy:
            if any(k == b'no_proxy' and v == BYPASS for _, k, v in active) and any(
                    k == b'no_proxy' and v != BYPASS for _, k, v in active):
                fail('conflict')
            for i, key, val in active:
                if i in legacy or (key == b'no_proxy' and val == BYPASS):
                    paused[i] = lines[i]
                    lines[i] = PAUSED + lines[i]
            digest = hashlib.sha256(b''.join(paused.values())).hexdigest().encode('ascii')
        # Reuse the runtime's canonical launcher, capture/rollback rules and version floor.
        if LAUNCHER.is_symlink() or not HUB.is_dir() or stat.S_IMODE(HUB.stat().st_mode) != 0o700:
            return 'reconcile'
        with LAUNCHER.open('rb') as f:
            launcher = f.read(16384)
            if (not launcher.startswith(b'#!/bin/sh\n# CodexHub managed launcher: ') or
                    b'\n# CodexHub scoped proxy v1\n' not in launcher):
                return 'reconcile'
        new_private = (HEADER + digest + b'\nHTTPS_PROXY=http://codexhub:' + token
                       + b'@127.0.0.1:' + str(port).encode('ascii') + b'\nNO_PROXY=' + BYPASS + b'\n')

    new_shared = b''.join(lines) if shared is not None else None
    changes = [(PRIVATE, private, new_private), (SHARED, shared, new_shared)]
    if action == 'restore':
        changes.reverse()
    return commit([(p, old, new) for p, old, new in changes if old != new])
