"""Run in-memory on the SSH host. Only bounded process metadata leaves the host."""
import errno
import os
from pathlib import Path
import signal
import sys
import time
from collections import namedtuple


Row = namedtuple('Row', 'pid start release comm kind')
LIMIT = 128


class GateError(Exception):
    pass


def require(ok, reason='process-identity-unknown'):
    if not ok:
        raise GateError(reason)


def classify(raw):
    if raw.endswith(b'\0app-server\0proxy\0'):
        return 'app-server-proxy'
    if b'\0app-server\0--listen\0' in raw:
        return 'app-server'
    return 'codex-session' if raw and raw.endswith(b'\0') else 'unknown'


def known_binary(exe, release, comm):
    # A maps reference (or a bundled tool like rg) shows impact but cannot
    # authorize a signal. Linux comm is limited to 15 visible bytes.
    if not exe:
        return False
    relative = Path(exe).relative_to(release).as_posix() if exe.startswith(release + os.sep) else ''
    return relative in ('codex', 'bin/codex', 'bin/codex-code-mode-host',
                        'codex-resources/voice/bin/codex-voice-host') and (
        comm == os.fsencode(os.path.basename(exe))[:15])


class Gate:
    def __init__(self, proc, root, uid, budget, force_signal=None):
        self.proc, self.root, self.uid = proc, root, uid
        self.force_signal = force_signal
        self.started = time.monotonic()
        self.deadline = self.started + budget
        self.parent = os.getppid()
        self.scans = self.terms = self.kills = self.peak = 0
        self.stage = 'preview'
        self.releases = {}

    def check(self):
        if time.monotonic() >= self.deadline:
            raise GateError('deadline-exceeded')
        require(os.getppid() == self.parent, 'parent-changed')

    def metrics(self):
        elapsed = int((time.monotonic() - self.started) * 1000)
        print('CODEXHUB_PROCESS_METRICS=python:%s:%d:%d:%d:%d:%d' %
              (self.stage, self.scans, self.peak, self.terms, self.kills, elapsed), flush=True)

    def index_releases(self):
        require(self.root.is_dir() and not self.root.is_symlink(), 'release-root-identity-unknown')
        # One canonical index per pass, shared by all PIDs. Reject replacements mid-gate.
        releases = {}
        for d in self.root.iterdir():
            if d.is_symlink() or not d.is_dir():
                continue
            require(d.resolve() == d and not any(c in d.name for c in '\t\n\r'),
                    'release-root-identity-unknown')
            st = d.stat()
            releases[str(d)] = (st.st_dev, st.st_ino)
        if self.scans:
            require(releases == self.releases, 'release-identity-changed')
        self.releases = releases

    def uids(self, d):
        fields = next(line.split()[1:] for line in (d / 'status').read_bytes().splitlines()
                      if line.startswith(b'Uid:'))
        require(len(fields) == 4)
        return fields

    def identity(self, d, pid):
        raw = (d / 'stat').read_bytes()
        require(raw.startswith(('%d (' % pid).encode()))
        start = raw.rsplit(b') ', 1)[1].split()[19]
        require(start.isdigit())
        comm = (d / 'comm').read_bytes().rstrip(b'\n')
        try:
            exe = os.readlink(d / 'exe')
        except (PermissionError, FileNotFoundError):
            exe = None
        return start.decode('ascii'), comm, exe

    def release_path(self, path):
        # Use one exact directory lookup, independent of the number of old versions.
        prefix = str(self.root) + os.sep
        if not path or not path.startswith(prefix):
            return None
        name, sep, _ = path[len(prefix):].partition(os.sep)
        require(sep and prefix + name in self.releases, 'release-identity-changed')
        return prefix + name

    def release(self, d, comm, exe):
        direct = self.release_path(exe)
        if direct:
            return direct
        matches = set()
        try:
            with (d / 'maps').open('rb') as maps:
                for line in maps:
                    fields = line.split(None, 5)
                    if len(fields) < 6:
                        continue
                    path = self.release_path(os.fsdecode(fields[5]))
                    if path:
                        matches.add(path)
        except (PermissionError, FileNotFoundError):
            # Non-dumpable session helpers can hide both files. Never infer a
            # signal target from comm alone, or silently omit an ambiguous Codex.
            require(not (comm == b'codex' or comm.startswith(b'codex-')))
        require(len(matches) <= 1)
        if not matches and not exe:
            require(not (comm == b'codex' or comm.startswith(b'codex-')))
        return next(iter(matches), None)

    def read(self, pid):
        d = self.proc / str(pid)
        try:
            ids = self.uids(d)
            if int(ids[0]) != self.uid:
                return None
            first = self.identity(d, pid)
            start, comm, exe = first
            release = self.release(d, comm, exe)
            if release is None:
                return None
            require(pid > 1 and comm and not any(c in comm for c in b'\t\n\r'))
            kind = classify((d / 'cmdline').read_bytes()) if known_binary(exe, release, comm) else 'unknown'
            require(all(int(value) == self.uid for value in ids))
            require(self.uids(d) == ids and first == self.identity(d, pid))
            return Row(pid, start, release, comm.decode('utf-8'), kind)
        except (FileNotFoundError, ProcessLookupError):
            if not d.exists():
                return None
            raise GateError('process-identity-unknown')
        except (OSError, ValueError, IndexError, StopIteration):
            raise GateError('process-identity-unknown')

    def scan(self):
        self.check()
        self.index_releases()
        self.scans += 1
        rows = []
        for name in os.listdir(self.proc):
            if not name.isdigit():
                continue
            self.check()
            row = self.read(int(name))
            if row is not None:
                rows.append(row)
                self.peak = max(self.peak, len(rows))
                require(len(rows) <= LIMIT, 'process-limit-exceeded')
        self.check()
        return sorted(rows)

    def stable(self, stage):
        self.stage = stage
        self.metrics()
        first = self.scan()
        second = self.scan()
        for row in first + second:
            require(row.kind != 'unknown')
            require(row.release in self.allowed, 'process-outside-approved-release')
            # A restarted service may have a new PID in the approved release.
            # An approved PID changing identity is never an approved restart.
            if self.force_signal is None or row.pid in self.approved:
                require(self.approved.get(row.pid) == row, 'process-impact-changed')
        return second if first == second else None

    def wait(self):
        self.check()
        time.sleep(min(1, max(0, self.deadline - time.monotonic())))
        self.check()

    def send(self, row, sig):
        require(row.pid > 1 and row.kind != 'unknown' and sig is not None
                and sig in (signal.SIGTERM, self.force_signal))
        self.check()
        self.metrics()  # A closed SSH output pipe also vetoes the signal.
        fd = None
        try:
            # Pin before the final identity read. Only older kernels without
            # pidfd support use the same exact-PID fallback as the shell.
            if hasattr(os, 'pidfd_open') and hasattr(signal, 'pidfd_send_signal'):
                try:
                    fd = os.pidfd_open(row.pid)
                except OSError as exc:
                    if exc.errno != errno.ENOSYS:
                        raise
            st = os.stat(row.release, follow_symlinks=False)
            require(self.releases.get(row.release) == (st.st_dev, st.st_ino),
                    'release-identity-changed')
            current = self.read(row.pid)
            if current is None:
                return
            require(current == row, 'process-impact-changed')
            self.check()
            if fd is not None:
                signal.pidfd_send_signal(fd, sig)
            else:
                os.kill(row.pid, sig)
            if sig == signal.SIGTERM:
                self.terms += 1
            else:
                self.kills += 1
        except ProcessLookupError:
            return
        except OSError:
            raise GateError('term-failed' if sig == signal.SIGTERM else 'kill-failed')
        finally:
            if fd is not None:
                os.close(fd)

    def terminate(self, approved):
        self.approved = {row.pid: row for row in approved}
        self.allowed = {row.release for row in approved}
        require(0 < len(approved) == len(self.approved) <= LIMIT and
                all(r.pid > 1 and r.kind != 'unknown' for r in approved), 'approval-invalid')
        if self.force_signal is None:
            rows = self.stable('before-term')
            require(rows is not None, 'process-impact-changed')
            for row in rows:
                self.send(row, signal.SIGTERM)
            self.stage = 'after-term'
            for _ in range(5):
                self.wait()
                if self.stable('after-term') == []:
                    return
            raise GateError('old-process-still-running')

        for _ in range(6):
            rows = self.stable('before-term')
            if rows is None:
                self.wait()
                continue
            if rows:
                for row in rows:
                    self.send(row, signal.SIGTERM)
                self.stage = 'after-term'
                self.wait()
                rows = self.stable('after-term')
                if rows:
                    for row in rows:
                        self.send(row, self.force_signal)
                    self.stage = 'after-kill'
                    self.wait()
                    rows = self.stable('after-kill')
            # A stable empty pair after TERM/KILL is already the first clear
            # observation. Any change discards it and starts a fresh round.
            if rows == []:
                self.stage = 'confirm-empty'
                self.wait()
                if self.stable('confirm-empty') == []:
                    return
        raise GateError('force-stop-respawn-limit')


def run(approved, budget, force_signal=None):
    preview = approved is None
    root = Path.home() / '.codex/packages/standalone/releases'
    gate = Gate(Path('/proc'), root, os.getuid(), budget, force_signal)
    gate.stage = 'preview' if preview else 'before-term'
    reason = 'process-identity-unknown'
    success = False
    rows = []

    def interrupt(signum, frame):
        raise GateError('deadline-exceeded' if signum == signal.SIGALRM else 'interrupted')

    try:
        for sig in (signal.SIGHUP, signal.SIGINT, signal.SIGTERM, signal.SIGALRM):
            signal.signal(sig, interrupt)
        signal.setitimer(signal.ITIMER_REAL, budget)
        gate.metrics()
        if preview:
            try:
                root.lstat()
            except FileNotFoundError:
                reason = 'no-managed-releases'
            else:
                rows = gate.scan()
                reason = 'scan-complete'
        else:
            require(gate.parent > 1, 'parent-changed')
            gate.terminate([Row(*row) for row in approved])
            reason = 'force-completed' if force_signal is not None else 'completed'
        gate.check()
        gate.stage = 'complete'
        success = True
    except GateError as exc:
        reason = str(exc)
    except (OSError, ValueError, RuntimeError):
        pass  # Paths and raw process data must stay on the remote host.
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
    gate.metrics()
    if preview:
        for r in rows:
            print('CODEXHUB_PROCESS=%d\t%s\t%s\t%s\t%s\t%s' %
                  (r.pid, r.start, r.comm.encode().hex(), r.kind,
                   Path(r.release).name.encode().hex(), r.release.encode().hex()))
        print('CODEXHUB_PROCESS_PREFLIGHT_STATUS=' + ('ready' if success else 'failed'))
        print('CODEXHUB_PROCESS_PREFLIGHT_COUNT=%d' % len(rows))
        print('CODEXHUB_PROCESS_PREFLIGHT_REASON=' + reason)
    else:
        print('CODEXHUB_PROCESS_TERMINATION_STATUS=' + ('stopped' if success else 'failed'))
        print('CODEXHUB_PROCESS_TERMINATION_TARGETED=%d' % len(approved))
        print('CODEXHUB_PROCESS_TERMINATION_STOPPED=%d' % (len(approved) if success else 0))
        print('CODEXHUB_PROCESS_TERMINATION_FORCED=%d' % gate.kills)
        print('CODEXHUB_PROCESS_TERMINATION_REASON=' + reason)
    sys.exit(0 if success else 4)
