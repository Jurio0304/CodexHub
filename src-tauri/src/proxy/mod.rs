//! Per-host proxy intent is durable. SSH children and counters belong to this app process.
mod attached;
mod cleanup;
mod external;
mod recovery;
mod relay;
mod remote;
mod store;
mod takeover;
mod transport;
mod worker;

pub(crate) use cleanup::*;

use crate::{
    ensure_task_storage_healthy, jobs, run_blocking_command, storage, AppPaths, AppState, Host,
    TaskStatus,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Instant,
};
use store::Saved;
use tauri::{AppHandle, Manager, State};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Options {
    remote_port: Option<u16>,
    #[serde(default = "recover_by_default")]
    auto_recover: bool,
    auto_reconnect: bool,
    restore_on_startup: bool,
}

fn recover_by_default() -> bool {
    true
}

impl Options {
    fn validate(&self) -> Result<(), String> {
        if matches!(self.remote_port, Some(0..=1023)) {
            return Err("Use a port from 1024 to 65535 or choose automatic.".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
enum Phase {
    Off,
    Starting,
    Running,
    Retrying,
    Stopping,
    Paused,
    Error,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Status {
    host_id: String,
    options: Options,
    enabled: bool,
    phase: Phase,
    local_port: Option<u16>,
    remote_port: Option<u16>,
    latency_ms: Option<u64>,
    bytes_up: u64,
    bytes_down: u64,
    connections: u64,
    retries: u32,
    retry_in_secs: Option<u64>,
    message: Option<String>,
    legacy: bool,
    adopted: bool,
    recovery_available: Option<bool>,
    cleanup_candidate: bool,
    restart_id: Option<String>,
    needs_reconnect: bool,
}

#[derive(Clone, Copy, PartialEq, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
    Start,
    Stop,
    Detach,
    Restart,
    Pause,
    Save,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preview {
    managed: bool,
    legacy: bool,
    legacy_listening: bool,
    port_available: bool,
    port_owner: recovery::PortOwner,
    launcher_ready: bool,
    local_port: Option<u16>,
    remote_port: u16,
    latency_ms: u64,
}

struct Slot {
    saved: Saved,
    status: Status,
    cancel: CancellationToken,
    gate: Arc<tokio::sync::Mutex<()>>,
    attached: Option<attached::Attached>,
    lease: Option<std::fs::File>,
    // Approvals never survive a worker replacement, application restart or successful reconnect.
    approval: Option<cleanup::Approval>,
    cleaning: bool,
}
impl Slot {
    fn new(saved: Saved) -> Self {
        Self {
            status: saved.status(),
            saved,
            cancel: CancellationToken::new(),
            gate: Default::default(),
            attached: None,
            lease: None,
            approval: None,
            cleaning: false,
        }
    }
}

type Hub = Arc<ProxyHub>;
pub(crate) struct ProxyHub {
    paths: AppPaths,
    slots: Mutex<BTreeMap<String, Slot>>,
    proposed: Mutex<BTreeMap<String, (String, u16)>>,
    handoff: Mutex<()>,
    load_error: Option<String>,
    closing: CancellationToken,
    parallel: tokio::sync::Semaphore,
}

impl ProxyHub {
    fn slots(&self) -> Result<std::sync::MutexGuard<'_, BTreeMap<String, Slot>>, String> {
        if let Some(e) = &self.load_error {
            return Err(e.clone());
        }
        if self.closing.is_cancelled() {
            return Err("CodexHub is closing.".into());
        }
        self.slots
            .lock()
            .map_err(|_| "Tunnel state unavailable.".into())
    }
}

pub(crate) fn install(app: &AppHandle) {
    let state = app.state::<AppState>();
    let paths = state.paths.clone();
    let loaded = ensure_task_storage_healthy(&state).and_then(|_| store::load(&paths));
    let load_error = loaded.as_ref().err().cloned();
    let mut startup = Vec::new();
    let slots = loaded
        .unwrap_or_default()
        .into_iter()
        .map(|(id, cfg)| {
            if cfg.should_restore() {
                startup.push((id.clone(), cfg.options.clone()))
            }
            (id, Slot::new(cfg))
        })
        .collect();
    let hub = Arc::new(ProxyHub {
        paths,
        slots: Mutex::new(slots),
        proposed: Mutex::new(BTreeMap::new()),
        handoff: Mutex::new(()),
        load_error,
        closing: CancellationToken::new(),
        parallel: tokio::sync::Semaphore::new(4),
    });
    app.manage(hub.clone());
    for (id, opts) in startup {
        let app = app.clone();
        let hub = hub.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(e) = schedule(&app, &hub, &id, Action::Start, opts, true) {
                if let Ok(mut slots) = hub.slots() {
                    if let Some(s) = slots
                        .get_mut(&id)
                        .filter(|s| s.status.phase == Phase::Paused && !s.saved.paused)
                    {
                        s.status.phase = Phase::Error;
                        s.status.message = Some(e);
                    }
                }
            }
        });
    }
}

pub(crate) fn shutdown(app: &AppHandle) {
    if let Some(hub) = app.try_state::<Hub>() {
        hub.closing.cancel();
        if let Ok(mut slots) = hub.slots.lock() {
            for slot in slots.values_mut() {
                slot.cancel.cancel();
                if let Some(mut link) = slot.attached.take() {
                    let _ = link.stop();
                }
            }
        }
    }
}

pub(crate) fn tray_action(app: &AppHandle, pause: bool) {
    let hub = app.state::<Hub>().inner().clone();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Ok(slots) = hub.slots() else { return };
        let jobs = slots
            .values()
            .filter(|s| {
                s.saved.enabled
                    && !s.saved.restore_pending
                    && if pause {
                        matches!(
                            s.status.phase,
                            Phase::Running | Phase::Retrying | Phase::Starting
                        )
                    } else {
                        matches!(s.status.phase, Phase::Paused | Phase::Error)
                    }
            })
            .map(|s| (s.saved.host_id.clone(), s.saved.options.clone()))
            .collect::<Vec<_>>();
        drop(slots);
        for (id, options) in jobs {
            let action = if pause { Action::Pause } else { Action::Start };
            if let Err(e) = schedule(&app, &hub, &id, action, options, false) {
                if let Ok(mut rows) = hub.slots() {
                    if let Some(s) = rows.get_mut(&id) {
                        s.status.message = Some(e)
                    }
                }
            }
        }
    });
}

pub(crate) fn guard_host(app: &AppHandle, alias_or_id: &str) -> Result<(), String> {
    if let Some(hub) = app.try_state::<Hub>() {
        if hub.slots()?.values().any(|slot| {
            let s = &slot.saved;
            (s.enabled || s.restore_pending)
                && (s.host_id == alias_or_id || s.alias.eq_ignore_ascii_case(alias_or_id))
        }) {
            return Err(
                "Stop and restore the host's Codex proxy before changing its SSH target.".into(),
            );
        }
    }
    Ok(())
}

fn host(paths: &AppPaths, id: &str) -> Result<Host, String> {
    let hosts = storage::load_document(paths, "hosts", "hosts.json", Vec::<Host>::new())?.data;
    hosts
        .into_iter()
        .find(|h| h.id == id)
        .ok_or_else(|| "Host is no longer in the inventory. Refresh Hosts.".into())
}

#[tauri::command]
pub(crate) async fn detect_tunnel_proxy(hub: State<'_, Hub>) -> Result<Option<u16>, String> {
    let paths = hub.paths.clone();
    run_blocking_command("detect_tunnel_proxy", move || {
        transport::local_port(&paths).ok()
    })
    .await
}

#[tauri::command]
pub(crate) fn list_proxy_tunnels(hub: State<'_, Hub>) -> Result<Vec<Status>, String> {
    Ok(hub.slots()?.values().map(|s| s.status.clone()).collect())
}

// Only an explicit click can transfer supervision. The list command remains read-only.
#[tauri::command]
pub(crate) async fn refresh_proxy_tunnels(
    app: AppHandle,
    host_ids: Vec<String>,
) -> Result<Vec<Status>, String> {
    run_blocking_command("refresh_proxy_tunnels", move || {
        let hub = app.state::<Hub>();
        takeover::refresh(&app, &hub, host_ids)
    })
    .await?
}

#[tauri::command]
pub(crate) async fn preview_proxy_tunnel(
    hub: State<'_, Hub>,
    host_id: String,
    remote_port: Option<u16>,
) -> Result<Preview, String> {
    let hub = hub.inner().clone();
    let _permit = hub
        .parallel
        .acquire()
        .await
        .map_err(|_| "Tunnel manager stopped.")?;
    let paths = hub.paths.clone();
    let previous = hub.slots()?.get(&host_id).map(|s| s.saved.clone());
    let manager = hub.clone();
    run_blocking_command("preview_proxy_tunnel", move || {
        let host = host(&paths, &host_id)?;
        let identity = store::identity(&host)?;
        let previous = previous.filter(|cfg| cfg.identity == identity && cfg.adoption.is_none());
        let remembered = previous
            .as_ref()
            .filter(|cfg| cfg.options.remote_port == remote_port)
            .map(|cfg| cfg.port);
        let mut port = remote_port
            .or(remembered)
            .unwrap_or_else(store::random_port);
        if port < 1024 {
            return Err("Remote port must be at least 1024.".to_owned());
        }
        let local_port = transport::local_port(&paths).ok();
        let now = Instant::now();
        let mut info = remote::inspect(&host.host_alias, port)?;
        // Managed environment files alone say nothing about the current listener.
        let mut owner = if info.port_available {
            recovery::PortOwner::Free
        } else if let Some(cfg) = previous.as_ref().filter(|cfg| cfg.port == port) {
            recovery::inspect(&paths, cfg)?.owner
        } else {
            recovery::PortOwner::Unknown
        };
        if remote_port.is_none() {
            if matches!(
                owner,
                recovery::PortOwner::Unknown | recovery::PortOwner::Protected
            ) {
                port = store::random_port();
                info = remote::inspect(&host.host_alias, port)?;
                owner = if info.port_available {
                    recovery::PortOwner::Free
                } else {
                    recovery::PortOwner::Unknown
                };
            }
            manager
                .proposed
                .lock()
                .map_err(|_| "Proxy preview unavailable.")?
                .insert(host_id, (identity, port));
        }
        Ok(Preview {
            managed: info.managed,
            legacy: info.legacy || info.legacy_listening,
            legacy_listening: info.legacy_listening,
            port_available: owner == recovery::PortOwner::Free,
            port_owner: owner,
            launcher_ready: info.launcher_ready,
            local_port,
            remote_port: port,
            latency_ms: now.elapsed().as_millis() as u64,
        })
    })
    .await?
}

#[tauri::command]
pub(crate) async fn set_proxy_tunnel(
    app: AppHandle,
    host_id: String,
    action: Action,
    options: Options,
) -> Result<Status, String> {
    run_blocking_command("set_proxy_tunnel", move || {
        let hub = app.state::<Hub>();
        schedule(&app, &hub, &host_id, action, options, false)
    })
    .await?
}

// A per-host gate serializes remote changes. Cancel an old worker before its replacement can run.
fn schedule(
    app: &AppHandle,
    hub: &Hub,
    id: &str,
    action: Action,
    options: Options,
    startup: bool,
) -> Result<Status, String> {
    options.validate()?;
    let state = app.state::<AppState>();
    ensure_task_storage_healthy(&state)?;
    let _host_guard = crate::services::profile_links::acquire_write_lock(&state)?;
    let h = host(&hub.paths, id)?;
    let identity = store::identity(&h)?;
    let mut slots = hub.slots()?;
    let mut cfg = Saved::new(&h, identity, options.clone());
    if let Some(slot) = slots.get(id) {
        if startup && (!slot.saved.should_restore() || slot.status.phase != Phase::Paused) {
            return Ok(slot.status.clone());
        }
        if slot.status.phase == Phase::Stopping {
            return Err("Wait for the remote restore to finish.".into());
        }
        if slot.cleaning {
            return Err(cleanup::IN_PROGRESS.into());
        }
        if cfg.identity != slot.saved.identity && (slot.saved.enabled || slot.saved.restore_pending)
        {
            return Err(
                "SSH target changed. Restore the original SSH target to manage this tunnel.".into(),
            );
        }
        if slot.saved.identity == cfg.identity {
            cfg = slot.saved.clone()
        }
        if cfg.restore_pending && action != Action::Stop {
            return Err("Finish the previous remote restore first.".into());
        }
        if action == Action::Start
            && cfg.options == options
            && matches!(slot.status.phase, Phase::Running | Phase::Starting)
        {
            return Ok(slot.status.clone());
        }
    }
    if cfg.adoption.is_some() && options.remote_port != Some(cfg.port) {
        return Err("The original proxy ports are fixed for this tunnel.".into());
    }
    if matches!(action, Action::Start | Action::Restart | Action::Save) {
        if cfg.options.remote_port != options.remote_port {
            cfg.port = options.remote_port.unwrap_or_else(store::random_port)
        }
        cfg.options = options;
        if cfg.options.remote_port.is_none() && !startup {
            if let Some((identity, port)) = hub
                .proposed
                .lock()
                .map_err(|_| "Proxy preview unavailable.")?
                .remove(id)
            {
                if identity != cfg.identity {
                    return Err("SSH target changed. Preview the new target first.".into());
                }
                cfg.port = port;
            }
        }
    }
    let active = slots.get(id).is_some_and(|s| {
        matches!(
            s.status.phase,
            Phase::Starting | Phase::Running | Phase::Retrying
        )
    });
    let run = match action {
        Action::Start | Action::Restart => {
            cfg.enabled = true;
            cfg.paused = false;
            true
        }
        Action::Stop => {
            if !cfg.enabled && !cfg.restore_pending {
                return Ok(cfg.status());
            }
            if cfg.adoption.is_some() {
                cfg.enabled = false;
                cfg.paused = false;
                false
            } else {
                cfg.restore_pending = true;
                true
            }
        }
        Action::Pause => {
            cfg.paused = cfg.enabled;
            false
        }
        Action::Detach => {
            cfg.detach()?;
            hub.proposed
                .lock()
                .map_err(|_| "Proxy preview unavailable.")?
                .remove(id);
            false
        }
        Action::Save => active,
    };
    if cfg.adoption.is_some() || action == Action::Detach {
        let slot = slots.get_mut(id).ok_or("Missing handover state.")?;
        if slot.lease.is_none() {
            slot.lease = Some(takeover::lease(&hub.paths, &cfg.alias)?);
        }
    }
    let task_id = format!("proxy-{}", uuid::Uuid::new_v4().simple());
    let task = jobs::begin_task(
        &state.task_store,
        state.task_event_sink.as_ref(),
        &task_id,
        id,
        &h.name,
        &format!("Codex proxy · {action:?}"),
    )?;
    let mut journal = worker::Journal::new(&state, task);
    if let Err(e) = store::save(&hub.paths, &cfg) {
        journal.finish(TaskStatus::Failed, &e);
        return Err(e);
    }
    let slot = slots
        .entry(id.to_owned())
        .or_insert_with(|| Slot::new(cfg.clone()));
    if action == Action::Save
        && slot.saved.options.remote_port == cfg.options.remote_port
        && (cfg.adoption.is_some()
            || matches!(
                slot.status.phase,
                Phase::Running | Phase::Paused | Phase::Off
            ))
        && slot.saved.identity == cfg.identity
        && slot.saved.port == cfg.port
    {
        slot.status.options = cfg.options.clone();
        slot.saved = cfg;
        journal.finish(
            TaskStatus::Success,
            "Proxy preferences saved without interrupting the connection.",
        );
        return Ok(slot.status.clone());
    }
    if matches!(
        action,
        Action::Stop | Action::Pause | Action::Restart | Action::Detach
    ) {
        if let Some(link) = slot.attached.as_mut() {
            if let Err(error) = link.stop() {
                journal.finish(TaskStatus::Failed, &error);
                store::save(&hub.paths, &slot.saved)?;
                return Err(error);
            }
            slot.attached = None;
        }
    }
    slot.cancel.cancel();
    slot.approval = None;
    if action == Action::Detach {
        let gate = slot.gate.clone();
        // Wait for a reconnect worker to release its SSH child before returning the blank row.
        slots.remove(id);
        drop(slots);
        let _closed = gate.blocking_lock();
        journal.finish(
            TaskStatus::Success,
            "Original forward detached. Start a new authenticated tunnel when ready.",
        );
        return Ok(cfg.status());
    }
    slot.cancel = hub.closing.child_token();
    slot.status = cfg.status();
    if action == Action::Restart && cfg.adoption.is_none() {
        slot.status.restart_id = Some(task_id);
    }
    slot.saved = cfg.clone();
    if run {
        slot.status.phase = if cfg.restore_pending {
            Phase::Stopping
        } else {
            Phase::Starting
        };
        slot.status.message = None;
        let job = worker::Job::new(hub.clone(), slot, journal);
        tauri::async_runtime::spawn(job.run());
    } else {
        journal.finish(
            TaskStatus::Success,
            if cfg.paused {
                "Tunnel paused. The remote proxy setting was retained."
            } else if cfg.adoption.is_some() && action == Action::Stop {
                "Tunnel stopped. The original proxy settings and port mapping were retained."
            } else {
                "Proxy preferences saved."
            },
        );
    }
    Ok(slot.status.clone())
}
