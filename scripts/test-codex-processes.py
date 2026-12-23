"""Offline tests for the inline Codex update process scanner and stop gate."""
import errno
import importlib.util
import os
from pathlib import Path
import signal
import sys
import tempfile
import types
import unittest
from unittest.mock import Mock, patch


SOURCE = Path(__file__).resolve().parents[1] / 'src-tauri/src/services/codex_processes.py'
spec = importlib.util.spec_from_file_location('codex_processes', SOURCE)
gate = importlib.util.module_from_spec(spec)
with patch.dict(sys.modules, {spec.name: gate}):
    spec.loader.exec_module(gate)

UID = 1003
TERM = signal.SIGTERM
KILL = getattr(signal, 'SIGKILL', 9)


class ProcessGate(unittest.TestCase):
    def replace(self, name, value):
        p = patch.object(gate, name, value)
        self.addCleanup(p.stop)
        return p.start()

    def setUp(self):
        fixture = tempfile.TemporaryDirectory()
        self.addCleanup(fixture.cleanup)
        base = Path(fixture.name).resolve()
        self.proc, self.root = base / 'proc', base / 'releases'
        self.release = self.root / '0.180.0'
        self.proc.mkdir()
        self.links = {}
        self.now = 0
        # Only the module under test sees these fake descriptors, signals and clock.
        system = self.replace('os', types.SimpleNamespace(**vars(os)))
        system.getppid = Mock(return_value=200)
        system.kill = Mock(side_effect=AssertionError('unexpected numeric signal'))
        system.close = Mock()
        system.pidfd_open = Mock(return_value=301)
        system.readlink = lambda link: self.links[Path(link)]
        self.sent = Mock()
        self.replace('signal', types.SimpleNamespace(
            SIGTERM=TERM, SIGKILL=KILL, pidfd_send_signal=self.sent))
        self.replace('time', types.SimpleNamespace(monotonic=lambda: self.now, sleep=self.advance))
        quiet = patch.object(gate, 'print', create=True)
        self.addCleanup(quiet.stop)
        quiet.start()
        self.guard = gate.Gate(self.proc, self.root, UID, 90, KILL)
        self.row = gate.Row(42, '1234', str(self.release), 'codex', 'codex-session')
        self.record(42)

    def advance(self, seconds):
        self.now += seconds

    def record(self, pid, *, uid=UID, start='1234', release=None, argv=b'codex\0resume\0',
               mapped=False, comm='codex'):
        d = self.proc / str(pid)
        d.mkdir(exist_ok=True)
        (d / 'status').write_bytes(('Uid:\t' + '\t'.join([str(uid)] * 4) + '\n').encode())
        if uid != UID:
            return  # No other proc file exists. UID filtering must happen first.
        binary = (release or self.release) / 'bin' / 'codex'
        binary.parent.mkdir(parents=True, exist_ok=True)
        binary.touch()
        (d / 'stat').write_bytes((f'{pid} ({comm}) S ' + '0 ' * 18 + start + '\n').encode())
        (d / 'comm').write_bytes((comm + '\n').encode())
        (d / 'cmdline').write_bytes(argv)
        self.links[d / 'exe'] = str(self.root.parent / 'helper' if mapped else binary)
        (d / 'maps').write_bytes(
            b'1000-2000 r-xp 00000000 08:01 1 ' + os.fsencode(binary) + b'\n' if mapped else b'')

    def test_scan_filters_uid_then_classifies_exe_and_maps(self):
        self.record(17, uid=1004)
        self.record(12, argv=b'codex\0app-server\0proxy\0')
        self.record(31, argv=b'codex\0app-server\0--listen\0unix:///fixture\0')
        self.record(56, mapped=True, comm='helper')
        self.assertEqual([(r.pid, r.kind) for r in self.guard.scan()], [
            (12, 'app-server-proxy'), (31, 'app-server'), (42, 'codex-session'),
            (56, 'unknown')])
        with self.assertRaises(gate.GateError):
            self.guard.terminate([self.row])
        self.sent.assert_not_called()

    def test_reused_pid_between_snapshot_and_pin_is_never_signalled(self):
        row, = self.guard.scan()

        def reused(*args):
            self.record(42, start='9999')
            return 301
        gate.os.pidfd_open.side_effect = reused
        with self.assertRaisesRegex(gate.GateError, 'process-impact-changed'):
            self.guard.send(row, TERM)
        gate.os.pidfd_open.assert_called_once()
        self.sent.assert_not_called()
        gate.os.close.assert_called_once_with(301)

    def test_hidden_session_helpers_and_an_ambiguous_codex_are_distinguished(self):
        def hidden(link):
            raise PermissionError()
        gate.os.readlink = hidden
        for pid in range(70, 83):
            self.record(pid, comm='sshd')
        with patch.object(Path, 'open', autospec=True, side_effect=self.hidden_maps()):
            with self.assertRaises(gate.GateError):
                self.guard.scan()
            (self.proc / '42').rename(self.proc / 'gone')
            self.assertEqual(self.guard.scan(), [])
        self.sent.assert_not_called()

    @staticmethod
    def hidden_maps():
        original = Path.open
        def open_fixture(path, *args, **kwargs):
            if path.name == 'maps':
                raise PermissionError()
            return original(path, *args, **kwargs)
        return open_fixture

    def test_bundled_search_tool_does_not_authorize_a_signal(self):
        self.record(55, comm='rg')
        self.links[self.proc / '55/exe'] = str(self.release / 'codex-path/rg')
        with self.assertRaises(gate.GateError):
            self.guard.terminate([self.row])
        self.sent.assert_not_called()

    def test_disconnected_parent_stops_before_escalation(self):
        def disconnect(fd, sig):
            gate.os.getppid.return_value = 1
        self.sent.side_effect = disconnect
        with self.assertRaisesRegex(gate.GateError, 'parent-changed'):
            self.guard.terminate([self.row])
        self.sent.assert_called_once_with(301, TERM)

    def test_only_unsupported_pidfds_allow_the_exact_pid_fallback(self):
        row, = self.guard.scan()
        gate.os.pidfd_open.side_effect = PermissionError(errno.EPERM, 'denied')
        with self.assertRaises(gate.GateError):
            self.guard.send(row, TERM)
        gate.os.kill.assert_not_called()
        gate.os.pidfd_open.side_effect = OSError(errno.ENOSYS, 'unsupported')
        gate.os.kill.side_effect = None
        self.guard.send(row, TERM)
        gate.os.kill.assert_called_once_with(42, TERM)
        self.sent.assert_not_called()

    def test_term_exit_uses_two_separated_empty_pairs(self):
        self.sent.side_effect = lambda *_: (self.proc / '42').rename(self.proc / 'gone')
        self.guard.terminate([self.row])
        self.assertEqual(self.sent.call_args.args[:2], (301, TERM))
        self.assertEqual((self.guard.scans, self.guard.terms, self.guard.kills), (6, 1, 0))
        self.assertEqual((self.guard.peak, self.now), (1, 2))

    def test_stubborn_process_requires_explicit_escalation(self):
        def deliver(fd, sig, *args):
            if sig == KILL:
                (self.proc / '42').rename(self.proc / 'gone')
        self.sent.side_effect = deliver
        self.guard.terminate([self.row])
        self.assertEqual([c.args[:2] for c in self.sent.call_args_list], [(301, TERM), (301, KILL)])
        self.assertEqual((self.guard.terms, self.guard.kills), (1, 1))

    def test_respawn_during_empty_confirmation_requires_two_fresh_pairs(self):
        def wait(seconds):
            self.advance(seconds)
            if self.now == 2:
                self.record(43, start='1235')

        def leave(fd, sig):
            pid = str(41 + self.sent.call_count)
            (self.proc / pid).rename(self.proc / ('gone-' + pid))

        gate.time.sleep = wait
        self.sent.side_effect = leave
        self.guard.terminate([self.row])
        self.assertEqual((self.guard.scans, self.guard.terms, self.guard.kills), (12, 2, 0))
        self.assertEqual(self.now, 4)

    def test_normal_stop_never_escalates(self):
        normal = gate.Gate(self.proc, self.root, UID, 90)
        with self.assertRaises(gate.GateError):
            normal.terminate([self.row])
        self.assertEqual([c.args[1] for c in self.sent.call_args_list], [TERM])

    def test_repeated_respawns_stop_after_six_rounds(self):
        pid = 42

        def respawn(fd, sig, *args):
            nonlocal pid
            if sig == KILL:
                (self.proc / str(pid)).rename(self.proc / f'gone-{pid}')
                pid += 1
                self.record(pid, start=str(2000 + pid))
        self.sent.side_effect = respawn
        with self.assertRaisesRegex(gate.GateError, 'force-stop-respawn-limit'):
            self.guard.terminate([self.row])
        self.assertEqual((self.guard.terms, self.guard.kills), (6, 6))

    def test_other_release_and_unknown_kind_block_before_any_signal(self):
        for inputs in [{'release': self.root / '0.181.0'}, {'argv': b''}]:
            with self.subTest(inputs=inputs), self.assertRaises(gate.GateError):
                self.record(82, **inputs)
                self.guard.terminate([self.row])
            self.sent.assert_not_called()

    def test_deadline_blocks_escalation(self):
        self.sent.side_effect = lambda *_: self.advance(91)
        with self.assertRaisesRegex(gate.GateError, 'deadline-exceeded'):
            self.guard.terminate([self.row])
        self.assertEqual([c.args[1] for c in self.sent.call_args_list], [TERM])


if __name__ == '__main__':
    unittest.main()
