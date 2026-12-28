# CodexHub Known Limitations

Date: 2026-10-12

## macOS

macOS release-build support is merged, and its real-device validation baseline was completed. The v0.5.5 artifact remains unsigned/ad-hoc until Apple Developer ID signing and notarization are configured. First launch may require Control-click > Open or Privacy & Security approval after the user confirms the file came from the project GitHub Release.

The following macOS limitations remain:

- Gatekeeper behavior for unsigned/ad-hoc release artifacts.
- Developer ID signing and notarization are not configured.
- Future changes to lifecycle, packaging, SSH path handling, or Codex App handoff must re-run the real Mac checklist in `docs/macos-support.md`.

## Linux Desktop

Linux desktop support targets Ubuntu/Debian x86_64 and arm64 `.deb` packages first. After real Linux desktop validation, signed `.deb` assets are included in the stable updater feed as `linux-x86_64` and `linux-aarch64`.

The following Linux desktop limitations remain:

- rpm, AppImage, Snap, and Flatpak packages are not in scope for v0.5.5.
- Linux packages require real Ubuntu/Debian desktop validation before broad distribution.
- Package-repository, Snap, Flatpak, and rpm upgrade paths remain later work.

## Codex App Integration

No public stable API was found for either of these local App actions:

- Automatically adding or enabling an SSH host inside Codex App.
- Forcing the local ChatGPT/Codex App to reconnect to an SSH remote.

After a profile is applied, CodexHub can use SSH to send `SIGTERM` to strictly confirmed Codex processes owned by the current remote UID. The default mode targets App services and preserves interactive CLI/exec sessions; users may skip reload or explicitly acknowledge stopping all confirmed remote Codex sessions. This can prompt the local App to establish a replacement service, but it does not control the local App itself.

If no replacement App service is observed within 15 seconds, the saved configuration remains active and the result directs the user to `Settings > Codex > Connections` in the local ChatGPT/Codex App. Profile and proxy changes may reload App services, and there is no standalone Host reload button.

### Proxy tunnels

Windows adoption supports verified forwards owned by the recognized `start-tunnels.ps1` supervisor. Manual **Refresh & adopt** adopts compatible tunnels for checked hosts, or for the visible list if none are checked. CodexHub backs up the script and makes it skip only adopted aliases. Unverified or unrelated forwards stay outside CodexHub's control.

Adoption preserves the running SSH connection, original ports and remote settings without restarting ChatGPT. The original access rules remain in effect. Other users on the server may still reach a shared loopback proxy. Adopted forwards have no CodexHub relay authentication, destination filtering or traffic counters. Automatic reconnection requires the original ports to be available. **Pause** and **Stop** close the forward while keeping the settings and adoption record. The original script continues to skip that alias.

New authenticated tunnels require a local unauthenticated HTTP CONNECT proxy on IPv4 loopback, a working credential store and trusted, noninteractive OpenSSH access. Auto mode tries the Windows static proxy first when eligible. PAC scripts and authenticated upstream proxies are unsupported. Linux hosts need Python 3.6+, curl, readable TCP listener information under `/proc/net`, and permission to forward ports. The official-site check measures tunnel setup and reachability, independent of model access or account quota.

The private proxy file belongs to the remote SSH user. Other processes with the same UID and administrators may read it. Existing terminal shells may retain previously exported variables until reopened. Creating a separate authenticated tunnel may leave an older forward accessible. Use **Stop** to restore the authenticated tunnel's previous settings before changing the SSH target or switching installations.

Automatic release and manual cleanup require a dedicated, non-root Linux SSH login with one reverse forward, readable process metadata, a dedicated systemd session under cgroup v2, abstract Unix sockets and kernel support for `pidfd_open` and `pidfd_send_signal`. The helper supports unified and standard hybrid cgroup layouts when the v2 session is visible. If `ss` is absent or omits cgroup information, the helper can verify listener ownership through the kernel's `INET_DIAG_CGROUP_ID`. On x86_64 Linux, a system Python such as 3.8 that lacks pidfd APIs can use the equivalent kernel calls. If the host blocks these checks, the session is ambiguous or the SSH login carries additional forwards, CodexHub leaves the listener alone. Automatic port allocation may select a different port.

The release preference applies to new tunnels and is sent over the current connection when changed. An unreachable helper retains the last policy it received. Recovery waits when it sees an active client, a proxy response, or an ambiguous local SSH process. SSH routing failures must clear before the desktop can reconnect. A successful proxy check verifies the authenticated route independently of the ChatGPT Remote WebSocket.

**Force cleanup and reconnect** can interrupt requests on the verified old tunnel even when its client sockets still show as established. The byte counters on the current row cannot establish whether the old tunnel is idle. The action requires a compatible guardian and a working independent SSH connection. Guardians started by v0.6.2 or earlier lack the manual protocol. Start a new authenticated tunnel after upgrading to enable manual cleanup. Each confirmation is single-use and expires after 90 seconds or when the tunnel changes. If a new client arrives, check again before confirming.

Both tunnel types require CodexHub and the local proxy to stay running. **Minimize to tray** keeps forwarding active. **Quit** stops managed forwards. At the next launch, including **Launch at login**, CodexHub restores only enabled, unpaused tunnels with startup recovery selected.

CodexHub never reads or writes local ChatGPT/Codex App private files, databases, sockets, caches, or IPC. The normal host-registration fallback still uses verified SSH aliases, copyable commands, and manual App settings steps.

If Codex App supports a public documented SSH deep link on the tester's machine, CodexHub may present it as a convenience only after writing `~/.ssh/config`. It must not depend on undocumented Codex App files, databases, sockets, or private IPC.

## Resource Monitoring

Each host resource sample defaults to a 30-second timeout, including SSH connection setup and the remote probe. The Monitor toolbar lets users persist a timeout from 1 to 60 seconds, independently of the 15–300 second automatic refresh interval. Both numeric fields save on blur or Enter, allowing users to clear and type a complete value before it is normalized; Escape restores the saved value. The sample timeout remains editable when automatic refresh is off and also applies to manual refreshes. Single-host and batch tests on the Hosts page use the same setting for the initial SSH check, each parallel remote probe group, and the concurrent latest-version lookup.

Storage monitoring requires GNU `df` with `--output`, GNU-compatible `stat`, and a compatible `timeout` command on the Linux remote. It aggregates available / total capacity across mounted local block-device filesystems, deduplicating their kernel device identities. The tooltip lists included filesystems. Memory, firmware, overlay, loop images, virtual/network FUSE mounts, and storage pools without a local block-device source are excluded. Unmounted devices have no mounted-filesystem availability and remain outside this capacity sum; directory sizes, user quotas, and inode exhaustion are also outside it. Unavailable capacity includes filesystem-reserved blocks. The complete storage probe has a two-second deadline plus a one-second forced-stop grace; failed or incomplete data remains partial while other metrics continue. Cached readings retain their original sample time in the tooltip.

## Workspace Terminal And Files

Files uses the first live Terminal window's host when one exists. With no live Terminal, it opens the real local filesystem at `C:/` on Windows and `/` on macOS/Linux. This is a user-operated file manager: it can browse, preview, copy, and transfer every file the current OS user can access, including sensitive files the user deliberately selects. Local browsing and mutations use Rust filesystem APIs with fresh entry references; local links and special files are visible but excluded from copy, move, delete, and recursive traversal.

Workspace deliberately uses the local system OpenSSH client and the user's alias; it has no remote daemon, does not parse private keys, and cannot preserve a foreground process or terminal screen across a network loss. Reconnection always creates a new shell and never replays input. For aliases whose resolved `ssh -G` output has `remotecommand none`, CodexHub can validate the nonce-bound shell PID's `/proc/<pid>/cwd` through SFTP; if `/proc` is unavailable it may use a canonicalized OSC 7 candidate. A last verified cwd can be restored only under that same no-`RemoteCommand` condition. Aliases with `RemoteCommand`, an inspection failure, unsupported control characters in the path, or an unavailable SFTP session retain a clear unavailable state instead.

The first terminal renderer is UTF-8. Terminal bytes remain opaque until xterm, but a non-UTF-8 remote locale can render poorly. Remote non-UTF-8 file names are visible as read-only placeholders and cannot be changed. The `/proc` PID probe and OSC 7 are optional, are never inferred from a prompt, and still require matching-host SFTP verification; without it, Split cwd follow remains disabled.

Files transfer queues support regular-file uploads and downloads for local and remote targets. Directory and symbolic-link picker sources are explicitly rejected before any queue item is created, so no partial directory tree is sent. Recursive search is bounded and does not follow symlinks. HTML and SVG previews remain inert text/metadata; Workspace never executes file content.

Remote transfer verification requires SSH command execution with a POSIX `sh` and at least one of `sha256sum`, `shasum`, or `openssl`; resume-prefix verification also requires `head` and `wc`. Restricted SFTP-only accounts or missing tools cause an explicit verification failure, retaining the partial file for retry. Verification never falls back to downloading the file or comparing only its size. The server still reads its own file to compute the digest; Transfers shows this as the existing task's verification stage.

The SFTP protocol does not provide a portable cross-server atomic no-replace rename primitive. When the server advertises OpenSSH `hardlink@openssh.com`, CodexHub uses its create-if-absent hard-link operation followed by source unlink for regular-file recovery moves; this closes the overwrite race for that supported case. Without the extension, or for directory/symlink and other non-regular move boundaries, delete, overwrite, rename, and restore are refused rather than silently downgraded to an unsafe rename. A separately prepared permanent purge is limited to a managed recovery directory and unlinks symlinks without traversing them. Recovery commands reopen an alias-bound Files session from the persisted host ID and alias, and block if that identity no longer matches.

Transfer rows survive an app restart, while local-picker grants and live SFTP handles do not. Resuming or retrying an unbound interrupted transfer requires the user to select the original local source or destination again, provide a matching active Files session, and pass durable fingerprint and parent-boundary checks. CodexHub does not resume from a stored browser path or silently reuse a prior local authorization.

The explicit opt-in `live_100mib_upload_download_with_resume` backend test has passed against a user-authorized Linux host: a 100 MiB file was uploaded and downloaded through the real `FileSessions` and `TransferIo` workers, both directions paused at 40 MiB and resumed, and the full SHA-256 matched. A separate connection running the same remote verification script returned a 65-byte digest line and received less than 3 KiB according to OpenSSH counters. This covers backend SFTP transfer and verification; real PTY allocation, SSH config edge cases, host-key behavior, disconnect/reconnect, GUI progress, and assistive-technology checks still require explicit live acceptance and real Windows/macOS/Linux devices.

## Managed Runtime Versions And Disk Cleanup

For a CodexHub-managed standalone installation, runtime reconciliation keeps `~/.codex-hub/codex-target` on the canonical executable selected through `~/.codex/packages/standalone/current`: `bin/codex` for local and current official package releases, including the official package's exact `codex -> bin/codex` compatibility link, or `codex` for the legacy official layout. It accepts the operation only when the target, managed launcher, and login-shell `codex` command report one version. Update treats both the active version and a separately verified pre-operation `standalone/current` version as minimums and records the latter's exact release entry/layout. Install/update stages and reconciliation also re-read current, active, and login-shell versions under a shared current-user writer lock, then reject a candidate or post-write state below the highest verified comparable version. Profile apply captures the login-shell-visible version before writing the managed launcher, so neither path may reactivate a lower runtime version.

Old-version cleanup is limited to direct `releases/<entry>` directories with exactly one canonical executable layout and an entry matching the verified binary version. Install and Profile apply still require a valid `.codexhub-managed-release` marker. Only a user-triggered Update, and only after its new runtime passes final verification, may atomically adopt an unmarked release that is strictly older than that verified version. Eligible Update objects are removed from active runtime paths by moving them into a timestamped `~/.codex-hub/deletion-backups/` directory; the backup is retained and is not automatically purged. Same/newer versions and any existing invalid marker are preserved. CodexHub also retains the canonical current release, the target-protected release, and any release used by a current-SSH-UID process; an otherwise eligible in-use old version may be marked for cleanup on a later retry. Preserved `~/.codex-hub/codex-original.<timestamp>.<pid>` launcher captures always require their exact `.codexhub-managed-capture` sidecar, so historical unmarked captures are never adopted.

If the shared writer lock is active or cannot be verified, an object changes during verification, both supported binary layouts coexist, the backup is not on the same filesystem, or any other identity check is ambiguous, cleanup is deferred instead of guessing. Install/Profile managed-only cleanup still requires `/proc` to bind UID/PID/starttime/executable identity for every current-user process. The reversible staged-Update path has one narrow exception when `/proc/<pid>/exe` is unreadable: two stable reads may classify the process as an `sshd` session (with a non-empty `sshd: ` argv0 suffix), `(sd-pam)`, `sftp-server`, `fusermount3`, an exact `/usr/lib/systemd/systemd --user` or `/lib/systemd/systemd --user` process with no extra argument, or a zombie whose state is `Z`, command line is empty, `Threads` count is exactly one, and task directory contains only its leader TID. The initial PID/starttime/state/comm/full-command-line/class snapshot, unreadable executable, and both zombie single-thread proofs where applicable must match at every later release and capture check; a numeric TID that disappears after task-glob expansion is treated as a race. A new PID, changed identity, readable replacement executable, unknown process, multi-thread zombie, or Codex-like process still defers cleanup. The result reports `ignoredSessionProcesses` so this exception is visible. Releases and captures are quarantined within their own managed parent with GNU `mv -T -n` before repeated safety checks; no-replace support is mandatory. Its probe accepts the collision return codes used by GNU coreutils 8.x and 9.4 only after exact collision-file verification and an independent successful positive move, while every other failure remains blocking. Uncertain partial removal is never restored to an executable path. Cleanup receives a dedicated 360-second SSH budget because its cost grows with the number of release and capture candidates. The official installer separately uses a 360-second outer SSH budget and a 240-second downloaded-installer limit; other SSH commands keep the normal 120-second limit. The active verified runtime remains unchanged, and a later successful Update or Profile apply retries cleanup. Staged Update backups keep consuming the same disk space until the user explicitly deletes them after inspection; the current release does not provide an independent backup-management button.

## Remote Host Requirements

The documented Codex App remote flow targets Linux remote machines with SSH access, POSIX `/bin/sh` behavior, writable home directory, GNU coreutils-compatible `mv -T -n`, and `scp` support. Post-apply reload also requires readable `/proc/<pid>/status`, `stat`, `comm`, and `cmdline` for current-user processes plus `id`, `awk`, `sed`, `tr`, `grep`, and `sleep`. Managed-runtime locking and cleanup additionally require `ln`, `od`, `stat` starttime, canonical path checks, and normally a reliable `/proc/<pid>/exe`; only the staged-Update session-helper exception described above may proceed without that executable link. Missing or ambiguous identity evidence outside that exception is preserved and reported for manual recovery. Windows remote hosts are not an MVP target.

Remote Codex install/update also expects a writable `~/.local/bin` and `~/.codex`. CodexHub tries four methods sequentially on each host: the strict-TLS official standalone installer, a validated remote npmmirror native package, remote npm with the npmmirror registry and user-owned prefix, then a locally downloaded and validated native package uploaded with SCP. When an eligible local loopback HTTP/HTTPS proxy exists, the official stage first opens one temporary SSH reverse tunnel per concurrent host; a single reverse listener cannot be shared across unrelated remote machines. Tunnel/network failure falls back to direct access before the mirror chain, and authenticated, SOCKS, or non-loopback proxies are not supported. The mirror-native methods need `python3`, `tar`, and a supported Linux CPU architecture (`x86_64` or `aarch64`); the npm method needs remote npm; the local-upload fallback still needs working SSH/SCP. A method-level success is provisional until final path/version/shell verification passes.

A shared runtime-writer rejection stops installation on that host: remaining installation methods, runtime reconciliation, and cleanup are skipped while final read-only state probes still refresh Host readiness. Live progress and retained task summaries preserve the lock or version-state rejection instead of promising another download method. A live lock owner, including an installer still running after its SSH connection ended, stays protected; the existing lock protocol reclaims only owners confirmed stale through UID/PID/starttime checks.

Some SSH non-interactive shells do not read user startup files, so a plain `ssh <HostAlias> 'codex --version'` may still miss the repaired PATH until the next login or interactive shell. CodexHub repairs `.bashrc` or `.zshrc`, `.profile`, and existing `.bash_profile` / `.zprofile`; the resolver also checks known user install roots directly. Host probes resolve the login shell from `$SHELL` or the passwd database, then inspect the current, login, and supported interactive shell contexts with marker-filtered output so startup banners cannot corrupt the result. This detects custom Node paths initialized only by `.bashrc` or `.zshrc`, while retaining bounded SSH timeouts and safe source/count diagnostics. Install/Update final verification still requires the login-shell command; current non-login shell visibility remains diagnostic and produces a PATH warning without blocking successful runtime verification or old-release cleanup.

If a remote host's CA bundle rejects HTTPS downloads with a self-signed certificate error, the safer long-term fix is to repair that host's trust store. For first-run recovery, CodexHub keeps the official installer strict but may retry npmmirror native package downloads with certificate checks disabled, limited to npmmirror URLs and marked as `npm-mirror-native-insecure-tls` in the task log. If the insecure retry returns HTML instead of package metadata, CodexHub reports the likely captive portal or network authentication issue and continues through the remaining npm-mirror and local-upload fallbacks.

The Hosts / 主机 page owns SSH identity, diagnostics, host tests, and Codex install/update/uninstall actions. Profiles / 配置 owns local profile editing, import/export, API env-var selection, single-host apply, selected-host batch apply, and the associated remote process reload confirmation. There is no independent reload action on Hosts.

Long operations run on backend workers to keep the WebView responsive. Ordinary SSH steps have a 120-second cap. The official installer has 360 seconds, including 240 seconds for the downloaded script. The native mirror has 660 seconds, including 120 seconds for metadata and 420 seconds for the archive. Retries share those download limits. The remote download methods require a working `timeout` command. Other installation methods can still run if the host lacks that tool.

If SSH times out during installation, CodexHub checks the previous remote process and lock before another attempt. A running process or inconclusive check stops automatic retries. Wait for the operation to finish and check SSH connectivity before retrying. An expired lock with a verified, inactive owner is reclaimable on the next normal lock acquisition.

Batch Test and Update use a fixed maximum of six concurrent hosts. Each host has its own result. Install and uninstall remain single-host actions. Single and batch updates preview running processes before changing the runtime. Hosts without affected processes continue automatically after a second check. Selected hosts revalidate exact targets before TERM and any authorized KILL, with up to six cycles and two consecutive stable empty observations before PATH repair. Profile reload remains a separate TERM-only flow.

The scanner uses Python 3 when available. Hosts without Python use a shell fallback that requires readable Linux uptime. Both paths need access to the current user's process identities. Unknown targets, unapproved releases and timeouts block installation. A process that only maps a file from the release or runs an unrelated bundled tool is reported as unknown and receives no signal. A timeout can occur after a signal has been sent. Check the process step for the last reported stage, elapsed time, peak matches and signal counts before retrying. Hiding the progress dialog keeps the task running.

## Skills Path Drift

OpenAI public docs currently show both `.agents/skills` style paths and `~/.codex/skills` references in different Codex pages. MVP follows the product requirement and manages `~/.codex/skills/`, but the backend keeps the skill root configurable and should later detect path support per host.

Window 6 online skill discovery accepts direct GitHub repository URLs and GitHub `tree/<branch>/<skill-path>` subdirectory URLs. The repository is downloaded only after the URL passes the `https://github.com/<owner>/<repo>` allowlist and the clone is validated for `SKILL.md` in the repository root, selected tree subdirectory, or immediate child directories. Remote skill install assumes Linux SSH/SCP targets with `tar`; missing tools are reported in the task log.

## Local Toolchain

This repository contains a Tauri 2 skeleton. Full `pnpm dev` requires local Node/pnpm, Rust stable MSVC toolchain, and WebView2. The current smoke test is dependency-light and validates the skeleton without compiling Rust.

## SSH Config Discovery And Writes

CodexHub may scan `%USERPROFILE%\.ssh\config` to auto-import safe `Host` aliases, but this discovery path is read-only. User-owned unmanaged `Host` blocks must not be modified, deleted, reordered, or reformatted.

Any SSH config write must be explicit, backed up, scoped to a CodexHub-managed marker block, and idempotent. If an alias already exists in an unmanaged block, CodexHub must reject the write instead of overwriting it.

New CodexHub-managed hosts may be bootstrapped with a one-time remote password. CodexHub uses that password only for the current request, does not store it, installs the selected local public key to remote `~/.ssh/authorized_keys`, sets `~/.ssh` and `authorized_keys` permissions, and then verifies key login with system OpenSSH. The modal shows each step in real time and stops on the first failure. Successful OpenSSH checks use `StrictHostKeyChecking=accept-new`, so first-time host keys are trusted automatically while changed host keys still fail.

## No Wrapper Dependency

The user-facing command stays `codex`. A same-name `~/.local/bin/codex` launcher can load the profile environment and the optional Codex-specific proxy file before executing the selected binary. Remote reload uses SSH and Linux `/proc`.

## Security

CodexHub must not store SSH private keys, passphrases, OpenAI tokens, or remote secrets in plaintext. Local profile data may contain a credential-store key reference, but not the credential value. One-time passwords and stored profile API keys can be revealed only through an explicit UI action; the revealed value stays in the active form state and is not written to browser storage or task logs.

Profile API key handling is env-var-first. Remote config writes must use `env_key` / `apiKeyEnvVar` so the remote host reads its own environment variable. When a profile with a stored local credential is explicitly applied, CodexHub writes the value only to the selected host's `~/.codex-hub/env` with restrictive permissions and shell-source backups. The key is never written to remote `~/.codex/config.toml`, `applied-profile.json`, app JSON, or task logs. Probes and profile apply tasks check whether the referenced remote env var exists without printing its value. Reload task history stores only the parsed mode, status, counts, replacement flag, and safe summary; raw SSH stdout/stderr and process command lines are discarded.
