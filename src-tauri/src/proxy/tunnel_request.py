"""Read-only lookup or a request to the original guardian. No process signalling here."""
import os
import re
import socket
import struct
import time


def available(port):
    with socket.socket() as probe:
        probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            probe.bind(('127.0.0.1', port))
            return True
        except OSError:
            return False


def after_close(port, requested):
    # A watchdog can finish between the worker's bind check and this read-only lookup.
    # A missing guardian never grants ownership, even if its SSH listener lingers.
    for _ in range(15 if requested else 5):
        if available(port):
            return 'free'
        time.sleep(0.2)
    return 'waiting' if requested else 'unknown'


def request(port, keeper, tunnel, key, action):
    manual = action == b'P' or bool(re.fullmatch(b'F[0-9a-f]{32}', action))
    if not manual and action not in (b'?', b'!'):
        return 'unknown'
    # Include any legacy protocol lookup in the same budget, leaving time to verify the bind.
    deadline = time.monotonic() + 27 if manual else None
    return exchange(port, keeper, tunnel, key, action, deadline)


def exchange(port, keeper, tunnel, key, action, deadline):
    if available(port):
        return 'free'
    release = action == b'!' or action.startswith(b'F')
    sent = False

    def limit(client):
        if deadline is not None:
            left = deadline - time.monotonic()
            if left <= 0:
                raise socket.timeout()
            client.settimeout(left)

    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as client:
            if deadline is None:
                client.settimeout(24 if action == b'!' else 8)
            limit(client)
            client.connect('\0codexhub.' + tunnel)
            pid, uid, _ = struct.unpack('3i', client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if pid != keeper or uid != os.getuid():
                return 'unknown'
            limit(client)
            client.sendall(action + key)
            sent = True
            limit(client)
            reply = client.recv(80)
    except socket.timeout:
        if sent and action.startswith(b'F'):
            return after_close(port, True)
        return 'waiting'
    except OSError:
        if not sent or action != b'P':
            return after_close(port, sent and release)
        reply = b''
    if action == b'?' and reply in (b'owned', b'protected'):
        return reply.decode()
    if action == b'!' and reply in (b'live', b'protected', b'waiting'):
        return reply.decode()
    if action == b'P':
        if re.fullmatch(b'ready:[0-9a-f]{32}:[0-9]{1,10}:[0-9]{1,10}', reply):
            return reply.decode()
        if not reply:
            # Older keepers close unknown requests. Confirm ownership before reporting this.
            owner = exchange(port, keeper, tunnel, key, b'?', deadline)
            return 'unsupported' if owner in ('owned', 'protected') else owner
    if action not in (b'?', b'!') and reply in (b'live', b'waiting', b'changed', b'unknown'):
        return reply.decode()
    # The control socket may close with the guardian before the reply is delivered.
    if not reply or (release and reply == b'sent'):
        return after_close(port, release)
    return 'unknown'
