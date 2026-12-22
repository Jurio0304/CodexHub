"""Offline safety checks for the exact Python programs shipped over SSH."""
import importlib.util
from pathlib import Path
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


class Safety(unittest.TestCase):
    def replace(self, module, name, value):
        p = patch.object(module, name, value, create=True)
        self.addCleanup(p.stop)
        return p.start()

    def setUp(self):
        # Never access real /proc, socket endpoints, pidfds or the signal implementation.
        self.files = {}
        self.replace(guard, 'PROC', Path('fixture-proc'))
        self.replace(guard, 'CGROUP', Path('fixture-cgroup'))
        self.replace(Path, 'read_bytes', lambda p: self.files[p.as_posix()].encode())
        self.replace(Path, 'read_text', lambda p: self.files[p.as_posix()])
        self.replace(Path, 'exists', lambda p: p.as_posix() in self.files)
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
        self.files['fixture-proc/net/tcp'] = 'sl local_address\n' + self.row
        self.assertEqual(int('45E4', 16), PORT)
        self.guard = guard.Guard(PORT, 'a' * 32)
        self.guard.key = KEY
        self.guard.enabled = True
        guard.time.monotonic.return_value = guard.DEADLINE
        self.real_silent = guard.silent
        self.probe = self.replace(guard, 'silent', Mock(return_value=True))
        self.sent = guard.signal.pidfd_send_signal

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

    def test_missing_os_proof_keeps_forward_without_enabling_guard(self):
        guard.os.pidfd_open.side_effect = PermissionError()
        with patch.object(guard, 'sys', Mock()) as runtime, patch('builtins.print') as report:
            guard.main(PORT, '1' * 32)
            report.assert_called_once_with('CODEXHUB_FORWARD_READY', flush=True)
            runtime.stdin.buffer.read.assert_called_once_with(1)
        self.sent.assert_not_called()


if __name__ == '__main__':
    unittest.main()
