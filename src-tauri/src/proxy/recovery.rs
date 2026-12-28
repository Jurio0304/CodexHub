//! A port number never grants authority. Only the original guardian can signal its parent.
use super::{store, Saved};
use crate::{ssh, AppPaths};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

const GUARD: &str = include_str!("tunnel_guard.py");
const CLIENT: &str = include_str!("tunnel_request.py");
const STORAGE: &str = "Could not save the verified SSH tunnel identity.";
const CHECK: &str = "Could not contact the previous tunnel guard over SSH.";
pub(super) const PROTECTED: &str = "Remote port is busy. The listener is protected or could not be identified. No connection was closed.";
pub(super) const WAIT: &str =
    "The previous tunnel is still active or closing. Waiting to retry safely.";
pub(super) const CHECKING: &str = "Checking the previous tunnel and its active connections.";
pub(super) const RELEASING: &str = "Requesting guarded release of the previous tunnel.";
pub(super) const RECONNECTING: &str =
    "The original port is free. Reconnecting and verifying the proxy.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum PortOwner {
    Free,
    Active,
    Recoverable,
    Protected,
    Unknown,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Fingerprint {
    boot: String,
    uid: u32,
    parent: u32,
    start: u64,
    priv_start: u64,
    #[serde(rename = "priv")]
    monitor: u32,
    keeper: u32,
    born: u64,
    scope: String,
    inode: u64,
    port: u16,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    tunnel: String,
    local_pid: u32,
    remote: Fingerprint,
}

pub(super) fn hex(value: &str, n: usize) -> bool {
    value.len() == n
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl Receipt {
    pub(super) fn ssh_pid(&self) -> u32 {
        self.remote.parent
    }

    pub fn parse(data: &str, tunnel: String, local_pid: u32, port: u16) -> Option<Self> {
        if data.len() > 768 {
            return None;
        }
        let remote = serde_json::from_str(data).ok()?;
        let receipt = Self {
            remote,
            tunnel,
            local_pid,
        };
        receipt.valid(port).then_some(receipt)
    }

    fn valid(&self, port: u16) -> bool {
        let r = &self.remote;
        let prefix = format!("/user.slice/user-{}.slice/session-", r.uid);
        let group = r
            .scope
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(".scope"));
        hex(&self.tunnel, 32)
            && self.local_pid > 1
            && self.local_pid <= i32::MAX as u32
            && r.port == port
            && port >= 1024
            && r.uid > 0
            && r.inode > 0
            && uuid::Uuid::parse_str(&r.boot).is_ok()
            && r.monitor > 1
            && r.parent > 1
            && r.keeper > 1
            && r.parent != r.keeper
            && r.parent != r.monitor
            && r.monitor != r.keeper
            && r.priv_start > 0
            && r.priv_start <= r.start
            && r.start <= r.born
            && group.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    }
}

// This shell command travels on stdin. Only the public per-connection nonce appears in argv.
pub(super) fn handshake(port: u16, tunnel: &str) -> String {
    let program = GUARD.replace("\r\n", "\n").replace('\'', "'\\''");
    format!("exec python3 -I -B -u -c '{program}\nmain(int(sys.argv[1]),sys.argv[2])' {port} {tunnel}\n")
}

// An installation UUID alone may be copied with a database. Bind the capability to the
// OS credential store, app directory, exact SSH target, local child and Linux incarnation.
fn capability(
    install: &str,
    scope: &str,
    identity: &str,
    secret: &str,
    receipt: &Receipt,
) -> Result<String, String> {
    let data = serde_json::to_vec(&(
        "codexhub-guardian-v1",
        install,
        scope,
        identity,
        receipt,
        secret,
    ))
    .map_err(|_| STORAGE)?;
    Ok(format!("{:x}", Sha256::digest(data)))
}

pub(super) fn register(
    paths: &AppPaths,
    cfg: &Saved,
    receipt: &Receipt,
    secret: &str,
) -> Result<String, String> {
    if cfg.adoption.is_some() || !receipt.valid(cfg.port) {
        return Err(STORAGE.into());
    }
    let db = store::database(paths)?;
    db.execute(
        "INSERT OR IGNORE INTO proxy_installation(singleton,id) VALUES(1,?1)",
        [uuid::Uuid::new_v4().simple().to_string()],
    )
    .map_err(|_| STORAGE)?;
    let install: String = db
        .query_row(
            "SELECT id FROM proxy_installation WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .map_err(|_| STORAGE)?;
    if !hex(&install, 32) {
        return Err(STORAGE.into());
    }
    let scope = store::owner(paths);
    let key = capability(&install, &scope, &cfg.identity, secret, receipt)?;
    let data = serde_json::to_string(&(&scope, &cfg.identity, receipt)).map_err(|_| STORAGE)?;
    db.execute(
        "INSERT INTO proxy_guard_receipts(host_id,receipt) VALUES(?1,?2)
        ON CONFLICT(host_id) DO UPDATE SET receipt=excluded.receipt",
        params![cfg.host_id, data],
    )
    .map_err(|_| STORAGE)?;
    Ok(key)
}

fn lookup(paths: &AppPaths, cfg: &Saved) -> Result<Option<(Receipt, String)>, String> {
    if cfg.adoption.is_some() {
        return Ok(None);
    }
    let db = store::database(paths)?;
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT installation.id, r.receipt FROM proxy_guard_receipts r
         JOIN proxy_installation installation ON installation.singleton=1 WHERE r.host_id=?1",
            [&cfg.host_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| STORAGE)?;
    let Some((install, data)) = row else {
        return Ok(None);
    };
    let Ok((scope, identity, receipt)) = serde_json::from_str::<(String, String, Receipt)>(&data)
    else {
        return Ok(None);
    };
    if !hex(&install, 32)
        || scope != store::owner(paths)
        || identity != cfg.identity
        || !receipt.valid(cfg.port)
    {
        return Ok(None);
    }
    let secret = store::credential(paths, &identity, false)?;
    let key = capability(&install, &scope, &identity, &secret, &receipt)?;
    Ok(Some((receipt, key)))
}

// PID reuse or lack of permission may delay cleanup, but can never authorize it.
#[cfg(windows)]
fn child_gone(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    // SAFETY: query-only handle, closed here if returned. ERROR_INVALID_PARAMETER means no such PID.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            std::io::Error::last_os_error().raw_os_error() == Some(87)
        } else {
            CloseHandle(handle);
            false
        }
    }
}

#[cfg(unix)]
fn child_gone(pid: u32) -> bool {
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    // SAFETY: a positive PID and signal zero only test existence. Only ESRCH means absent.
    pid > 1
        && pid <= i32::MAX as u32
        && unsafe { kill(pid as i32, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(3)
}

enum Request<'a> {
    Inspect,
    Recover,
    PreviewCleanup,
    Force(&'a str),
}

fn request_script(receipt: &Receipt, key: &str, request: Request<'_>) -> Result<String, String> {
    let port = receipt.remote.port;
    if !receipt.valid(port) || !hex(key, 64) {
        return Err(CHECK.into());
    }
    let keeper = receipt.remote.keeper;
    let tunnel = &receipt.tunnel;
    let action = match request {
        Request::Inspect => "?".to_owned(),
        Request::Recover => "!".to_owned(),
        Request::PreviewCleanup => "P".to_owned(),
        Request::Force(nonce) if hex(nonce, 32) => format!("F{nonce}"),
        Request::Force(_) => return Err(CHECK.into()),
    };
    Ok(format!("set +x\npython3 -I -B - 2>/dev/null <<'CODEXHUB_GUARD_REQUEST'\n{CLIENT}\nprint('CODEXHUB_GUARD=' + request({port},{keeper},'{tunnel}',b'{key}',b'{action}'))\nCODEXHUB_GUARD_REQUEST\n")
        .replace("\r\n", "\n"))
}

fn guard_reply(output: &str) -> Result<&str, String> {
    let mut replies = output
        .lines()
        .filter_map(|s| s.strip_prefix("CODEXHUB_GUARD="));
    let first = replies.next();
    if replies.next().is_some() {
        return Err(CHECK.into());
    }
    first.ok_or_else(|| CHECK.into())
}

fn response(output: &str, release: bool, gone: bool) -> Result<PortOwner, String> {
    match guard_reply(output)? {
        "free" => Ok(PortOwner::Free),
        "unknown" => Ok(PortOwner::Unknown),
        "protected" if !release && !gone => Ok(PortOwner::Active),
        "protected" => Ok(PortOwner::Protected),
        "owned" if !release => Ok(if gone {
            PortOwner::Recoverable
        } else {
            PortOwner::Active
        }),
        "waiting" | "live" => Err(WAIT.into()),
        _ => Err(CHECK.into()),
    }
}

fn send(alias: &str, receipt: &Receipt, key: &str, request: Request<'_>) -> Result<String, String> {
    let budget = if matches!(request, Request::Inspect) {
        25_000
    } else {
        35_000
    };
    let script = request_script(receipt, key, request)?;
    let out = ssh::run_ssh_script(alias, &script, budget).map_err(|_| CHECK)?;
    if !out.success() {
        return Err(CHECK.into());
    }
    Ok(out.stdout)
}

fn contact(alias: &str, receipt: &Receipt, key: &str, release: bool) -> Result<PortOwner, String> {
    let gone = child_gone(receipt.local_pid);
    if release && !gone {
        return Ok(PortOwner::Active);
    }
    let request = if release {
        Request::Recover
    } else {
        Request::Inspect
    };
    response(&send(alias, receipt, key, request)?, release, gone)
}

// The WebView cannot select a PID, port or guardian. Re-read the full receipt on confirmation.
pub(super) fn manual_request(
    paths: &AppPaths,
    cfg: &Saved,
    cancel: &CancellationToken,
    confirmation: Option<(&Receipt, &str)>,
) -> Result<(Receipt, String), String> {
    use super::cleanup::{CHANGED, UNVERIFIED};
    let (receipt, key) = lookup(paths, cfg)?.ok_or(UNVERIFIED)?;
    let request = match confirmation {
        None => Request::PreviewCleanup,
        Some((expected, nonce)) if expected == &receipt => Request::Force(nonce),
        Some(_) => return Err(CHANGED.into()),
    };
    if !child_gone(receipt.local_pid) || cancel.is_cancelled() {
        return Err(CHANGED.into());
    }
    let out = send(&cfg.alias, &receipt, &key, request).map_err(|_| UNVERIFIED)?;
    let reply = guard_reply(&out).map_err(|_| UNVERIFIED)?;
    Ok((receipt, reply.to_owned()))
}

// A preview cannot request release. Pin this observation across the worker's second lookup.
pub(super) struct Observation {
    pub owner: PortOwner,
    tunnel: Option<String>,
}

pub(super) fn inspect(paths: &AppPaths, cfg: &Saved) -> Result<Observation, String> {
    let Some((receipt, key)) = lookup(paths, cfg)? else {
        return Ok(Observation {
            owner: PortOwner::Unknown,
            tunnel: None,
        });
    };
    let owner = contact(&cfg.alias, &receipt, &key, false)?;
    Ok(Observation {
        owner,
        tunnel: Some(receipt.tunnel),
    })
}

pub(super) fn reclaim(
    paths: &AppPaths,
    cfg: &Saved,
    seen: &Observation,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if seen.owner != PortOwner::Recoverable
        || !cfg.options.auto_recover
        || cfg.adoption.is_some()
        || !cfg.enabled
        || cfg.paused
        || cfg.restore_pending
    {
        return Err(PROTECTED.into());
    }
    let Some((receipt, key)) = lookup(paths, cfg)? else {
        return Err(PROTECTED.into());
    };
    if seen.tunnel.as_ref() != Some(&receipt.tunnel) {
        return Err(PROTECTED.into());
    }
    if cancel.is_cancelled() {
        return Err("Cancelled.".into());
    }
    match contact(&cfg.alias, &receipt, &key, true)? {
        PortOwner::Free => Ok(()),
        PortOwner::Active => Err(WAIT.into()),
        _ => Err(PROTECTED.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DATA: &str = r#"{"port":26111,"uid":1003,"boot":"ea2d9d16-c22d-47fd-b27a-0785de30d497","parent":444,"priv":443,"priv_start":123,"start":127,"keeper":445,"born":129,"scope":"/user.slice/user-1003.slice/session-456.scope","inode":889800}"#;

    #[test]
    fn capabilities_are_bound_to_every_incarnation_and_installation() {
        let receipt = Receipt::parse(DATA, "a".repeat(32), 20001, 26111).unwrap();
        let key = capability("installation", "app", "target", "fixture", &receipt).unwrap();
        for (install, app, host, token) in [
            ("other", "app", "target", "fixture"),
            ("installation", "dev", "target", "fixture"),
            ("installation", "app", "other", "fixture"),
            ("installation", "app", "target", "different"),
        ] {
            assert_ne!(
                capability(install, app, host, token, &receipt).unwrap(),
                key
            )
        }
        let mut replaced = receipt.clone();
        replaced.remote.inode += 1;
        assert_ne!(
            capability("installation", "app", "target", "fixture", &replaced).unwrap(),
            key
        );
        let read = request_script(&receipt, &key, Request::Inspect).unwrap();
        assert!(read.contains(",b'?'"));
        assert!(!read.contains("pidfd_send_signal"));
        assert!(!read.contains(",b'!'"));
        assert!(!handshake(26111, &receipt.tunnel).contains(&key));
        assert!(!serde_json::to_string(&receipt).unwrap().contains(&key));
        assert!(request_script(&receipt, "invalid'", Request::Recover).is_err());
        let preview = request_script(&receipt, &key, Request::PreviewCleanup).unwrap();
        assert!(preview.contains(",b'P')") && !preview.contains("pidfd_send_signal"));
        assert!(request_script(&receipt, &key, Request::Force("bad'")).is_err());
        let nonce = "c".repeat(32);
        let force = request_script(&receipt, &key, Request::Force(&nonce)).unwrap();
        assert!(force.contains(&format!(",b'F{nonce}')")));
        for invalid in [
            DATA.replace("1003.slice", "123.slice"),
            DATA.replace("26111", "26112"),
            DATA.replace("444", "445"),
            DATA.replace("889800", "0"),
        ] {
            assert!(Receipt::parse(&invalid, "a".repeat(32), 20001, 26111).is_none());
        }
        assert!(Receipt::parse(DATA, "bad'".into(), 20001, 26111).is_none());
        assert!(!child_gone(std::process::id()));
    }

    #[test]
    fn protocol_keeps_busy_and_ambiguous_replies_safe() {
        assert_eq!(
            response("CODEXHUB_GUARD=owned", false, true),
            Ok(PortOwner::Recoverable)
        );
        assert_eq!(
            response("CODEXHUB_GUARD=owned", false, false),
            Ok(PortOwner::Active)
        );
        assert_eq!(
            response("CODEXHUB_GUARD=protected", false, true),
            Ok(PortOwner::Protected)
        );
        for line in [
            "live",
            "waiting",
            "owned",
            "sent",
            "free\nCODEXHUB_GUARD=free",
            "secret",
        ] {
            assert!(response(&format!("CODEXHUB_GUARD={line}"), true, true).is_err());
        }
        assert_eq!(
            response("CODEXHUB_GUARD=free", true, true),
            Ok(PortOwner::Free)
        );
    }

    #[test]
    fn migration_defaults_to_guarded_recovery_without_trusting_old_ownership() {
        let options: super::super::Options = serde_json::from_str(
            r#"{"remotePort":26111,"autoReconnect":true,"restoreOnStartup":false}"#,
        )
        .unwrap();
        assert!(options.auto_recover);
        let paths = AppPaths::for_tests();
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let mut cfg = Saved {
            host_id: "fixture".into(),
            alias: "fixture".into(),
            identity: "target".into(),
            options,
            port: 26111,
            enabled: true,
            paused: false,
            restore_pending: false,
            installed: true,
            legacy: false,
            adoption: None,
            detached: false,
        };
        assert_eq!(inspect(&paths, &cfg).unwrap().owner, PortOwner::Unknown);
        let receipt = Receipt::parse(DATA, "a".repeat(32), 20001, 26111).unwrap();
        let key = register(&paths, &cfg, &receipt, "fixture-secret").unwrap();
        let stored: String = store::database(&paths)
            .unwrap()
            .query_row("SELECT receipt FROM proxy_guard_receipts", [], |r| r.get(0))
            .unwrap();
        assert!(!stored.contains(&key) && !stored.contains("fixture-secret"));
        cfg.identity = "different".into();
        let observation = inspect(&paths, &cfg).unwrap();
        assert_eq!(observation.owner, PortOwner::Unknown);
        cfg.options.auto_recover = false;
        assert_eq!(
            reclaim(&paths, &cfg, &observation, &CancellationToken::new()).unwrap_err(),
            PROTECTED
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn guard_protocol_and_isolated_proc_fixtures() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        // Syntax check only. Never run a guard on the developer's actual processes.
        let mut sh = Command::new("sh")
            .arg("-n")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        sh.stdin
            .take()
            .unwrap()
            .write_all(handshake(26111, &"a".repeat(32)).as_bytes())
            .unwrap();
        assert!(sh.wait().unwrap().success());
        let tests =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/test-proxy-guard.py");
        assert!(Command::new("python3")
            .args(["-I", "-B"])
            .arg(tests)
            .status()
            .unwrap()
            .success());
    }
}
