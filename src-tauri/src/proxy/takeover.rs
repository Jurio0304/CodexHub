//! A manual refresh transfers a known Windows supervisor without replacing its SSH session.
use super::{
    attached::Attached,
    external::{self, Forward},
    host,
    store::{self, Adoption},
    transport, worker, Hub, Options, Phase, Saved, Slot, Status,
};
use crate::{ensure_task_storage_healthy, jobs, storage, AppPaths, AppState, Host, TaskStatus};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
};
use tauri::{AppHandle, Manager};

pub(super) const FOREIGN: &str =
    "The supervisor has no matching handover record for this installation.";
const BUSY: &str = "Another CodexHub window manages this tunnel. Open it from the tray.";
const UNVERIFIED: &str = "The original SSH process does not match the handover record.";

// A second window/process must not attach to or stop the same session.
pub(super) fn lease(paths: &AppPaths, alias: &str) -> Result<File, String> {
    let key = Sha256::digest(alias.to_ascii_lowercase().as_bytes());
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    options
        .open(paths.config_file(&format!("proxy-{key:x}.lock")))
        .map_err(|error| match error.raw_os_error() {
            #[cfg(windows)]
            Some(32) => BUSY.into(), // ERROR_SHARING_VIOLATION
            _ => "Could not open the local tunnel lock file. Check the app data folder.".into(),
        })
}

fn preferences(port: u16) -> Options {
    Options {
        remote_port: Some(port),
        auto_recover: false,
        auto_reconnect: true,
        restore_on_startup: true,
    }
}

fn eligible(slot: &Slot) -> bool {
    let cfg = &slot.saved;
    !cfg.installed
        && !cfg.restore_pending
        && ((!cfg.enabled && cfg.adoption.is_none())
            || (cfg.adoption.as_ref().is_some_and(|a| a.pending)
                && slot.status.phase == Phase::Error))
}

fn prepare(h: &Host, identity: String, f: &Forward, owner: &str) -> Result<Saved, String> {
    if f.alias != h.host_alias || f.local_port == 0 || f.remote_port < 1024 {
        return Err("The proxy does not match this host.".into());
    }
    if f.released && f.owner != owner {
        return Err(FOREIGN.into());
    }
    let mut cfg = Saved::new(h, identity, preferences(f.remote_port));
    cfg.enabled = true;
    cfg.adoption = Some(Adoption {
        local_port: f.local_port,
        original_pid: f.pid,
        started: f.started.clone(),
        pending: true,
    });
    Ok(cfg)
}

pub(super) fn refresh(app: &AppHandle, hub: &Hub, ids: Vec<String>) -> Result<Vec<Status>, String> {
    let _refresh = hub
        .handoff
        .try_lock()
        .map_err(|_| "A proxy refresh is already running.")?;
    let state = app.state::<AppState>();
    ensure_task_storage_healthy(&state)?;
    let requested: HashSet<_> = ids.into_iter().collect();
    let all = storage::load_document(&hub.paths, "hosts", "hosts.json", Vec::<Host>::new())?.data;
    let selected: Vec<_> = all.iter().filter(|h| requested.contains(&h.id)).collect();
    if selected.len() != requested.len() {
        return Err("Host inventory changed. Refresh Hosts.".into());
    }
    // Retry a failed local attachment without releasing the supervisor a second time.
    // A stopped or manually paused route stays untouched, even on a full refresh.
    let mut candidates = None;
    for h in selected {
        let retry = {
            let slots = hub.slots()?;
            match slots.get(&h.id) {
                Some(s) if retry_attachment(s) => Some(s.saved.options.clone()),
                Some(s) if !eligible(s) => continue,
                _ => None,
            }
        };
        if let Some(options) = retry {
            if let Err(error) =
                super::schedule(app, hub, &h.id, super::Action::Start, options, false)
            {
                if let Some(s) = hub.slots()?.get_mut(&h.id).filter(|s| retry_attachment(s)) {
                    s.status.message = Some(error);
                }
            }
            continue;
        }
        if candidates.is_none() {
            candidates = Some(external::discover()?);
        }
        let Some(f) = candidates
            .iter()
            .flatten()
            .find(|f| f.alias == h.host_alias)
        else {
            continue;
        };
        let task = jobs::begin_task(
            &state.task_store,
            state.task_event_sink.as_ref(),
            &format!("proxy-{}", uuid::Uuid::new_v4().simple()),
            &h.id,
            &h.name,
            "Codex proxy · Transfer supervision",
        )?;
        let mut journal = worker::Journal::new(&state, task);
        let unique = all
            .iter()
            .filter(|other| other.host_alias.eq_ignore_ascii_case(&f.alias))
            .count()
            == 1;
        let result = if unique {
            claim(&state, hub, h, f)
        } else {
            Err("Several host records share this SSH alias. Resolve the duplicate first.".into())
        };
        match result {
            Ok(()) => journal.finish(
                TaskStatus::Success,
                "CodexHub took over the original SSH process and both proxy ports.",
            ),
            Err(error) => {
                journal.finish(TaskStatus::Failed, &error);
                let mut slots = hub.slots()?;
                let slot = slots.entry(h.id.clone()).or_insert_with(|| {
                    Slot::new(Saved::new(h, String::new(), preferences(f.remote_port)))
                });
                if eligible(slot) {
                    slot.status = slot.saved.status();
                    slot.status.enabled = false;
                    slot.status.adopted = false;
                    slot.status.phase = Phase::Error;
                    slot.status.message = Some(error);
                }
            }
        }
    }
    Ok(hub
        .slots()?
        .values()
        .map(|slot| slot.status.clone())
        .collect())
}

fn retry_attachment(slot: &Slot) -> bool {
    slot.saved.enabled
        && !slot.saved.paused
        && slot.status.phase == Phase::Error
        && slot.status.adopted
        && slot
            .status
            .message
            .as_deref()
            .is_some_and(|message| matches!(message, BUSY | FOREIGN | UNVERIFIED))
}

fn claim(state: &AppState, hub: &Hub, h: &Host, f: &Forward) -> Result<(), String> {
    let owner = store::owner(&hub.paths);
    let mut cfg = prepare(h, store::identity(h)?, f, &owner)?;
    let lease = lease(&hub.paths, &f.alias)?;
    let link = Attached::open(f.pid, &f.started)?;
    let latency = transport::probe_forward(&f.alias, f.remote_port, f.local_port)?;

    // Keep inventory edits and start/stop out of the narrow supervisor commit window.
    let _guard = crate::services::profile_links::acquire_write_lock(state)?;
    if store::identity(&host(&hub.paths, &h.id)?)? != cfg.identity || !link.alive() {
        return Err("SSH target changed. Retry the transfer.".into());
    }
    let previous = {
        let slots = hub.slots()?;
        if slots.get(&h.id).is_some_and(|s| !eligible(s))
            || slots.values().any(|s| {
                s.saved.host_id != h.id
                    && s.saved.alias.eq_ignore_ascii_case(&f.alias)
                    && (s.saved.enabled || s.saved.adoption.is_some())
            })
        {
            return Err(FOREIGN.into());
        }
        slots
            .get(&h.id)
            .map(|s| s.saved.clone())
            .filter(|s| s.adoption.is_none() && !s.identity.is_empty())
            .unwrap_or_else(|| Saved::new(h, cfg.identity.clone(), cfg.options.clone()))
    };
    store::save(&hub.paths, &cfg)?;
    if let Err(err) = external::release(f, &owner) {
        // A late helper exit may follow an already committed exclusion. Keep intent in that case.
        if matches!(
            external::owns(&cfg.alias, &owner, f.local_port, cfg.port),
            Ok(false)
        ) {
            store::save(&hub.paths, &previous)?;
        }
        return Err(err);
    }
    cfg.adoption.as_mut().unwrap().pending = false;
    let saved = store::save(&hub.paths, &cfg);
    let mut slot = Slot::new(cfg);
    slot.lease = Some(lease);
    slot.cancel = hub.closing.child_token();
    if link.alive() {
        slot.attached = Some(link);
        slot.status.latency_ms = Some(latency);
        slot.status.phase = Phase::Running;
    } else {
        slot.status.phase = Phase::Starting;
    }
    if saved.is_err() {
        slot.status.message =
            Some("Handover committed. Retry saving the proxy preferences.".into());
    }
    let job = worker::Job::new(hub.clone(), &slot, worker::Journal::observer(state));
    hub.slots()?.insert(h.id.clone(), slot);
    tauri::async_runtime::spawn(job.run());
    Ok(())
}

// On restart, verify both the channel exclusion and the original process before reattaching.
pub(super) fn recover(paths: &AppPaths, cfg: &Saved) -> Result<Option<Attached>, String> {
    let a = cfg.adoption.as_ref().ok_or(FOREIGN)?;
    let owner = store::owner(paths);
    if !external::owns(&cfg.alias, &owner, a.local_port, cfg.port)? {
        return Err(FOREIGN.into());
    }
    let Ok(link) = Attached::open(a.original_pid, &a.started) else {
        return Ok(None);
    };
    if !external::discover()?.iter().any(|f| {
        f.alias == cfg.alias
            && f.released
            && f.owner == owner
            && f.pid == a.original_pid
            && f.started == a.started
            && f.local_port == a.local_port
            && f.remote_port == cfg.port
    }) {
        return Err(UNVERIFIED.into());
    }
    Ok(Some(link))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn original_ports_and_supervisor_survive_restart_and_manual_stop() {
        let h: Host = serde_json::from_value(serde_json::json!({
            "id":"box-id", "name":"box", "hostAlias":"box", "source":"ssh",
            "address":"localhost", "port":22, "username":"test", "authMethod":"agent",
            "status":"unknown", "os":"Linux", "arch":"test", "shell":"sh",
            "codexInstalled":true, "codexVersion":"test", "skillPackIds":[], "tags":[], "lastSeen":""
        })).unwrap();
        let paths = AppPaths::for_tests();
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let owner = store::owner(&paths);
        let mut f = Forward {
            alias: "box".into(),
            pid: 42,
            parent_pid: 12,
            local_port: 8787,
            remote_port: 19191,
            started: "123456".into(),
            released: false,
            owner: String::new(),
        };
        let mut cfg = prepare(&h, "binding".into(), &f, &owner).unwrap();
        assert!(!cfg.status().adopted);
        assert!(cfg.detach().is_err());
        cfg.adoption.as_mut().unwrap().pending = false;
        store::save(&paths, &cfg).unwrap();
        let restored = store::load(&paths).unwrap().remove(&h.id).unwrap();
        assert!(restored.should_restore() && restored.status().adopted && !restored.installed);
        assert_eq!(restored.options.remote_port, Some(f.remote_port));
        assert_eq!(restored.status().local_port, Some(f.local_port));
        assert_eq!(restored.status().phase, Phase::Paused);
        assert!(!restored.status().needs_reconnect);
        for (enabled, paused) in [(true, false), (true, true), (false, false)] {
            let mut detached = restored.clone();
            detached.enabled = enabled;
            detached.paused = paused;
            detached.detach().unwrap();
            store::save(&paths, &detached).unwrap();
            assert!(!store::load(&paths).unwrap().contains_key(&h.id));
            assert!(!detached.should_restore() && !detached.enabled && !detached.paused);
            let off = detached.status();
            assert!(!off.adopted && detached.adoption.is_none());
            assert_eq!(off.phase, Phase::Off);
            assert_eq!(
                (off.local_port, off.remote_port, off.options.remote_port),
                (None, None, None)
            );
            assert!(off.options.auto_reconnect && off.options.restore_on_startup);
            assert!(detached.detach().is_err());
        }
        let mut slot = Slot::new(restored);
        slot.status.phase = Phase::Error;
        slot.status.message = Some(BUSY.into());
        assert!(retry_attachment(&slot));
        slot.saved.paused = true;
        assert!(!retry_attachment(&slot));
        slot.saved.paused = false;
        slot.saved.enabled = false;
        assert!(!retry_attachment(&slot));
        cfg.enabled = false;
        assert!(!eligible(&Slot::new(cfg.clone())));
        assert!(!cfg.should_restore());
        f.released = true;
        f.owner = "b".repeat(64);
        assert_eq!(
            prepare(&h, "binding".into(), &f, &owner).unwrap_err(),
            FOREIGN
        );
        let mut legacy = serde_json::to_value(cfg).unwrap();
        legacy.as_object_mut().unwrap().remove("adoption");
        legacy.as_object_mut().unwrap().remove("detached");
        let old: Saved = serde_json::from_value(legacy).unwrap();
        assert!(!old.status().adopted && eligible(&Slot::new(old)));
        #[cfg(windows)]
        {
            let lock = lease(&paths, "box").unwrap();
            assert_eq!(lease(&paths, "BOX").unwrap_err(), BUSY);
            drop(lock);
            assert!(lease(&paths, "box").is_ok());
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires explicit SSH alias, compatible Windows supervisor and working local proxy"]
    fn preview_existing_forward_without_release() {
        let alias = std::env::var("CODEXHUB_PROXY_ACCEPTANCE_ALIAS").unwrap();
        let f = external::discover()
            .unwrap()
            .into_iter()
            .find(|f| f.alias == alias)
            .expect("No matching supervisor and SSH process.");
        let link = Attached::open(f.pid, &f.started).unwrap();
        external::preview_release(&f).unwrap();
        let latency = transport::probe_forward(&alias, f.remote_port, f.local_port).unwrap();
        assert!(link.alive());
        println!(
            "Read-only preview verified {} -> {}, {}ms. Released = {}",
            f.remote_port, f.local_port, latency, f.released
        );
    }
}
