"""Offline safety checks for the exact Python programs shipped over SSH."""
import ctypes
import importlib.util
from pathlib import Path
import platform
import struct
import sys
import types
import unittest
from unittest.mock import MagicMock, Mock, patch

BASE = Path(__file__).resolve().parents[1] / 'src-tauri' / 'src' / 'proxy'


def load(name):
    spec = importlib.util.spec_from_file_location(name, BASE / (name + '.py'))
    module = importlib.util.module_from_spec(spec)
    with patch.dict(sys.modules, pwd=types.SimpleNamespace()):
        spec.loader.exec_module(module)
    return module


guard = load('tunnel_guard')
client = load('tunnel_request')
SCOPE = '/user.slice/user-1003.slice/session-445.scope'
KEY = b'f' * 64
PORT = 17892
CGID = 0x100000007  # Catch accidental truncation of the kernel's 64-bit cgroup ID.


class Safety(unittest.TestCase):
    def replace(self, module, name, value):
        p = patch.object(module, name, value, create=True)
        self.addCleanup(p.stop)
        return p.start()

    def setUp(self):
        # Never access real /proc, socket endpoints, pidfds or the signal implementation.
        self.files = {}
        self.libc = self.replace(ctypes, 'CDLL', Mock(side_effect=AssertionError('unexpected libc call')))
        self.replace(guard, 'PROC', Path('fixture-proc'))
        self.replace(guard, 'CGROUP', Path('fixture-cgroup'))
        self.replace(Path, 'read_bytes', lambda p: self.files[p.as_posix()].encode())
        self.replace(Path, 'read_text', lambda p: self.files[p.as_posix()])
        self.replace(Path, 'exists', lambda p: p.as_posix() in self.files)
        def stat(path):
            if path.as_posix() + '/cgroup.procs' not in self.files:
                raise FileNotFoundError(path)
            return types.SimpleNamespace(st_ino=CGID)
        self.replace(Path, 'stat', stat)
        self.replace(guard, 'os', Mock())
        guard.os.getuid.return_value = 1003
        guard.os.getppid.return_value = 202
        guard.os.getpid.return_value = 203
        guard.os.isatty.return_value = False
        guard.os.pidfd_open.return_value = 321
        guard.os.path.isfile.return_value = True
        guard.pwd.getpwuid = lambda uid: types.SimpleNamespace(pw_name='fixture')
        self.replace(guard, 'socket', MagicMock())
        guard.socket.timeout = TimeoutError
        guard.socket.AF_INET, guard.socket.AF_INET6 = 2, 10
        guard.socket.AF_NETLINK, guard.socket.IPPROTO_TCP, guard.socket.MSG_TRUNC = 16, 6, 32
        self.replace(guard, 'signal', Mock())
        self.replace(guard, 'select', Mock())
        self.replace(guard, 'time', Mock())
        self.replace(guard, 'subprocess', Mock())
        self.replace(client, 'os', guard.os)
        self.replace(client, 'socket', guard.socket)
        self.replace(client, 'time', guard.time)
        guard.time.monotonic.return_value = 0
        guard.select.select.return_value = ([], [], [])
        guard.subprocess.check_output.return_value = (
            'LISTEN 0 128 127.0.0.1:17892 0.0.0.0:* uid:1003 ino:1755 sk:101 cgroup:' + SCOPE + ' <->\n').encode()
        for pid, parent, uid, name, child in [(201, 8, 0, 'sshd', '202'),
                                               (202, 201, 1003, 'sshd', '203'),
                                               (203, 202, 1003, 'python3', '')]:
            d = 'fixture-proc/%d/' % pid
            self.files[d + 'stat'] = '%d (%s) S %d 1 1 0 ' % (pid, name, parent) + '0 ' * 14 + str(pid * 10)
            self.files[d + 'status'] = 'Uid: ' + ('%d ' % uid) * 4
            self.files[d + 'comm'] = name
            self.files[d + 'task/%d/children' % pid] = child
        self.files['fixture-proc/202/cgroup'] = '0::' + SCOPE
        self.files['fixture-proc/202/cmdline'] = 'sshd: fixture@notty\0'
        self.files['fixture-cgroup' + SCOPE + '/cgroup.procs'] = '201\n202\n203\n'
        self.files['fixture-proc/sys/kernel/random/boot_id'] = 'fixture-boot'
        self.row = ' 0: 0100007F:45E4 00000000:0000 0A 0:0 0:0 0 1003 0 1755\n'
        self.client = ' 1: 0100007F:45E4 0100007F:BE12 01 0:BC 0:0 0 1003 0 2099\n'
        self.files['fixture-proc/net/tcp'] = 'sl local_address\n' + self.row
        self.assertEqual(int('45E4', 16), PORT)
        self.guard = guard.Guard(PORT, 'a' * 32)
        self.guard.key = KEY
        self.guard.enabled = True
        guard.time.monotonic.return_value = guard.DEADLINE
        self.real_silent = guard.silent
        self.probe = self.replace(guard, 'silent', Mock(return_value=True))
        self.sent = guard.signal.pidfd_send_signal

    def command(self, action, key=KEY, uid=1003):
        peer = MagicMock()
        peer.getsockopt.return_value = struct.pack('3i', 405, uid, 0)
        peer.recv.return_value = action + key
        self.guard.control.accept.return_value = (peer, None)
        self.guard.serve()
        peer.sendall.assert_called_once()
        return peer.sendall.call_args[0][0]

    def confirmation(self, count):
        reply = self.command(b'P')
        self.assertRegex(reply, b'^ready:[0-9a-f]{32}:%d:[0-9]+$' % count)
        self.sent.assert_not_called()
        return b'F' + reply.split(b':')[1]

    def hybrid(self):
        self.files['fixture-proc/202/cgroup'] = '9:cpu:/\n0::' + SCOPE + '\n1:name=systemd:' + SCOPE + '\n'
        path = SCOPE + '/cgroup.procs'
        self.files['fixture-cgroup/unified' + path] = self.files.pop('fixture-cgroup' + path)

    def test_session_scope_requires_one_v2_session_and_the_correct_mount(self):
        self.assertEqual(guard.session_scope(202, 1003), (SCOPE, guard.CGROUP))
        self.hybrid()
        self.assertEqual(guard.session_scope(202, 1003), (SCOPE, guard.CGROUP / 'unified'))
        self.assertEqual(guard.snapshot(PORT)['scope'], SCOPE)
        for groups in ('1:name=systemd:' + SCOPE, '0::' + SCOPE + '\n0::' + SCOPE,
                       '0::' + SCOPE + '\n0::/other', '0::' + SCOPE.replace('1003', '1004'),
                       '0::' + SCOPE + '/child', '0::' + SCOPE):
            with self.subTest(groups=groups), patch.dict(self.files, {'fixture-proc/202/cgroup': groups}):
                self.assertRaises(ValueError, guard.session_scope, 202, 1003)
        with patch.dict(self.files, {'fixture-cgroup' + SCOPE + '/cgroup.procs': '201 202 203'}):
            self.assertRaises(ValueError, guard.session_scope, 202, 1003)
        self.files['fixture-cgroup/unified' + SCOPE + '/cgroup.procs'] += '204\n'
        self.assertRaises(ValueError, guard.snapshot, PORT)
        self.sent.assert_not_called()

    def test_ss_ownership_mismatch_or_command_error_cannot_trigger_a_fallback(self):
        ss = guard.subprocess.check_output
        line = ss.return_value
        with patch.object(guard, 'diag_listeners') as diag:
            self.assertEqual(guard.listener_scope(PORT, 1003, 1755, 202), SCOPE)
            for changed in (line.replace(b'445.scope', b'446.scope'), line.replace(b'1755', b'1756'),
                            line.replace(b'uid:1003', b'uid:1004'),
                            line + line.replace(b'17892', b'17893').replace(b'1755', b'1756')):
                ss.return_value = changed
                self.assertRaises(ValueError, guard.listener_scope, PORT, 1003, 1755, 202)
            ss.side_effect = PermissionError()
            self.assertRaises((ValueError, OSError), guard.listener_scope, PORT, 1003, 1755, 202)
            diag.assert_not_called()

    def test_legacy_ss_or_no_ss_requires_exact_netlink_owner_across_both_families(self):
        self.hybrid()
        ss = guard.subprocess.check_output
        ss.return_value = ss.return_value.replace((' cgroup:' + SCOPE).encode(), b'')
        attr = {21: struct.pack('=Q', CGID)}
        listener = ('127.0.0.1', PORT, 1003, 1755, attr)
        rows = {2: [listener], 10: []}
        with patch.object(guard, 'diag_listeners', side_effect=rows.__getitem__):
            self.assertEqual(guard.snapshot(PORT)['scope'], SCOPE)
            guard.os.path.isfile.return_value = False
            self.assertEqual(guard.snapshot(PORT)['scope'], SCOPE)
            for pos, replacement in [(0, '0.0.0.0'), (1, PORT + 1), (2, 1004), (3, 1756),
                                     (4, {}), (4, {21: b'bad'}), (4, {21: struct.pack('=Q', 7)})]:
                rows[2] = [listener[:pos] + (replacement,) + listener[pos + 1:]]
                with self.subTest(pos=pos, replacement=replacement):
                    self.assertRaises(ValueError, guard.snapshot, PORT)
            rows[2] = [listener]
            rows[10] = [('::1', PORT + 1, 1003, 1756, attr)]
            self.assertRaises(ValueError, guard.snapshot, PORT)
        self.sent.assert_not_called()

    def test_netlink_requires_a_complete_kernel_dump_and_valid_attributes(self):
        # Build inet_diag_msg replies in memory and echo the sequence chosen by the request.
        net = guard.socket.socket.return_value.__enter__.return_value
        guard.socket.inet_ntop.return_value = '127.0.0.1'
        header = bytearray(72)
        header[0:2] = bytes((2, 10))
        struct.pack_into('!H', header, 4, PORT)
        header[8:12] = bytes((127, 0, 0, 1))
        struct.pack_into('=II', header, 64, 1003, 1755)
        attr = struct.pack('=HHQ', 12, 21, CGID)
        payload = bytes(header) + struct.pack('=HH4x', 5, 1) + attr

        def dump(data=payload, family_type=20, flags=2, wrong_seq=0, sender=0, truncated=0, status=0):
            def recv(_):
                seq = struct.unpack_from('=I', net.sendto.call_args[0][0], 8)[0]
                buf = struct.pack('=IHHII', 16 + len(data), family_type, flags, seq + wrong_seq, 0) + data
                buf += struct.pack('=IHHIIi', 20, 3, 2, seq, 0, status)
                return buf, [], truncated, (sender, 0)
            net.recvmsg.side_effect = recv
            return list(guard.diag_listeners(2))

        row, = dump()
        self.assertEqual(row[:4], ('127.0.0.1', PORT, 1003, 1755))
        self.assertEqual(row[4][21], struct.pack('=Q', CGID))
        for bad in (dict(sender=42), dict(truncated=32), dict(flags=0x12), dict(wrong_seq=1),
                    dict(family_type=2), dict(status=-1), dict(data=payload[:60]),
                    dict(data=payload[:-4]), dict(data=payload + attr)):
            with self.subTest(bad=bad):
                self.assertRaises((ValueError, OSError), dump, **bad)
        self.sent.assert_not_called()

    def test_native_pidfd_is_preferred_and_access_errors_are_terminal(self):
        with patch.object(guard, 'linux_pidfd') as legacy:
            self.assertEqual(guard.pin_parent(202), (321, self.sent))
            guard.os.pidfd_open.side_effect = PermissionError()
            self.assertRaises(PermissionError, guard.pin_parent, 202)
            legacy.assert_not_called()
            del guard.os.pidfd_open
            del guard.signal.pidfd_send_signal
            legacy.return_value = (322, Mock())
            self.assertEqual(guard.pin_parent(202), legacy.return_value)
            legacy.assert_called_once_with(202)
        self.sent.assert_not_called()

    def test_compatibility_pidfd_is_limited_to_linux_x86_64_and_preserves_syscall_errors(self):
        self.libc.side_effect = None
        syscall = self.libc.return_value.syscall
        self.replace(guard, 'sys', types.SimpleNamespace(platform='linux', byteorder=sys.byteorder))
        machine = self.replace(platform, 'machine', Mock(return_value='x86_64'))
        self.replace(guard.signal, 'SIGTERM', 15)
        for system, arch in [('win32', 'x86_64'), ('linux', 'aarch64')]:
            guard.sys.platform, machine.return_value = system, arch
            self.assertRaises((ValueError, OSError), guard.linux_pidfd, 202)
        self.libc.assert_not_called()
        guard.sys.platform, machine.return_value = 'linux', 'x86_64'
        syscall.side_effect = [-1, 322, 0, -1]
        self.assertRaises(ValueError, guard.linux_pidfd, 202)
        fd, send = guard.linux_pidfd(202)
        self.assertEqual(fd, 322)
        self.assertRaises(ValueError, send, fd + 1, 15)
        self.assertRaises(ValueError, send, fd, 9)
        send(fd, 15)
        self.assertRaises(ValueError, send, fd, 15)
        calls = [[getattr(a, 'value', a) for a in c[0]] for c in syscall.call_args_list]
        self.assertEqual([c[:2] for c in calls], [[434, 202], [434, 202], [424, 322], [424, 322]])
        self.assertEqual(calls[2][2], 15)
        guard.os.kill.assert_not_called()

    def test_watchdog_and_only_once(self):
        self.files['fixture-proc/net/tcp'] += self.row.replace('0A', '08')
        self.assertEqual(self.guard.release(False), b'sent')
        self.assertEqual(self.probe.call_count, 2)
        self.assertEqual(self.guard.release(True), b'protected')
        self.sent.assert_called_once_with(321, guard.signal.SIGTERM)
        guard.os.pidfd_open.assert_called_once_with(202)

    def test_heartbeat_veto_and_reconnect_grace(self):
        guard.time.monotonic.return_value = 9
        self.assertEqual(self.guard.release(True), b'waiting')
        guard.time.monotonic.return_value = 119
        self.assertEqual(self.guard.release(False), b'waiting')
        with patch.object(guard, 'pending', side_effect=[False, False, False, False, True]):
            self.assertEqual(self.guard.release(True), b'waiting')
        self.sent.assert_not_called()
        self.assertEqual(self.guard.release(True), b'sent')

    def test_silence_must_be_consecutive(self):
        self.probe.side_effect = [True, False]
        self.assertEqual(self.guard.release(False), b'live')
        self.guard.enabled = False
        self.assertEqual(self.guard.release(True), b'protected')
        self.guard.enabled = True
        self.guard.key = None
        self.assertEqual(self.guard.release(False), b'protected')
        self.sent.assert_not_called()

    def test_active_or_new_clients_veto(self):
        for state in ('01', '02', '03', '04', '05', '09', '0B'):
            with patch.dict(self.files, {'fixture-proc/net/tcp': 'sl local_address\n' + self.row + self.row.replace('0A',state)}):
                self.assertEqual(self.guard.release(True), b'waiting')
        def incoming(port):
            self.files['fixture-proc/net/tcp'] += self.row.replace('0A', '01')
            return True
        self.probe.side_effect = [True, True]
        with patch.object(guard, 'idle', side_effect=[True, True, False]):
            self.assertEqual(self.guard.release(False), b'waiting')
        self.probe.side_effect = incoming
        self.assertEqual(self.guard.release(False), b'waiting')
        self.sent.assert_not_called()

    def test_identity_must_still_match_at_last_check(self):
        def changed(port):
            if self.probe.call_count == 2:
                self.files['fixture-proc/202/stat'] = self.files['fixture-proc/202/stat'].replace('2020', '2021')
            return True
        self.probe.side_effect = changed
        self.assertEqual(self.guard.release(True), b'waiting')
        self.sent.assert_not_called()

    def test_ambiguous_and_replaced_ownership(self):
        original = self.files['fixture-proc/net/tcp']
        for path, text in [
            ('fixture-proc/202/status','Uid: 1001 1001 1001 1001'),
            ('fixture-proc/202/task/202/children','203 204'),
            ('fixture-proc/203/task/203/children','999'),
            ('fixture-proc/202/cmdline','sshd: fixture@pts/0'),
            ('fixture-proc/202/cgroup','0::/system.slice/ssh.service'),
            ('fixture-cgroup'+SCOPE+'/cgroup.procs','201 202 203 204'),
            ('fixture-proc/net/tcp', original.replace('1755', '9001')),
            ('fixture-proc/net/tcp', original + self.row),
            ('fixture-proc/net/tcp', original.replace('0100007F','00000000')),
            ('fixture-proc/net/tcp', original.replace('1003','1004')),
            ('fixture-proc/sys/kernel/random/boot_id','reboot')]:
            with self.subTest(path=path), patch.dict(self.files, {path: text}):
                try:
                    self.assertNotEqual(self.guard.release(True), b'sent')
                except ValueError:
                    pass
                self.sent.assert_not_called()
        guard.select.select.return_value = ([321], [], [])
        self.assertFalse(self.guard.matches())
        self.sent.assert_not_called()

    def test_control_requires_same_user_and_capability_and_read_is_inert(self):
        conn = self.guard.control.accept.return_value = (Mock(), None)
        peer = conn[0]
        peer.__enter__ = Mock(return_value=peer)
        peer.__exit__ = Mock(return_value=False)
        peer.getsockopt.return_value = struct.pack('3i', 405, 1004, 0)
        peer.recv.return_value = b'!' + KEY
        self.assertRaises(ValueError, self.guard.serve)
        peer.getsockopt.return_value = struct.pack('3i', 405, 1003, 0)
        peer.recv.return_value = b'!' + b'0' * 64
        self.assertRaises(ValueError, self.guard.serve)
        peer.recv.return_value = b'?' + KEY
        self.guard.serve()
        peer.sendall.assert_called_once_with(b'owned')
        self.probe.assert_not_called()
        self.sent.assert_not_called()
        peer.recv.return_value = b'!' + KEY
        self.guard.serve()
        self.sent.assert_called_once()

    def test_manual_approval_allows_fewer_clients_and_changed_queues_only_once(self):
        path = 'fixture-proc/net/tcp'
        self.files[path] += self.client.replace(' 01 ', ' 08 ') + self.client.replace(' 01 ', ' 06 ')
        self.files[path] += self.client + self.client.replace('BE12', 'BE13').replace('2099', '2100')
        action = self.confirmation(2)
        self.assertEqual(self.command(b'?'), b'owned')
        self.assertEqual(self.command(b'!'), b'waiting')
        self.assertEqual(self.guard.release(False), b'waiting')
        self.assertEqual(self.probe.call_count, 2)
        self.files[path] = self.files[path].replace(self.client, '').replace('0:BC', '0:00')
        self.assertEqual(self.command(action), b'sent')
        self.assertEqual(self.probe.call_count, 4)
        self.assertEqual(self.command(action), b'changed')
        self.assertEqual(self.command(b'!'), b'protected')
        self.sent.assert_called_once_with(321, guard.signal.SIGTERM)

    def test_manual_approval_independent_of_auto_policy_and_requires_authenticated_frame(self):
        self.guard.enabled = False
        self.assertEqual(self.command(b'?'), b'protected')
        self.assertRaises(ValueError, self.command, b'P', KEY, 1004)
        self.assertRaises(ValueError, self.command, b'P', b'e' * 64)
        for action in (b'F', b'F' + b'A' * 32, b'F' + b'a' * 33, b'!' + b'0' * 32, b'P?'):
            self.assertRaises(ValueError, self.command, action)
        self.probe.assert_not_called()
        with patch.object(guard.secrets, 'token_hex', side_effect=['1' * 32, '2' * 32]):
            previous = self.confirmation(0)
            current = self.confirmation(0)
        self.assertRaises(ValueError, self.command, current, b'e' * 64)
        self.assertEqual(self.command(previous), b'changed')
        self.assertEqual(self.command(b'!'), b'protected')
        self.assertEqual(self.command(current), b'sent')
        self.assertFalse(self.guard.enabled)
        self.sent.assert_called_once_with(321, guard.signal.SIGTERM)

    def test_manual_changed_socket_identity_or_transition_blocks_even_with_same_count(self):
        path = 'fixture-proc/net/tcp'
        self.files[path] += self.client
        for old, new in [('BE12', 'AB13'), ('2099', '2100'), ('2099', '0'), (' 01 ', ' 03 ')]:
            action = self.confirmation(1)
            with self.subTest(old=old, new=new), patch.dict(self.files, {path: self.files[path].replace(old, new)}):
                self.assertEqual(self.command(action), b'changed')
            self.assertEqual(self.command(action), b'changed')
        action = self.confirmation(1)
        self.probe.reset_mock()
        def incoming(port):
            if self.probe.call_count == 2:
                self.files[path] += self.client.replace('BE12', 'BE13').replace('2099', '2100')
            return True
        self.probe.side_effect = incoming
        self.assertEqual(self.command(action), b'changed')
        self.sent.assert_not_called()

    def test_manual_requires_consecutive_silence_grace_and_no_heartbeat_or_eof(self):
        guard.time.monotonic.return_value = guard.GRACE - 1
        self.assertEqual(self.command(b'P'), b'waiting')
        self.probe.assert_not_called()
        guard.time.monotonic.return_value = guard.GRACE
        self.probe.side_effect = [True, False, True, True, True, False]
        self.assertEqual(self.command(b'P'), b'live')
        action = self.confirmation(0)
        self.assertEqual(self.command(action), b'live')
        self.assertEqual(self.command(action), b'changed')
        self.probe.side_effect = None
        action = self.confirmation(0)
        with patch.object(guard, 'pending', side_effect=[False] * 5 + [True]):
            self.assertEqual(self.command(action), b'waiting')
        action = self.confirmation(0)
        guard.os.read.side_effect = [KEY, b'0', b'']
        guard.select.select.side_effect = [([0], [], []), ([0], [], [])]
        with patch('builtins.print'):
            self.guard.run()
        guard.select.select.side_effect = None
        guard.time.monotonic.return_value += 20
        self.assertEqual(self.command(action), b'changed')
        self.sent.assert_not_called()

    def test_manual_expiry_and_final_identity_check(self):
        action = self.confirmation(0)
        guard.time.monotonic.return_value += 90
        self.assertEqual(self.command(action), b'changed')
        action = self.confirmation(0)
        def expire(port):
            guard.time.monotonic.return_value += 45
            return True
        self.probe.side_effect = expire
        self.assertEqual(self.command(action), b'changed')
        self.probe.side_effect = None
        action = self.confirmation(0)
        self.probe.reset_mock()
        def replace_listener(port):
            if self.probe.call_count == 2:
                path = 'fixture-proc/net/tcp'
                self.files[path] = self.files[path].replace('1755', '1756')
            return True
        self.probe.side_effect = replace_listener
        self.assertEqual(self.command(action), b'unknown')
        self.sent.assert_not_called()

    def test_guard_loop_handles_split_arm_policy_change_timeout_and_eof(self):
        self.guard.enabled = False
        self.guard.key = None
        guard.os.read.side_effect = [KEY[:5], KEY[5:], b'1', b'0', b'1', b'']
        # Watchdog is idle until armed. A queued disable supersedes the old heartbeat.
        self.guard.release = Mock(return_value=b'waiting')
        guard.select.select.reset_mock()
        guard.select.select.side_effect = [([0], [], []), ([0], [], []), ([0], [], []),
                                          ([], [], []), ([0], [], [])]
        with patch('builtins.print'):
            self.guard.run()
        self.assertEqual(self.guard.key, KEY)
        self.assertTrue(self.guard.enabled)
        self.guard.release.assert_called_once_with(False)
        delays = [call[0][-1] for call in guard.select.select.call_args_list]
        self.assertEqual(delays[:4], [None, 120, None, 120])
        self.sent.assert_not_called()

    def test_challenge_is_anonymous_and_only_read_timeout_counts(self):
        sock = guard.socket.create_connection.return_value.__enter__.return_value
        sock.recv.side_effect = [b'H', b'', TimeoutError()]
        self.assertFalse(self.real_silent(PORT))
        self.assertFalse(self.real_silent(PORT))
        self.assertTrue(self.real_silent(PORT))
        self.assertNotIn(b'Authorization', sock.sendall.call_args[0][0])
        guard.socket.create_connection.side_effect = TimeoutError()
        self.assertRaises(TimeoutError, self.real_silent, PORT)
        self.sent.assert_not_called()

    def test_request_pins_peer_and_confirms_the_port_became_free(self):
        peer = client.socket.socket.return_value.__enter__.return_value
        request = lambda: client.request(PORT, 203, 'a' * 32, KEY, b'!')
        with patch.object(client, 'available', return_value=False):
            for pid, uid in [(204, 1003), (203, 1004)]:
                peer.getsockopt.return_value = struct.pack('3i', pid, uid, 0)
                self.assertEqual(request(), 'unknown')
                peer.sendall.assert_not_called()
            peer.getsockopt.return_value = struct.pack('3i', 203, 1003, 0)
            peer.recv.return_value = b'sent'
            self.assertEqual(request(), 'waiting')
        with patch.object(client, 'available', side_effect=[False, False, True]):
            self.assertEqual(request(), 'free')
        with patch.object(client, 'available', return_value=False):
            peer.recv.return_value = b'owned'
            self.assertEqual(client.request(PORT, 203, 'a' * 32, KEY, b'?'), 'owned')
            self.assertEqual(request(), 'unknown')
        with patch.object(client, 'available', side_effect=[False, False, True]):
            peer.recv.return_value = b''
            self.assertEqual(client.request(PORT, 203, 'a' * 32, KEY, b'?'), 'free')
        with patch.object(client, 'available', return_value=False):
            self.assertEqual(client.request(PORT, 203, 'a' * 32, KEY, b'?'), 'unknown')
        self.sent.assert_not_called()

    def test_manual_client_recognizes_legacy_only_after_authenticated_lookup(self):
        peer = client.socket.socket.return_value.__enter__.return_value
        peer.getsockopt.return_value = struct.pack('3i', 203, 1003, 0)
        def preview():
            return client.request(PORT, 203, 'a' * 32, KEY, b'P')
        with patch.object(client, 'available', return_value=False):
            for owner in (b'owned', b'protected'):
                peer.recv.side_effect = [b'', owner]
                self.assertEqual(preview(), 'unsupported')
                self.assertEqual(peer.sendall.call_args[0][0], b'?' + KEY)
            peer.recv.side_effect = [ConnectionResetError(), b'']
            self.assertEqual(preview(), 'unknown')
            peer.recv.side_effect = [TimeoutError()]
            self.assertEqual(preview(), 'waiting')
            peer.getsockopt.return_value = struct.pack('3i', 204, 1003, 0)
            self.assertEqual(preview(), 'unknown')
        self.sent.assert_not_called()

    def test_manual_client_strict_replies_and_final_bind(self):
        peer = client.socket.socket.return_value.__enter__.return_value
        peer.getsockopt.return_value = struct.pack('3i', 203, 1003, 0)
        nonce = b'a' * 32
        ready = b'ready:' + nonce + b':124:212'
        def request(action):
            return client.request(PORT, 203, 'a' * 32, KEY, action)
        with patch.object(client, 'available', return_value=False):
            peer.recv.return_value = ready
            self.assertEqual(request(b'P'), ready.decode())
            self.assertEqual(request(b'F' + nonce), 'unknown')
            for invalid in (ready + b'\n', b'owned', b'sent', b'free', b'ready:' + KEY + b':0:0'):
                peer.recv.return_value = invalid
                self.assertEqual(request(b'P'), 'unknown')
            peer.recv.return_value = b'sent'
            self.assertEqual(request(b'F' + nonce), 'waiting')
            self.assertEqual(peer.sendall.call_args[0][0], b'F' + nonce + KEY)
        for response in (b'sent', b''):
            peer.recv.return_value = response
            with patch.object(client, 'available', side_effect=[False, False, True]):
                self.assertEqual(request(b'F' + nonce), 'free')
        self.sent.assert_not_called()

    def test_missing_os_proof_keeps_forward_without_enabling_guard(self):
        guard.os.pidfd_open.side_effect = PermissionError()
        with patch.object(guard, 'sys', Mock()) as runtime, patch('builtins.print') as report:
            guard.main(PORT, '1' * 32)
            report.assert_called_once_with('CODEXHUB_FORWARD_READY', flush=True)
            runtime.stdin.buffer.read.assert_called_once_with(1)
        self.sent.assert_not_called()


if __name__ == '__main__':
    unittest.main()
