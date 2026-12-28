use super::{Options, Phase, Status};
use crate::{ssh, AppPaths, Host};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, time::Duration};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Adoption {
    pub local_port: u16,
    pub original_pid: u32,
    pub started: String,
    // Persist intent before handing off supervision so an interrupted migration can resume.
    pub pending: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Saved {
    pub host_id: String,
    pub alias: String,
    pub identity: String,
    pub options: Options,
    pub port: u16,
    pub enabled: bool,
    pub paused: bool,
    // Keep a failed or interrupted restore visible after an application restart.
    pub restore_pending: bool,
    pub installed: bool,
    pub legacy: bool,
    #[serde(default)]
    pub adoption: Option<Adoption>,
    // A retired revision hides earlier settings without deleting the audit history.
    #[serde(default)]
    pub detached: bool,
}

impl Saved {
    pub fn new(host: &Host, identity: String, options: Options) -> Self {
        let port = options.remote_port.unwrap_or_else(random_port);
        Self {
            host_id: host.id.clone(),
            alias: host.host_alias.clone(),
            identity,
            options,
            port,
            enabled: false,
            paused: false,
            restore_pending: false,
            installed: false,
            legacy: false,
            adoption: None,
            detached: false,
        }
    }
    // Return the same idle state as a host that has never used the proxy manager.
    pub fn detach(&mut self) -> Result<(), String> {
        if self.installed
            || self.restore_pending
            || !self.adoption.as_ref().is_some_and(|a| !a.pending)
        {
            return Err("Only an adopted tunnel can be detached.".into());
        }
        self.enabled = false;
        self.paused = false;
        self.adoption = None;
        self.legacy = false;
        self.detached = true;
        self.port = random_port();
        self.options = Options {
            remote_port: None,
            auto_recover: true,
            auto_reconnect: true,
            restore_on_startup: true,
        };
        Ok(())
    }

    pub fn should_restore(&self) -> bool {
        self.enabled && !self.paused && self.options.restore_on_startup && !self.restore_pending
    }
    pub fn status(&self) -> Status {
        let phase = if self.restore_pending {
            Phase::Error
        } else if self.enabled {
            Phase::Paused
        } else {
            Phase::Off
        };
        Status {
            host_id: self.host_id.clone(),
            options: self.options.clone(),
            enabled: self.enabled || self.restore_pending,
            phase,
            local_port: self.adoption.as_ref().map(|a| a.local_port),
            adopted: self.adoption.as_ref().is_some_and(|a| !a.pending),
            recovery_available: None,
            cleanup_candidate: false,
            restart_id: None,
            remote_port: (!self.detached).then_some(self.port),
            latency_ms: None,
            bytes_up: 0,
            bytes_down: 0,
            connections: 0,
            retries: 0,
            retry_in_secs: None,
            message: self
                .restore_pending
                .then(|| "Remote restore is incomplete. Retry Stop.".into()),
            legacy: self.legacy,
            needs_reconnect: false,
        }
    }
}

pub(super) fn random_port() -> u16 {
    20000 + (uuid::Uuid::new_v4().as_u128() % 40000) as u16
}

// Bind automatic reconnection to the host originally approved, including SSH edits.
pub(super) fn identity(host: &Host) -> Result<String, String> {
    let alias = ssh::validate_ssh_alias(&host.host_alias)?;
    let entries = ssh::list_ssh_config_hosts()?;
    let current = entries.iter().find(|h| h.alias == alias);
    if current.is_none() && host.source != "manual" {
        return Err("SSH alias is no longer available. Refresh Hosts.".into());
    }
    let input = serde_json::to_vec(&(
        &host.id,
        &alias,
        current.map(|h| (&h.host_name, h.port, &h.user, &h.identity_file)),
        if current.is_none() {
            Some((&host.address, host.port, &host.username))
        } else {
            None
        },
    ))
    .map_err(|_| "Could not bind the SSH host.")?;
    Ok(format!("{:x}", Sha256::digest(input)))
}

pub(super) fn database(paths: &AppPaths) -> Result<Connection, String> {
    let db = Connection::open(paths.database_path())
        .map_err(|_| "Could not open the tunnel settings database.")?;
    db.busy_timeout(Duration::from_secs(4))
        .map_err(|_| "Tunnel storage unavailable.")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS proxy_tunnel_revisions(
        revision INTEGER PRIMARY KEY, host_id TEXT NOT NULL, settings TEXT NOT NULL,
        saved_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP);
        CREATE INDEX IF NOT EXISTS proxy_tunnel_host ON proxy_tunnel_revisions(host_id,revision);
        CREATE TABLE IF NOT EXISTS proxy_installation(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1), id TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS proxy_guard_receipts(
            host_id TEXT PRIMARY KEY, receipt TEXT NOT NULL);",
    )
    .map_err(|_| "Could not prepare tunnel storage.")?;
    Ok(db)
}

pub(super) fn load(paths: &AppPaths) -> Result<BTreeMap<String, Saved>, String> {
    let db = database(paths)?;
    let err = "Could not read saved tunnel settings.";
    let mut stmt = db
        .prepare(
            "SELECT host_id, settings FROM proxy_tunnel_revisions
        WHERE revision IN (SELECT MAX(revision) FROM proxy_tunnel_revisions GROUP BY host_id)",
        )
        .map_err(|_| err)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|_| err)?;
    let mut records = BTreeMap::new();
    for row in rows {
        let (id, data) = row.map_err(|_| err)?;
        let cfg: Saved = serde_json::from_str(&data).map_err(|_| err)?;
        if id != cfg.host_id
            || cfg.port < 1024
            || cfg.options.validate().is_err()
            || cfg.adoption.as_ref().is_some_and(|a| {
                a.local_port == 0
                    || a.original_pid == 0
                    || a.started.parse::<u64>().unwrap_or(0) == 0
                    || cfg.options.remote_port != Some(cfg.port)
                    || cfg.installed
                    || cfg.restore_pending
            })
            || ssh::validate_ssh_alias(&cfg.alias)? != cfg.alias
        {
            return Err(err.into());
        }
        if cfg.detached {
            if cfg.enabled || cfg.installed || cfg.restore_pending || cfg.adoption.is_some() {
                return Err(err.into());
            }
            continue;
        }
        records.insert(id, cfg);
    }
    Ok(records)
}

// An append-only revision preserves the previous options and never contains credentials.
pub(super) fn save(paths: &AppPaths, cfg: &Saved) -> Result<(), String> {
    let data = serde_json::to_string(cfg).map_err(|_| "Invalid tunnel settings.")?;
    database(paths)?
        .execute(
            "INSERT INTO proxy_tunnel_revisions(host_id,settings)
      SELECT ?1,?2 WHERE NOT EXISTS (SELECT 1 FROM
      (SELECT settings FROM proxy_tunnel_revisions WHERE host_id=?1 ORDER BY revision DESC LIMIT 1)
      WHERE settings=?2)",
            params![cfg.host_id, data],
        )
        .map_err(|_| "Could not save tunnel settings.")?;
    Ok(())
}

pub(super) fn owner(paths: &AppPaths) -> String {
    format!(
        "{:x}",
        Sha256::digest(paths.config_dir().to_string_lossy().as_bytes())
    )
}

pub(super) fn credential(paths: &AppPaths, identity: &str, create: bool) -> Result<String, String> {
    let scope = owner(paths);
    let err = "System credential store unavailable. Unlock it and try again.";
    let key = keyring::Entry::new("CodexHub.Proxy", &format!("{}-{identity}", &scope[..16]))
        .map_err(|_| err)?;
    match key.get_password() {
        Ok(s)
            if s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) =>
        {
            Ok(s)
        }
        Err(keyring::Error::NoEntry) if create => {
            let value = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            key.set_password(&value).map_err(|_| err)?;
            Ok(value)
        }
        Err(keyring::Error::NoEntry) | Ok(_) => {
            Err("The original proxy credential is missing or invalid.".into())
        }
        Err(_) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_storage_retains_revisions_and_respects_manual_pause() {
        let paths = AppPaths::for_tests();
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let mut saved = Saved {
            host_id: "fixture-id".into(),
            alias: "fixture".into(),
            identity: "fixture-binding".into(),
            options: Options {
                remote_port: None,
                auto_recover: true,
                auto_reconnect: true,
                restore_on_startup: true,
            },
            port: 27111,
            enabled: true,
            paused: false,
            restore_pending: false,
            installed: true,
            legacy: false,
            adoption: None,
            detached: false,
        };
        save(&paths, &saved).unwrap();
        save(&paths, &saved).unwrap();
        assert!(load(&paths).unwrap()["fixture-id"].should_restore());
        saved.paused = true;
        save(&paths, &saved).unwrap();
        let loaded = load(&paths).unwrap().remove("fixture-id").unwrap();
        assert!(!loaded.should_restore());
        assert_eq!(loaded.status().phase, Phase::Paused);
        assert_eq!(loaded.port, 27111);
        let rows: i64 = database(&paths)
            .unwrap()
            .query_row("SELECT count(*) FROM proxy_tunnel_revisions", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rows, 2);
        saved.paused = false;
        saved.options.restore_on_startup = false;
        assert!(!saved.should_restore());
        saved.options.restore_on_startup = true;
        saved.restore_pending = true;
        assert!(!saved.should_restore());
        assert_eq!(saved.status().phase, Phase::Error);
        let view = serde_json::to_value(saved.status()).unwrap();
        assert!(view.get("identity").is_none() && view.get("alias").is_none());
        assert!(view["options"]["autoReconnect"].as_bool().unwrap());
        saved.options.remote_port = Some(22);
        assert!(saved.options.validate().is_err());
    }
}
