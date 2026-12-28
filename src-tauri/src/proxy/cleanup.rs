//! One confirmed cleanup on the original port. Never persist or retry a forced release.
use super::{host, recovery, transport, worker, Hub, Phase, Saved, Slot, Status};
use crate::{ensure_task_storage_healthy, jobs, run_blocking_command, AppPaths, AppState};
use serde::Serialize;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, State};
use tokio_util::sync::CancellationToken;

pub(super) const CHANGED: &str =
    "Tunnel cleanup expired or the host, tunnel or clients changed. Check again.";
pub(super) const UNVERIFIED: &str =
    "Could not verify tunnel cleanup. Check SSH and the current tunnel status.";
pub(super) const IN_PROGRESS: &str = "Force cleanup is in progress. Checking the confirmed tunnel.";
const LIVE: &str = "The previous proxy responded. Its connections were preserved.";
const WAITING: &str = "The previous tunnel still has a heartbeat or is closing. Try again shortly.";
const BUSY: &str =
    "The previous tunnel did not release its port. Check its status before retrying.";
const UNSUPPORTED: &str = "This tunnel uses an older guard. Manual cleanup becomes available after a new tunnel is established.";
const FREE: &str = "The previous tunnel has already closed. Use Reconnect.";
const TTL: Duration = Duration::from_secs(90);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CleanupPreview {
    confirmation_id: String,
    remote_port: u16,
    ssh_pid: u32,
    connections: u32,
    heartbeat_seconds: u64,
    expires_in_secs: u64,
}

// The desktop confirmation ID and the guardian's single-use nonce are separate.
pub(super) struct Approval {
    id: String,
    nonce: String,
    receipt: recovery::Receipt,
    cfg: Saved,
    created: Instant,
    pub(super) connections: u32,
}

impl Approval {
    fn current(&self, cfg: &Saved) -> bool {
        self.created.elapsed() < TTL && self.cfg == *cfg
    }

    pub(super) fn release(
        self,
        paths: &AppPaths,
        cfg: &Saved,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        if !self.current(cfg) || cancel.is_cancelled() {
            return Err(CHANGED.into());
        }
        worker::validate_target(paths, cfg)?;
        let (_, reply) =
            recovery::manual_request(paths, cfg, cancel, Some((&self.receipt, &self.nonce)))?;
        match reply.as_str() {
            "free" => Ok(()),
            "waiting" => Err(BUSY.into()),
            other => Err(failure(other).into()),
        }
    }
}

fn failure(reply: &str) -> &'static str {
    match reply {
        "live" => LIVE,
        "waiting" => WAITING,
        "changed" => CHANGED,
        "unsupported" => UNSUPPORTED,
        "free" => FREE,
        _ => UNVERIFIED,
    }
}

fn prepare(
    cfg: Saved,
    receipt: recovery::Receipt,
    reply: &str,
) -> Result<(CleanupPreview, Approval), String> {
    let mut fields = reply.split(':');
    if fields.next() != Some("ready") {
        return Err(failure(reply).into());
    }
    let nonce = fields.next().ok_or(UNVERIFIED)?;
    let connections = fields
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or(UNVERIFIED)?;
    let heartbeat_seconds = fields
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or(UNVERIFIED)?;
    if fields.next().is_some() || !recovery::hex(nonce, 32) || heartbeat_seconds < 10 {
        return Err(UNVERIFIED.into());
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let preview = CleanupPreview {
        confirmation_id: id.clone(),
        remote_port: cfg.port,
        ssh_pid: receipt.ssh_pid(),
        connections,
        heartbeat_seconds,
        expires_in_secs: TTL.as_secs(),
    };
    let approval = Approval {
        id,
        nonce: nonce.into(),
        receipt,
        cfg,
        created: Instant::now(),
        connections,
    };
    Ok((preview, approval))
}

fn eligible(slot: &Slot) -> bool {
    let cfg = &slot.saved;
    matches!(slot.status.phase, Phase::Retrying | Phase::Error)
        && slot.status.cleanup_candidate
        && !slot.cleaning
        && cfg.enabled
        && !cfg.paused
        && !cfg.restore_pending
        && !cfg.detached
        && cfg.adoption.is_none()
        && !slot.cancel.is_cancelled()
}

fn take_approval(slot: &mut Slot, id: &str) -> Result<Approval, String> {
    if !eligible(slot)
        || !slot
            .approval
            .as_ref()
            .is_some_and(|a| a.id == id && a.current(&slot.saved))
    {
        return Err(CHANGED.into());
    }
    slot.approval.take().ok_or_else(|| CHANGED.into())
}

#[tauri::command]
pub(crate) async fn preview_proxy_cleanup(
    hub: State<'_, Hub>,
    host_id: String,
) -> Result<CleanupPreview, String> {
    let hub = hub.inner().clone();
    let _permit = hub.parallel.acquire().await.map_err(|_| CHANGED)?;
    let (cfg, cancel) = {
        let mut slots = hub.slots()?;
        let slot = slots
            .get_mut(&host_id)
            .filter(|s| eligible(s))
            .ok_or(CHANGED)?;
        slot.approval = None;
        (slot.saved.clone(), slot.cancel.clone())
    };
    let manager = hub.clone();
    // A preview never cancels the retry worker or requests an automatic release.
    run_blocking_command("preview_proxy_cleanup", move || {
        worker::validate_target(&manager.paths, &cfg)?;
        transport::local_port(&manager.paths)?;
        let (receipt, reply) = recovery::manual_request(&manager.paths, &cfg, &cancel, None)?;
        let (preview, approval) = prepare(cfg, receipt, &reply)?;
        let mut slots = manager.slots()?;
        let slot = slots.get_mut(&host_id).ok_or(CHANGED)?;
        if cancel.is_cancelled()
            || !approval.current(&slot.saved)
            || !(eligible(slot) || slot.status.phase == Phase::Starting)
        {
            return Err(CHANGED.into());
        }
        slot.approval = Some(approval);
        Ok(preview)
    })
    .await?
}

#[tauri::command]
pub(crate) async fn force_reconnect_proxy(
    app: AppHandle,
    host_id: String,
    confirmation_id: String,
) -> Result<Status, String> {
    run_blocking_command("force_reconnect_proxy", move || {
        let hub = app.state::<Hub>();
        let state = app.state::<AppState>();
        ensure_task_storage_healthy(&state)?;
        let _host_guard = crate::services::profile_links::acquire_write_lock(&state)?;
        let h = host(&hub.paths, &host_id)?;
        let mut slots = hub.slots()?;
        let slot = slots.get_mut(&host_id).ok_or(CHANGED)?;
        let approval = take_approval(slot, &confirmation_id)?;
        worker::validate_target(&hub.paths, &slot.saved)?;
        let task = jobs::begin_task(
            &state.task_store,
            state.task_event_sink.as_ref(),
            &format!("proxy-{}", uuid::Uuid::new_v4().simple()),
            &host_id,
            &h.name,
            "Codex proxy · Force cleanup and reconnect",
        )?;
        // Supersede the backoff only after explicit confirmation and successful task creation.
        slot.cancel.cancel();
        slot.cancel = hub.closing.child_token();
        slot.cleaning = true;
        slot.status = slot.saved.status();
        slot.status.phase = Phase::Starting;
        slot.status.message = Some(IN_PROGRESS.into());
        let job = worker::Job::new(
            hub.inner().clone(),
            slot,
            worker::Journal::new(&state, task),
        );
        tauri::async_runtime::spawn(job.with_cleanup(approval).run());
        Ok(slot.status.clone())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::Options;

    const NONCE: &str = "abcdef0123456789abcdef0123456789";

    fn receipt() -> recovery::Receipt {
        let data = r#"{"port":17892,"uid":1003,"boot":"ea2d9d16-c22d-47fd-b27a-0785de30d497","parent":444,"priv":443,"priv_start":123,"start":127,"keeper":445,"born":129,"scope":"/user.slice/user-1003.slice/session-456.scope","inode":889800}"#;
        recovery::Receipt::parse(data, "a".repeat(32), 20001, 17892).unwrap()
    }

    fn fixture() -> (Slot, CleanupPreview) {
        // Restart after Stop may not yet have installed the new proxy settings.
        let cfg = Saved {
            host_id: "host".into(),
            alias: "fixture".into(),
            identity: "target".into(),
            options: Options {
                remote_port: Some(17892),
                auto_recover: false,
                auto_reconnect: true,
                restore_on_startup: true,
            },
            port: 17892,
            enabled: true,
            paused: false,
            restore_pending: false,
            installed: false,
            legacy: false,
            adoption: None,
            detached: false,
        };
        let (preview, approval) =
            prepare(cfg.clone(), receipt(), &format!("ready:{NONCE}:3:492")).unwrap();
        let mut slot = Slot::new(cfg);
        slot.status.phase = Phase::Retrying;
        slot.status.cleanup_candidate = true;
        slot.approval = Some(approval);
        (slot, preview)
    }

    #[test]
    fn approval_is_private_single_use_and_independent_of_automatic_policy() {
        let (mut slot, preview) = fixture();
        let json = serde_json::to_value(&preview).unwrap();
        assert_eq!(json["remotePort"], 17892);
        assert_eq!(json["sshPid"], 444);
        assert_eq!(json["connections"], 3);
        assert_eq!(json["heartbeatSeconds"], 492);
        assert!(!json.to_string().contains(NONCE));
        assert!(!serde_json::to_string(&slot.status)
            .unwrap()
            .contains(&preview.confirmation_id));
        assert!(take_approval(&mut slot, "other").is_err());
        slot.status.phase = Phase::Error;
        let approval = take_approval(&mut slot, &preview.confirmation_id).unwrap();
        assert!(take_approval(&mut slot, &preview.confirmation_id).is_err());
        assert_eq!(approval.nonce, NONCE);
        assert!(!slot.saved.options.auto_recover);
    }

    #[test]
    fn stale_or_ineligible_preview_cannot_interrupt_a_worker() {
        let changes: &[fn(&mut Slot)] = &[
            |s| s.status.phase = Phase::Running,
            |s| s.status.phase = Phase::Starting,
            |s| s.status.cleanup_candidate = false,
            |s| s.cleaning = true,
            |s| s.saved.port += 1,
            |s| s.saved.identity.push('x'),
            |s| s.saved.host_id.push('x'),
            |s| s.saved.enabled = false,
            |s| s.saved.restore_pending = true,
            |s| s.saved.paused = true,
            |s| s.saved.detached = true,
            |s| {
                s.saved.adoption = Some(super::super::store::Adoption {
                    local_port: 7892,
                    original_pid: 22,
                    started: "fixture".into(),
                    pending: false,
                })
            },
            |s| s.approval.as_mut().unwrap().created -= TTL,
        ];
        for change in changes {
            let (mut slot, preview) = fixture();
            change(&mut slot);
            assert!(take_approval(&mut slot, &preview.confirmation_id).is_err());
            assert!(!slot.cancel.is_cancelled());
        }
    }

    #[test]
    fn malformed_responses_and_responsive_proxies_never_grant_approval() {
        let (slot, _) = fixture();
        for reply in [
            "ready:bad:3:492",
            "free",
            "waiting",
            "live",
            "unknown",
            "owned",
            "unsupported",
            &format!("ready:{NONCE}:3:1"),
            &format!("ready:{NONCE}:3:12:extra"),
        ] {
            assert!(prepare(slot.saved.clone(), receipt(), reply).is_err());
        }
        assert_eq!(failure("live"), LIVE);
        assert_eq!(failure("unsupported"), UNSUPPORTED);
        assert_eq!(failure("private-ssh-output"), UNVERIFIED);
    }
}
