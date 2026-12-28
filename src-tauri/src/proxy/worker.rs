use super::{
    cleanup, host,
    recovery::{self, PortOwner},
    remote, store, takeover, transport, Hub, Phase, Saved, Slot, Status,
};
use crate::{
    basic_log, jobs, reload_remote_codex_processes, AppServices, AppState, RemoteCodexReloadMode,
    RemoteCodexReloadStatus, TaskLogLevel, TaskRun, TaskStatus,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

pub(super) struct Journal {
    state: Arc<AppServices>,
    task: Option<TaskRun>,
    automatic: bool,
}

impl Journal {
    pub fn observer(state: &AppState) -> Self {
        Self {
            state: state.services.clone(),
            task: None,
            automatic: false,
        }
    }
    pub fn new(state: &AppState, task: TaskRun) -> Self {
        Self {
            state: state.services.clone(),
            task: Some(task),
            automatic: false,
        }
    }
    // An automatic reconnect runs after the original Start task has already finished.
    fn recovery(&mut self, cfg: &Saved) -> Result<(), String> {
        if self.task.is_none() {
            let h = host(&self.state.paths, &cfg.host_id)?;
            self.task = Some(jobs::begin_task(
                &self.state.task_store,
                self.state.task_event_sink.as_ref(),
                &format!("proxy-{}", uuid::Uuid::new_v4().simple()),
                &cfg.host_id,
                &h.name,
                "Codex proxy · Recovery",
            )?);
            self.automatic = true;
        }
        Ok(())
    }

    fn note(&mut self, message: &str) {
        if let Some(task) = self.task.as_mut() {
            // Bound an outage with many retries to a single, redacted audit trail.
            if task.logs.len() >= 24 || task.logs.last().is_some_and(|log| log.message == message) {
                return;
            }
            task.logs.push(basic_log(
                &task.id,
                task.logs.len() + 1,
                TaskLogLevel::Info,
                message,
            ));
        }
    }
    pub fn finish(&mut self, status: TaskStatus, message: &str) {
        let Some(mut task) = self.task.take() else {
            return;
        };
        self.automatic = false;
        let level = match status {
            TaskStatus::Success => TaskLogLevel::Info,
            TaskStatus::Failed => TaskLogLevel::Error,
            _ => TaskLogLevel::Warn,
        };
        task.status = status;
        task.summary = message.to_string();
        task.ended_at = Some(chrono::Local::now().to_rfc3339());
        task.logs
            .push(basic_log(&task.id, task.logs.len() + 1, level, message));
        if jobs::persist_task(
            &self.state.task_store,
            self.state.task_event_sink.as_ref(),
            &task,
        )
        .is_err()
        {
            eprintln!("Could not finish the proxy task journal.");
        }
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        self.finish(
            TaskStatus::Cancelled,
            "Proxy operation superseded or interrupted.",
        )
    }
}

pub(super) struct Job {
    hub: Hub,
    gate: Arc<tokio::sync::Mutex<()>>,
    cancel: CancellationToken,
    cfg: Saved,
    journal: Journal,
    cleanup: Option<cleanup::Approval>,
}
impl Job {
    pub fn new(hub: Hub, s: &Slot, journal: Journal) -> Self {
        Self {
            hub,
            gate: s.gate.clone(),
            cancel: s.cancel.clone(),
            cfg: s.saved.clone(),
            journal,
            cleanup: None,
        }
    }

    pub(super) fn with_cleanup(mut self, approval: cleanup::Approval) -> Self {
        self.cleanup = Some(approval);
        self
    }

    fn update(&self, f: impl FnOnce(&mut Status)) {
        if let Ok(mut slots) = self.hub.slots() {
            if !self.cancel.is_cancelled() {
                if let Some(slot) = slots.get_mut(&self.cfg.host_id) {
                    f(&mut slot.status)
                }
            }
        }
    }

    fn commit(&self) -> Result<(), String> {
        let mut slots = self.hub.slots()?;
        let s = slots
            .get_mut(&self.cfg.host_id)
            .ok_or("Unknown proxy host.")?;
        if self.cancel.is_cancelled() {
            return Err("Proxy change superseded.".into());
        }
        if self.cfg != s.saved {
            store::save(&self.hub.paths, &self.cfg)?;
            s.saved = self.cfg.clone();
        }
        s.status.remote_port = Some(self.cfg.port);
        s.status.legacy = self.cfg.legacy;
        s.status.adopted = self.cfg.adoption.as_ref().is_some_and(|a| !a.pending);
        s.status.enabled = self.cfg.enabled;
        Ok(())
    }

    pub async fn run(mut self) {
        let _guard = self.gate.clone().lock_owned().await;
        if self.cancel.is_cancelled() {
            return;
        }
        if self.cfg.restore_pending {
            match self.stop().await {
                Ok(manual) => self.complete(true, manual),
                Err(e) => self.failed(&e),
            }
            return;
        }
        let mut retries = 0u32;
        loop {
            if self.cancel.is_cancelled() {
                return;
            }
            self.update(|s| {
                if s.phase != Phase::Running {
                    s.phase = Phase::Starting;
                }
                s.retry_in_secs = None;
                s.retries = retries;
                s.cleanup_candidate = false;
            });
            let started = Instant::now();
            let result = if self.cfg.adoption.is_some() {
                self.follow_original().await
            } else {
                self.follow_authenticated().await
            };
            if self.cancel.is_cancelled() {
                return;
            }
            let error = result.unwrap_or_else(|reason| reason);
            if started.elapsed() > Duration::from_secs(300) {
                retries = 0;
            }
            // Policy-only changes take effect without closing active inference streams.
            if let Ok(slots) = self.hub.slots() {
                if let Some(s) = slots.get(&self.cfg.host_id) {
                    self.cfg.options = s.saved.options.clone();
                }
            }
            if !self.cfg.options.auto_reconnect || terminal_failure(&error) {
                self.failed(&error);
                return;
            }
            if !self.journal.automatic {
                self.journal.finish(
                    TaskStatus::ManualRequired,
                    &format!("{error} Automatic reconnection scheduled."),
                );
            }
            if self.cfg.adoption.is_none() {
                if let Err(e) = self.journal.recovery(&self.cfg) {
                    self.failed(&e);
                    return;
                }
                self.journal.note(&error);
            }
            retries = retries.saturating_add(1);
            for left in (1..=backoff(retries)).rev() {
                self.update(|s| {
                    s.phase = Phase::Retrying;
                    s.message = Some(error.clone());
                    s.retries = retries;
                    s.retry_in_secs = Some(left);
                });
                tokio::select! {
                    _=self.cancel.cancelled()=>return,
                    _=sleep(Duration::from_secs(1))=>{}
                }
            }
        }
    }

    async fn follow_authenticated(&mut self) -> Result<String, String> {
        // Consume before preflight. Even a failed SSH check cannot turn a retry into a force action.
        let cleanup = self.cleanup.take();
        let forced = cleanup.is_some();
        let result = self.connect(cleanup).await;
        if forced || result.is_ok() {
            let mut slots = self.hub.slots()?;
            if let Some(slot) = slots
                .get_mut(&self.cfg.host_id)
                .filter(|_| !self.cancel.is_cancelled())
            {
                slot.cleaning = false;
                slot.approval = None;
            }
        }
        let (mut link, latency, manual) = result?;
        if self.cancel.is_cancelled() {
            return Err("Cancelled.".into());
        }
        self.update(|s| {
            s.local_port = Some(link.upstream);
            s.latency_ms = Some(latency);
            s.recovery_available = Some(link.receipt.is_some());
            s.restart_id = None;
            s.cleanup_candidate = false;
            s.message = None;
        });
        self.complete(false, manual);
        let error = self.monitor(&mut link).await;
        // With both policies off there may be no worker retry to discover a protected
        // fixed port. Offer inspection only. The guardian must still prove ownership.
        self.update(offer_manual_inspection);
        Ok(error)
    }

    fn attached_alive(&self) -> bool {
        self.hub.slots().is_ok_and(|slots| {
            slots
                .get(&self.cfg.host_id)
                .and_then(|s| s.attached.as_ref())
                .is_some_and(|l| l.alive())
        })
    }

    // The original client keeps its current proxy URL. Never edit the launcher or reload Codex.
    async fn follow_original(&mut self) -> Result<String, String> {
        let local = self
            .cfg
            .adoption
            .as_ref()
            .ok_or(takeover::FOREIGN)?
            .local_port;
        let mut child = None;
        let verified = self.hub.slots()?.get(&self.cfg.host_id).is_some_and(|s| {
            s.status.phase == Phase::Running && s.attached.as_ref().is_some_and(|l| l.alive())
        });
        if !self.attached_alive() {
            let _permit = self
                .hub
                .parallel
                .acquire()
                .await
                .map_err(|_| "Tunnel manager stopped.")?;
            let cfg = self.cfg.clone();
            let paths = self.hub.paths.clone();
            let recovery = blocking(move || {
                validate_target(&paths, &cfg)?;
                takeover::recover(&paths, &cfg)
            })
            .await;
            if self.cancel.is_cancelled() {
                return Err("Cancelled.".into());
            }
            if self.cfg.adoption.as_ref().is_some_and(|a| a.pending) {
                if recovery.as_ref().is_err_and(|e| e == takeover::FOREIGN) {
                    self.cfg.enabled = false;
                    self.cfg.adoption = None;
                    self.commit()?;
                    if let Some(slot) = self.hub.slots()?.get_mut(&self.cfg.host_id) {
                        slot.lease = None;
                    }
                } else if recovery.is_ok() {
                    self.cfg.adoption.as_mut().unwrap().pending = false;
                    self.commit()?;
                }
            }
            let original = recovery?;
            if let Some(link) = original {
                let mut slots = self.hub.slots()?;
                if self.cancel.is_cancelled() {
                    return Err("Cancelled.".into());
                }
                slots
                    .get_mut(&self.cfg.host_id)
                    .ok_or(takeover::FOREIGN)?
                    .attached = Some(link);
            } else {
                child = Some(tokio::select! {
                    _=self.cancel.cancelled()=>return Err("Cancelled.".into()),
                    link=transport::forward(&self.cfg.alias, self.cfg.port, local)=>link?,
                });
            }
        }
        if !verified || child.is_some() {
            let alias = self.cfg.alias.clone();
            let port = self.cfg.port;
            let latency = blocking(move || transport::probe_forward(&alias, port, local)).await?;
            if self.cancel.is_cancelled() {
                return Err("Cancelled.".into());
            }
            if !child.as_mut().map_or_else(
                || self.attached_alive(),
                |ssh| matches!(ssh.try_wait(), Ok(None)),
            ) {
                return Err("SSH tunnel disconnected.".into());
            }
            self.update(|s| {
                s.phase = Phase::Running;
                s.latency_ms = Some(latency);
                s.message = None;
            });
            self.journal.finish(
                TaskStatus::Success,
                "Original proxy route verified on the same ports.",
            );
        }
        let mut last_check = Instant::now();
        loop {
            tokio::select! {
                _=self.cancel.cancelled()=>return Ok("Paused.".into()),
                _=sleep(Duration::from_secs(2))=>{}
            }
            let alive = match &mut child {
                Some(ssh) => matches!(ssh.try_wait(), Ok(None)),
                None => self.attached_alive(),
            };
            if !alive {
                return Ok("SSH tunnel disconnected.".into());
            }
            // An upstream outage does not require replacing a healthy SSH process.
            if last_check.elapsed() >= Duration::from_secs(30) {
                let ready = blocking(move || {
                    Ok(crate::services::updater_operations::localhost_proxy_port_is_open(local))
                })
                .await?;
                self.update(|s| {
                    s.phase = if ready { Phase::Running } else { Phase::Error };
                    s.message = (!ready).then(|| "The original local proxy is unavailable.".into());
                });
                last_check = Instant::now();
            }
        }
    }

    fn complete(&mut self, stopped: bool, manual: bool) {
        let msg = if manual {
            "Proxy configuration saved. Reconnect this SSH host in ChatGPT."
        } else if stopped {
            "Proxy stopped and previous remote settings restored."
        } else {
            "Authenticated proxy verified through the remote SSH connection."
        };
        self.update(|s| {
            s.phase = if stopped { Phase::Off } else { Phase::Running };
            s.enabled = !stopped;
            s.needs_reconnect = manual;
            s.message = manual.then(|| msg.to_string());
        });
        self.journal.finish(
            if manual {
                TaskStatus::ManualRequired
            } else {
                TaskStatus::Success
            },
            msg,
        );
    }

    fn failed(&mut self, error: &str) {
        self.update(|s| {
            s.phase = Phase::Error;
            s.retry_in_secs = None;
            s.message = Some(error.to_owned());
        });
        self.journal.finish(TaskStatus::Failed, error);
    }

    async fn stop(&mut self) -> Result<bool, String> {
        let _permit = self
            .hub
            .parallel
            .acquire()
            .await
            .map_err(|_| "Tunnel manager stopped.")?;
        let paths = self.hub.paths.clone();
        let cfg = self.cfg.clone();
        let manual = blocking(move || {
            if !cfg.installed {
                return Ok(false);
            }
            validate_target(&paths, &cfg)?;
            let secret = store::credential(&paths, &cfg.identity, false)?;
            let changed = remote::restore(&cfg.alias, &secret)?;
            Ok(changed && reload(&cfg.alias))
        })
        .await?;
        self.cfg.installed = false;
        self.cfg.enabled = false;
        self.cfg.paused = false;
        self.cfg.restore_pending = false;
        self.commit()?;
        Ok(manual)
    }

    async fn resolve_port(
        &mut self,
        cfg: &mut Saved,
        mut info: remote::Inspection,
    ) -> Result<remote::Inspection, String> {
        if info.port_available {
            return Ok(info);
        }
        self.update(|s| s.message = Some(recovery::CHECKING.into()));
        let paths = self.hub.paths.clone();
        let previous = cfg.clone();
        let seen = blocking(move || recovery::inspect(&paths, &previous)).await?;
        if self.cancel.is_cancelled() {
            return Err("Cancelled.".into());
        }
        match port_decision(
            seen.owner,
            cfg.options.auto_recover,
            cfg.options.remote_port.is_none(),
        ) {
            PortDecision::Wait => return Err(recovery::WAIT.into()),
            PortDecision::Protect => {
                // A verified guard may have automatic recovery disabled. Unknown owners stay protected.
                if matches!(seen.owner, PortOwner::Protected | PortOwner::Recoverable) {
                    self.update(|s| s.cleanup_candidate = true);
                }
                return Err(recovery::PROTECTED.into());
            }
            PortDecision::Recover => {
                self.journal.recovery(cfg)?;
                self.journal.note(
                    "Matched the previous authenticated tunnel. Its local SSH process has exited.",
                );
                self.update(|s| s.message = Some(recovery::RELEASING.into()));
                let paths = self.hub.paths.clone();
                let previous = cfg.clone();
                let cancel = self.cancel.clone();
                let result = blocking(move || {
                    validate_target(&paths, &previous)?;
                    recovery::reclaim(&paths, &previous, &seen, &cancel)
                })
                .await;
                if matches!(&result, Err(error) if error == recovery::WAIT) {
                    self.update(|s| s.cleanup_candidate = true);
                }
                result?;
                self.journal.note(recovery::RECONNECTING);
                self.update(|s| s.message = Some(recovery::RECONNECTING.into()));
            }
            PortDecision::Choose => {
                for _ in 0..3 {
                    cfg.port = store::random_port();
                    let (alias, port) = (cfg.alias.clone(), cfg.port);
                    info = blocking(move || remote::inspect(&alias, port)).await?;
                    if info.port_available {
                        return Ok(info);
                    }
                }
                return Err(recovery::PROTECTED.into());
            }
            PortDecision::Free => {}
        }
        Self::reinspect(cfg).await
    }

    // Reinspect after either release path. A different listener may have won the bind race.
    async fn reinspect(cfg: &Saved) -> Result<remote::Inspection, String> {
        let (alias, port) = (cfg.alias.clone(), cfg.port);
        let info = blocking(move || remote::inspect(&alias, port)).await?;
        if !info.port_available {
            return Err(recovery::PROTECTED.into());
        }
        Ok(info)
    }

    async fn connect(
        &mut self,
        cleanup: Option<cleanup::Approval>,
    ) -> Result<(transport::Connection, u64, bool), String> {
        let hub = self.hub.clone();
        let _permit = tokio::select! {
            _=self.cancel.cancelled()=>return Err("Cancelled.".into()),
            permit=hub.parallel.acquire()=>permit.map_err(|_|"Tunnel manager stopped.")?,
        };
        let mut cfg = self.cfg.clone();
        let paths = self.hub.paths.clone();
        let target = cfg.clone();
        let (ports, info) = blocking(move || {
            validate_target(&paths, &target)?;
            let ports = transport::local_ports(&paths)?;
            let info = remote::inspect(&target.alias, target.port)?;
            if !info.launcher_ready {
                return Err(
                    "Install Codex in ~/.local/bin and check the login shell PATH first.".into(),
                );
            }
            Ok((ports, info))
        })
        .await?;
        let info = if let Some(approval) = cleanup {
            if info.port_available {
                self.journal
                    .note("The old listener already closed. No signal was requested.");
                info
            } else {
                self.journal.note(&format!(
                    "Confirmed cleanup of the previous tunnel with {} client connection(s).",
                    approval.connections
                ));
                let paths = self.hub.paths.clone();
                let previous = cfg.clone();
                let cancel = self.cancel.clone();
                let result = blocking(move || approval.release(&paths, &previous, &cancel)).await;
                if result.is_err() {
                    self.update(|s| s.cleanup_candidate = true);
                }
                result?;
                let info = Self::reinspect(&cfg).await?;
                self.journal.note(recovery::RECONNECTING);
                self.update(|s| s.message = Some(recovery::RECONNECTING.into()));
                info
            }
        } else {
            self.resolve_port(&mut cfg, info).await?
        };
        if self.cancel.is_cancelled() {
            return Err("Cancelled.".into());
        }
        if !info.launcher_ready {
            return Err(
                "Install Codex in ~/.local/bin and check the login shell PATH first.".into(),
            );
        }
        self.cfg.port = cfg.port;
        self.cfg.legacy = info.legacy_listening;
        self.commit()?;
        let paths = self.hub.paths.clone();
        let secret =
            blocking(move || store::credential(&paths, &cfg.identity, !cfg.installed)).await?;
        let mut verified = None;
        let mut last_error = "No local proxy route succeeded.".to_string();
        for upstream in ports.into_iter().take(4) {
            let mut link = tokio::select! {
                _=self.cancel.cancelled()=>return Err("Cancelled.".into()),
                v=transport::Connection::open(&self.cfg,upstream,&secret)=>v?,
            };
            let now = Instant::now();
            let result = link.verify(&self.cfg, &secret).await;
            if self.cancel.is_cancelled() {
                return Err("Cancelled.".into());
            }
            match result {
                Ok(()) => {
                    verified = Some((link, now.elapsed().as_millis() as u64));
                    break;
                }
                Err(e) => {
                    last_error = e;
                    let _ = link.child.kill().await;
                }
            }
        }
        let (mut link, latency) = verified.ok_or(last_error)?;
        if let Some(receipt) = link.receipt.clone() {
            let paths = self.hub.paths.clone();
            let cfg = self.cfg.clone();
            let credential = secret.clone();
            let key =
                blocking(move || recovery::register(&paths, &cfg, &receipt, &credential)).await?;
            if self.cancel.is_cancelled() {
                return Err("Cancelled.".into());
            }
            link.arm(&key, self.cfg.options.auto_recover).await?;
        } else if self.cfg.options.auto_recover {
            self.journal
                .note("Tunnel guard unavailable. Forwarding continues without automatic release.");
        }
        let cfg = self.cfg.clone();
        let paths = self.hub.paths.clone();
        // Save the pending installation first so a crash can always be recovered via Stop.
        let first_install = !self.cfg.installed;
        self.cfg.installed = true;
        self.commit()?;
        let transaction = blocking(move || {
            validate_target(&paths, &cfg)?;
            let changed = remote::apply(&cfg.alias, cfg.port, &secret)?;
            Ok(changed && reload(&cfg.alias))
        });
        // A launcher reconciliation can outlast a heartbeat. Always await the transaction
        // even when the SSH child disconnects, so its rollback/restore state stays accurate.
        tokio::pin!(transaction);
        let mut disconnected = false;
        let manual = loop {
            tokio::select! {
                result=&mut transaction => break result,
                _=sleep(transport::HEARTBEAT), if !disconnected && link.receipt.is_some() => {
                    disconnected=link.pulse(self.cfg.options.auto_recover).await.is_err();
                }
            }
        };
        // A positive owner mismatch guarantees this attempt made no remote changes.
        if first_install && manual.as_ref().is_err_and(|e| e == remote::FOREIGN) {
            self.cfg.installed = false;
            self.commit()?;
        }
        let manual = manual?;
        if disconnected || !link.alive() {
            return Err("SSH tunnel disconnected during configuration.".into());
        }
        Ok((link, latency, manual))
    }

    async fn monitor(&self, link: &mut transport::Connection) -> String {
        let mut last = Instant::now();
        loop {
            let (up, down, connections) = link.relay.stats();
            let mut recover = self.cfg.options.auto_recover;
            self.update(|s| {
                recover = s.options.auto_recover;
                s.bytes_up = up;
                s.bytes_down = down;
                s.connections = connections;
            });
            if let Err(error) = link.pulse(recover).await {
                return error;
            }
            tokio::select! {
                _=self.cancel.cancelled()=>return "Paused.".into(),
                _=link.child.wait()=>return "SSH tunnel disconnected.".into(),
                _=sleep(Duration::from_secs(2))=>{}
            }
            if !link.alive() {
                return "Local relay stopped.".into();
            }
            if last.elapsed() >= Duration::from_secs(20) {
                let paths = self.hub.paths.clone();
                let cfg = self.cfg.clone();
                let upstream = link.upstream;
                let check = blocking(move || {
                    validate_target(&paths, &cfg)?;
                    if !transport::local_ports(&paths)?.contains(&upstream) {
                        return Err("The local proxy changed or stopped.".into());
                    }
                    Ok(())
                })
                .await;
                if let Err(e) = check {
                    return e;
                }
                last = Instant::now();
            }
        }
    }
}

fn offer_manual_inspection(status: &mut Status) {
    status.cleanup_candidate = status.recovery_available == Some(true)
        && status.options.remote_port.is_some()
        && !status.options.auto_recover
        && !status.adopted;
}

#[derive(Debug, PartialEq)]
enum PortDecision {
    Free,
    Wait,
    Protect,
    Recover,
    Choose,
}

fn port_decision(owner: PortOwner, enabled: bool, automatic: bool) -> PortDecision {
    match owner {
        PortOwner::Free => PortDecision::Free,
        PortOwner::Active => PortDecision::Wait,
        PortOwner::Recoverable if enabled => PortDecision::Recover,
        _ if automatic => PortDecision::Choose,
        _ => PortDecision::Protect,
    }
}

pub(super) fn validate_target(paths: &crate::AppPaths, cfg: &Saved) -> Result<(), String> {
    let h = host(paths, &cfg.host_id)?;
    if h.host_alias != cfg.alias || store::identity(&h)? != cfg.identity {
        return Err("SSH target changed. Refresh Hosts before reconnecting.".into());
    }
    Ok(())
}

fn reload(alias: &str) -> bool {
    let result = reload_remote_codex_processes(
        alias,
        RemoteCodexReloadMode::AppServices,
        "proxy-reload",
        &mut Vec::new(),
        &mut 0,
        35000,
    );
    !matches!(
        result.status,
        RemoteCodexReloadStatus::NotRunning
            | RemoteCodexReloadStatus::Reloaded
            | RemoteCodexReloadStatus::Reconnected
    )
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| "Proxy background worker stopped.".to_string())?
}
fn backoff(retries: u32) -> u64 {
    (15u64 << retries.saturating_sub(1).min(5)).min(300)
}
fn terminal_failure(error: &str) -> bool {
    [
        "Another CodexHub",
        takeover::FOREIGN,
        "The original SSH process does not match",
        "SSH target changed",
        "Install Codex",
        "proxy settings conflict",
        "Check ownership",
        "The original proxy credential",
        "Host is no longer",
        "SSH alias is no longer",
        recovery::PROTECTED,
        "The remote proxy needs",
    ]
    .iter()
    .any(|part| error.contains(part))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_guarded_disconnect_can_be_inspected_with_both_automatic_options_off() {
        let cfg = Saved {
            host_id: "fixture".into(),
            alias: "fixture".into(),
            identity: "target".into(),
            options: super::super::Options {
                remote_port: Some(17892),
                auto_recover: false,
                auto_reconnect: false,
                restore_on_startup: false,
            },
            port: 17892,
            enabled: true,
            paused: false,
            restore_pending: false,
            installed: true,
            legacy: false,
            adoption: None,
            detached: false,
        };
        let mut status = cfg.status();
        offer_manual_inspection(&mut status);
        assert!(!status.cleanup_candidate);
        status.recovery_available = Some(true);
        offer_manual_inspection(&mut status);
        assert!(status.cleanup_candidate);
        status.adopted = true;
        offer_manual_inspection(&mut status);
        assert!(!status.cleanup_candidate);
    }

    #[test]
    fn only_authenticated_receipts_with_policy_allow_release() {
        for auto in [true, false] {
            for enabled in [true, false] {
                for owner in [
                    PortOwner::Unknown,
                    PortOwner::Protected,
                    PortOwner::Active,
                    PortOwner::Free,
                    PortOwner::Recoverable,
                ] {
                    let decision = port_decision(owner, enabled, auto);
                    assert_eq!(
                        decision == PortDecision::Recover,
                        owner == PortOwner::Recoverable && enabled
                    );
                    if owner == PortOwner::Active {
                        assert_eq!(decision, PortDecision::Wait);
                    }
                    if owner == PortOwner::Unknown {
                        assert_eq!(
                            decision,
                            if auto {
                                PortDecision::Choose
                            } else {
                                PortDecision::Protect
                            }
                        );
                    }
                }
            }
        }
        assert!(!terminal_failure(recovery::WAIT));
        assert!(terminal_failure(recovery::PROTECTED));
    }
    #[test]
    fn bounded_retries_ignore_configuration_conflicts() {
        assert_eq!(
            [1, 2, 3, 4, 5, 6, u32::MAX].map(backoff),
            [15, 30, 60, 120, 240, 300, 300]
        );
        assert!(terminal_failure(
            "Another CodexHub installation manages this proxy."
        ));
        assert!(!terminal_failure("SSH tunnel disconnected."));
    }
}
