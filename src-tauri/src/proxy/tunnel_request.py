"""Read-only lookup or a request to the original guardian. No process signalling here."""
import os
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
    if available(port):
        return 'free'
    sent = False
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET) as client:
            client.settimeout(24 if action == b'!' else 8)
            client.connect('\0codexhub.' + tunnel)
            pid, uid, _ = struct.unpack('3i', client.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if pid != keeper or uid != os.getuid():
                return 'unknown'
            client.sendall(action + key)
            sent = True
            reply = client.recv(32)
    except socket.timeout:
        return 'waiting'
    except OSError:
        return after_close(port, sent and action == b'!')
    if action == b'?' and reply in (b'owned', b'protected'):
        return reply.decode()
    if action == b'!' and reply in (b'live', b'protected', b'waiting'):
        return reply.decode()
    # The control socket may close with the guardian before the reply is delivered.
    if not reply or (action == b'!' and reply == b'sent'):
        return after_close(port, action == b'!')
    return 'unknown'
