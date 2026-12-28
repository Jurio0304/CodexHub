"""Lifetime of one authenticated ssh -R. No files, shell commands or per-heartbeat probes."""
import hmac
import json
import os
from pathlib import Path
import platform
import pwd
import re
import secrets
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
CONFIRM_TTL = 90
REQUEST = b'CONNECT auth.openai.com:443 HTTP/1.1\r\nHost: auth.openai.com:443\r\n\r\n'


def require(ok):
    if not ok:
        raise ValueError('unverified')


def socket_rows(port):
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
                yield addr, fields[3], int(fields[7]), int(fields[9]), fields[2]


def sockets(port):
    for row in socket_rows(port):
        yield row[:4]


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


def manual_clients(port, expected):
    # Pin each accepted socket, including its peer. Queues and byte counts can change.
    listeners, clients = [], set()
    for addr, state, uid, inode, peer in socket_rows(port):
        if state == '0A':
            listeners.append((addr, uid, inode))
        elif state not in ('08', '06'):
            if state != '01' or inode <= 0:
                return None  # A transitioning or unaccepted socket has no stable identity.
            require(addr == '0100007F' and uid == expected['uid'] and inode != expected['inode'])
            clients.add((addr, uid, inode, peer))
    require(listeners == [('0100007F', expected['uid'], expected['inode'])])
    return clients


def process(pid, uid, children):
    d = PROC / str(pid)
    st = (d / 'stat').read_bytes().rsplit(b') ', 1)[1].split()
    require(pid > 1 and st[0] in (b'R', b'S') and int(st[4]) == 0)
    ids = next(line for line in (d / 'status').read_text().splitlines() if line.startswith('Uid:'))
    require(ids.split()[1:] == [str(uid)] * 4)
    require((d / 'task' / str(pid) / 'children').read_text().split() == children)
    return int(st[1]), int(st[19]), (d / 'comm').read_text().strip()


def session_scope(parent, uid):
    # Hybrid hosts list v1 controllers and one unified hierarchy in the same file.
    lines = (PROC / str(parent) / 'cgroup').read_text().splitlines()
    unified = [line[3:] for line in lines if line.startswith('0::')]
    require(len(unified) == 1)
    scope = unified[0]
    require(re.fullmatch(r'/user\.slice/user-%d\.slice/session-[0-9]+\.scope' % uid, scope))
    roots = (CGROUP, CGROUP / 'unified')
    found = [root for root in roots if (root / scope[1:] / 'cgroup.procs').exists()]
    require(len(found) == 1 and found[0] == roots[int(len(lines) > 1)])
    return scope, found[0]


def diag_listeners(family):
    # Request the same TCP LISTEN dump from Linux that newer ss versions display.
    # Validate every frame through NLMSG_DONE. A truncated dump cannot prove uniqueness.
    seq = os.getpid()
    req = struct.pack('=BBBBI', family, socket.IPPROTO_TCP, 0, 0, 1 << 10) + bytes(48)
    deadline = time.monotonic() + 2
    with socket.socket(socket.AF_NETLINK, socket.SOCK_RAW, 4) as net:  # NETLINK_SOCK_DIAG
        net.bind((0, 0))
        net.sendto(struct.pack('=IHHII', 16 + len(req), 20, 0x301, seq, 0) + req, (0, 0))
        while True:
            remaining = deadline - time.monotonic()
            require(remaining > 0)
            net.settimeout(remaining)
            buf, _, flags, peer = net.recvmsg(262144)
            require(buf and peer == (0, 0) and not (flags & socket.MSG_TRUNC))
            pos = 0
            while pos < len(buf):
                require(pos + 16 <= len(buf))
                size, kind, fl, reply_seq, _ = struct.unpack_from('=IHHII', buf, pos)
                require(reply_seq == seq and size >= 16 and pos + size <= len(buf) and not (fl & 0x10))
                msg = buf[pos + 16:pos + size]
                pos += (size + 3) & ~3
                if kind == 3:  # NLMSG_DONE
                    require(pos == len(buf) and (not msg or msg == bytes(4)))
                    return
                require(kind == 20 and len(msg) >= 72 and msg[0] == family and msg[1] == 10)
                uid, inode = struct.unpack_from('=II', msg, 64)
                port = struct.unpack_from('!H', msg, 4)[0]
                addr = socket.inet_ntop(family, msg[8:12 if family == socket.AF_INET else 24])
                attrs = {}
                offset = 72
                while offset < len(msg):
                    require(offset + 4 <= len(msg))
                    length, attr = struct.unpack_from('=HH', msg, offset)
                    require(length >= 4 and offset + length <= len(msg))
                    if attr == 21:  # INET_DIAG_CGROUP_ID
                        require(attr not in attrs and length == 12)
                        attrs[attr] = msg[offset + 4:offset + length]
                    offset += (length + 3) & ~3
                require(offset == len(msg))
                yield addr, port, uid, inode, attrs


def listener_scope(port, uid, inode, parent):
    # A missing ss field permits a kernel lookup. Conflicting evidence always vetoes release.
    scope, root = session_scope(parent, uid)
    ss = next((p for p in ('/usr/bin/ss', '/usr/sbin/ss', '/bin/ss', '/sbin/ss')
               if os.path.isfile(p)), None)
    if ss:
        out = subprocess.check_output([ss, '-Hlnte'], timeout=2, stderr=subprocess.DEVNULL,
                                      env={'LC_ALL': 'C', 'PATH': '/usr/sbin:/usr/bin:/sbin:/bin'})
        rows = [line.split() for line in out.decode('ascii', 'replace').splitlines()]
        matches = [row for row in rows if 'ino:%d' % inode in row]
        require(len(matches) == 1 and matches[0][0] == 'LISTEN' and
                matches[0][3] == '127.0.0.1:%d' % port and 'uid:%d' % uid in matches[0])
        if any(token.startswith('cgroup:') for row in rows for token in row):
            require([row for row in rows if 'cgroup:' + scope in row] == matches)
            return scope
    group_id = (root / scope[1:]).stat().st_ino
    require(group_id > 0)
    listeners = []
    for family in (socket.AF_INET, socket.AF_INET6):
        for addr, number, owner, ino, attrs in diag_listeners(family):
            require(len(attrs.get(21, b'')) == 8)
            if int.from_bytes(attrs[21], sys.byteorder) == group_id:
                listeners.append((addr, number, owner, ino))
    require(listeners == [('127.0.0.1', port, uid, inode)])
    return scope


def linux_pidfd(parent):
    # CPython before 3.9 lacks pidfd wrappers. Use only the Linux x86-64 syscall ABI.
    import ctypes
    require(sys.platform == 'linux' and platform.machine() == 'x86_64' and struct.calcsize('P') == 8)
    syscall = ctypes.CDLL(None, use_errno=True).syscall
    syscall.restype = ctypes.c_long
    fd = syscall(434, ctypes.c_int(parent), ctypes.c_uint(0))  # pidfd_open
    require(fd >= 0)

    def send_signal(handle, sig):
        require(handle == fd and sig == signal.SIGTERM)
        require(syscall(424, ctypes.c_int(fd), ctypes.c_int(sig),  # pidfd_send_signal
                        ctypes.c_void_p(), ctypes.c_uint(0)) == 0)

    return fd, send_signal


def pin_parent(parent):
    if callable(getattr(os, 'pidfd_open', None)) and callable(getattr(signal, 'pidfd_send_signal', None)):
        # A failed native operation (including permission denial) must never be retried by syscall.
        return os.pidfd_open(parent), signal.pidfd_send_signal
    return linux_pidfd(parent)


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
    current_scope, root = session_scope(parent, uid)
    require(current_scope == scope)
    members = (root / scope[1:] / 'cgroup.procs').read_text().split()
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
        self.preview = None
        self.last = time.monotonic()
        self.initial = snapshot(port)
        # Pin only our own unprivileged sshd parent. Never accept a PID from a request.
        self.fd, self.send_signal = pin_parent(self.initial['parent'])
        require(self.matches())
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
        return self.terminate()

    def terminate(self):
        self.spent = True
        self.send_signal(self.fd, signal.SIGTERM)
        return b'sent'

    def manual(self, action, conn):
        # Manual approval is scoped to this guardian and never changes its automatic policy.
        allowed = expires = None
        if action != b'P':
            if not self.preview or not hmac.compare_digest(action[1:], self.preview[0]):
                return b'changed'
            _, expires, allowed = self.preview
        self.preview = None  # Consume a matching confirmation even if a later check vetoes it.
        now = time.monotonic()
        if self.spent or (expires is not None and now >= expires):
            return b'changed'
        if now - self.last < GRACE:
            return b'waiting'
        # Two silent challenges, with identity and client checks before, between and after.
        for step in range(3):
            if pending(0):
                return b'waiting'
            if not self.matches():
                return b'unknown'
            clients = manual_clients(self.port, self.initial)
            if clients is None or (allowed is not None and not clients.issubset(allowed)):
                return b'changed'
            allowed = clients
            if step == 2:
                break
            if not silent(self.port):
                return b'live'
            if pending(0.6):
                return b'waiting'
        # A lost requester, a fresh heartbeat or SSH EOF invalidates both steps.
        if os.getppid() != self.initial['parent'] or select.select([conn], [], [], 0)[0] or pending(0):
            return b'waiting'
        now = time.monotonic()
        if action == b'P':
            nonce = secrets.token_hex(16).encode()
            self.preview = (nonce, now + CONFIRM_TTL, allowed)
            return b'ready:%s:%d:%d' % (nonce, len(allowed), int(now - self.last))
        if now >= expires:
            return b'changed'
        return self.terminate()

    def serve(self):
        conn, _ = self.control.accept()
        with conn:
            conn.settimeout(1)
            _, uid, _ = struct.unpack('3i', conn.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            require(uid == os.getuid() and self.key is not None)
            # One byte past the longest frame rejects oversized SEQPACKET messages.
            message = conn.recv(98)
            action = message[:-64]
            require(hmac.compare_digest(message[-64:], self.key))
            if action == b'P' or re.fullmatch(b'F[0-9a-f]{32}', action):
                try:
                    reply = self.manual(action, conn)
                except Exception:
                    reply = b'unknown'
            else:
                require(action in (b'?', b'!') and self.matches())
                if action == b'?':
                    reply = b'owned' if self.enabled else b'protected'
                else:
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
                self.preview = None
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
