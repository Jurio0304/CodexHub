"""Lifetime of one authenticated ssh -R. No files, shell commands or per-heartbeat probes."""
import hmac
import json
import os
from pathlib import Path
import pwd
import re
import select
import signal
import socket
import struct
import subprocess
import sys
import time

PROC = Path('/proc')
CGROUP = Path('/sys/fs/cgroup')
DEADLINE = 120
RECHECK = 45
# A reconnect can prove the old local child has exited. Allow normal SSH teardown first.
GRACE = 10
REQUEST = b'CONNECT auth.openai.com:443 HTTP/1.1\r\nHost: auth.openai.com:443\r\n\r\n'


def require(ok):
    if not ok:
        raise ValueError('unverified')


def sockets(port):
    for name in ('tcp', 'tcp6'):
        path = PROC / 'net' / name
        if name == 'tcp6' and not path.exists():
            continue
        rows = path.read_text().splitlines()
        require(rows and 'local_address' in rows[0])
        for row in rows[1:]:
            fields = row.split()
            addr, number = fields[1].split(':')
            if int(number, 16) == port:
                yield addr, fields[3], int(fields[7]), int(fields[9])


def loopback(port):
    addresses = [a for a, state, _, _ in sockets(port) if state == '0A']
    return '0100007F' in addresses and all(
        a in ('0100007F', '00000000000000000000000001000000') for a in addresses)


def idle(port, expected):
    # Any live or transitioning client vetoes cleanup. CLOSE_WAIT and TIME_WAIT have no reader.
    rows = list(sockets(port))
    listeners = [s for s in rows if s[1] == '0A']
    return (listeners == [('0100007F', '0A', expected['uid'], expected['inode'])] and
            all(state in ('0A', '08', '06') for _, state, _, _ in rows))


def process(pid, uid, children):
    d = PROC / str(pid)
    st = (d / 'stat').read_bytes().rsplit(b') ', 1)[1].split()
    require(pid > 1 and st[0] in (b'R', b'S') and int(st[4]) == 0)
    ids = next(line for line in (d / 'status').read_text().splitlines() if line.startswith('Uid:'))
    require(ids.split()[1:] == [str(uid)] * 4)
    require((d / 'task' / str(pid) / 'children').read_text().split() == children)
    return int(st[1]), int(st[19]), (d / 'comm').read_text().strip()


def listener_scope(port, uid, inode, parent):
    # An unprivileged SSH user often cannot read sshd's /proc/PID/fd. The listener must
    # belong to the same dedicated login scope, never merely the same uid or address.
    group = (PROC / str(parent) / 'cgroup').read_text().strip()
    require(re.fullmatch(r'0::/user\.slice/user-%d\.slice/session-[0-9]+\.scope' % uid, group))
    scope = group[3:]
    ss = next(p for p in ('/usr/bin/ss', '/usr/sbin/ss', '/bin/ss', '/sbin/ss') if os.path.isfile(p))
    out = subprocess.check_output([ss, '-Hlnte'], timeout=2, stderr=subprocess.DEVNULL,
                                  env={'LC_ALL': 'C', 'PATH': '/usr/sbin:/usr/bin:/sbin:/bin'})
    rows = [s.split() for s in out.decode('ascii', 'replace').splitlines()
            if 'cgroup:' + scope in s.split()]
    require(len(rows) == 1 and rows[0][0] == 'LISTEN' and rows[0][3] == '127.0.0.1:%d' % port)
    require('uid:%d' % uid in rows[0] and 'ino:%d' % inode in rows[0])
    return scope


def snapshot(port):
    uid, parent, keeper = os.getuid(), os.getppid(), os.getpid()
    require(uid > 0 and parent > 1 and not os.isatty(0))
    listeners = [s for s in sockets(port) if s[1] == '0A']
    require(len(listeners) == 1 and listeners[0][:3] == ('0100007F', '0A', uid))
    inode = listeners[0][3]
    require(inode > 0)
    scope = listener_scope(port, uid, inode, parent)
    priv, start, name = process(parent, uid, [str(keeper)])
    require(name in ('sshd', 'sshd-session'))
    user = pwd.getpwuid(uid).pw_name
    title = (PROC / str(parent) / 'cmdline').read_bytes().rstrip(b' \0')
    require(title in [(name + ': ' + user + suffix).encode() for suffix in ('', '@notty')])
    _, priv_start, priv_name = process(priv, 0, [str(parent)])
    require(priv_name in ('sshd', 'sshd-session'))
    ppid, born, program = process(keeper, uid, [])
    require(ppid == parent and program.startswith('python3'))
    members = (CGROUP / scope[1:] / 'cgroup.procs').read_text().split()
    require(sorted(map(int, members)) == sorted((priv, parent, keeper)))
    return dict(boot=(PROC / 'sys/kernel/random/boot_id').read_text().strip(),
                uid=uid, parent=parent, start=start, priv=priv, priv_start=priv_start,
                keeper=keeper, born=born, scope=scope, inode=inode, port=port)


def silent(port):
    # Probe only the local Basic challenge, never a credential or upstream availability.
    # Only a receive timeout after a successful connect + write counts as silence.
    with socket.create_connection(('127.0.0.1', port), timeout=1.5) as sock:
        sock.sendall(REQUEST)
        try:
            sock.recv(1)
        except socket.timeout:
            return True
        return False


def pending(seconds):
    return bool(select.select([0], [], [], seconds)[0])


class Guard:
    def __init__(self, port, tunnel):
        self.port = port
        self.enabled = self.spent = False
        self.key = None
        self.last = time.monotonic()
        self.initial = snapshot(port)
        # Pin only our own unprivileged sshd parent. Never accept a PID from a request.
        self.fd = os.pidfd_open(self.initial['parent'])
        require(hasattr(signal, 'pidfd_send_signal') and self.matches())
        self.control = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        self.control.bind('\0codexhub.' + tunnel)
        self.control.listen(2)

    def matches(self):
        return (os.getppid() == self.initial['parent'] and
                not select.select([self.fd], [], [], 0)[0] and snapshot(self.port) == self.initial)

    def release(self, reconnect):
        if not self.enabled or self.key is None or self.spent:
            return b'protected'
        due = self.last + (GRACE if reconnect else DEADLINE)
        remaining = due - time.monotonic()
        if reconnect and remaining > 0 and pending(remaining):
            return b'waiting'
        if time.monotonic() < due:
            return b'waiting'
        # Recheck after both challenges. Even one heartbeat, EOF or a fresh client vetoes TERM.
        for _ in range(2):
            if pending(0) or not self.matches() or not idle(self.port, self.initial):
                return b'waiting'
            if not silent(self.port):
                return b'live'
            if pending(0.6):
                return b'waiting'
        if (not self.matches() or not idle(self.port, self.initial) or
                os.getppid() != self.initial['parent'] or pending(0)):
            return b'waiting'
        self.spent = True
        signal.pidfd_send_signal(self.fd, signal.SIGTERM)
        return b'sent'

    def serve(self):
        conn, _ = self.control.accept()
        with conn:
            conn.settimeout(1)
            _, uid, _ = struct.unpack('3i', conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require(uid == os.getuid() and self.key is not None)
            message = conn.recv(66)
            require(len(message) == 65 and hmac.compare_digest(message[1:], self.key))
            require(self.matches())
            if message[:1] == b'?':
                reply = b'owned' if self.enabled else b'protected'
            else:
                require(message[:1] == b'!')
                reply = self.release(True)
            conn.sendall(reply)

    def run(self):
        print('CODEXHUB_FORWARD_READY ' + json.dumps(self.initial, separators=(',', ':')), flush=True)
        # Arm only after the desktop has verified this particular relay and persisted its receipt.
        key = b''
        while len(key) < 64:
            chunk = os.read(0, 64 - len(key))
            if not chunk:
                return
            key += chunk
        if not re.fullmatch(b'[0-9a-f]{64}', key):
            return
        self.key = key
        retry = 0
        while True:
            due = max(self.last + DEADLINE, retry) if self.enabled and not self.spent else None
            delay = max(0, due - time.monotonic()) if due is not None else None
            ready, _, _ = select.select([0, self.control], [], [], delay)
            if 0 in ready:
                pulse = os.read(0, 256)
                if not pulse or pulse.strip(b'01'):
                    return
                self.enabled = pulse[-1:] == b'1'
                self.last = time.monotonic()
                retry = 0
                continue
            try:
                if self.control in ready:
                    self.serve()
                else:
                    retry = time.monotonic() + RECHECK
                    self.release(False)
            except Exception:
                # A missing capability, a changed process or a failed check never authorizes TERM.
                continue


def main(port, tunnel):
    if not loopback(port):
        sys.exit(1)
    try:
        guard = Guard(port, tunnel)
    except Exception:
        # Retain ordinary authenticated forwarding on older/restricted Linux hosts.
        print('CODEXHUB_FORWARD_READY', flush=True)
        sys.stdin.buffer.read(1)
        return
    guard.run()
