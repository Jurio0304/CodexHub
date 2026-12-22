use super::{recovery, relay::Relay, remote, Saved};
use crate::{
    read_settings, services::updater_operations as network, ssh, AppPaths, NetworkProxyMode,
};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    time::timeout,
};

pub(super) const HEARTBEAT: Duration = Duration::from_secs(30);

fn pulse_due(last: Option<(std::time::Instant, bool)>, enabled: bool) -> bool {
    match last {
        Some((at, before)) if before == enabled => enabled && at.elapsed() >= HEARTBEAT,
        _ => true, // The initial policy and later preference changes go out immediately.
    }
}

#[cfg(any(windows, test))]
fn system_endpoint(value: &str) -> Option<u16> {
    let v = if value.contains('=') {
        ["https", "http"].iter().find_map(|kind| {
            value
                .split(';')
                .filter_map(|entry| entry.split_once('='))
                .find(|(scheme, _)| scheme.trim().eq_ignore_ascii_case(kind))
                .map(|(_, proxy)| proxy.trim())
        })?
    } else {
        value.trim()
    };
    let url = network::normalize_proxy_url(v)?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    url.port_or_known_default().filter(|p| *p > 0)
}

#[cfg(windows)]
fn windows_proxy() -> Option<u16> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let key = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    if key.get_value::<u32, _>("ProxyEnable").ok()? != 1 {
        return None;
    }
    system_endpoint(&key.get_value::<String, _>("ProxyServer").ok()?)
}

pub(super) fn local_ports(paths: &AppPaths) -> Result<Vec<u16>, String> {
    let settings = read_settings(paths).map_err(|_| "Could not read proxy settings.")?;
    if settings.network_proxy_mode == NetworkProxyMode::Direct {
        return Err("Direct mode is selected. Choose Auto or a local HTTP proxy.".into());
    }
    let mut ports = Vec::new();
    #[cfg(windows)]
    if settings.network_proxy_mode == NetworkProxyMode::Auto {
        if let Some(port) = windows_proxy().filter(|&p| network::localhost_proxy_port_is_open(p)) {
            ports.push(port)
        }
    }
    for r in network::remote_codex_proxy_tunnel_candidates(&settings).0 {
        if r.proxy_environment_url(12345)?.starts_with("http://") && !ports.contains(&r.local_port)
        {
            ports.push(r.local_port)
        }
    }
    if ports.is_empty() {
        return Err("No local HTTP CONNECT proxy is available. Check proxy settings.".into());
    }
    Ok(ports)
}

pub(super) fn local_port(paths: &AppPaths) -> Result<u16, String> {
    local_ports(paths).map(|p| p[0])
}

// ExitOnForwardFailure makes the ready signal conditional on the SSH server accepting -R.
// Keeping stdin open also makes a crashed desktop release its remote listener.
fn args(alias: &str, remote_port: u16, relay_port: u16) -> Result<Vec<String>, String> {
    let spec = ssh::ReverseProxyTunnel::new(relay_port, remote_port)?.remote_forward_spec();
    let mut args = vec!["-T".to_string()];
    for setting in [
        "BatchMode=yes",
        "IgnoreUnknown=StdinNull,ForkAfterAuthentication",
        "StrictHostKeyChecking=yes",
        "ControlMaster=no",
        "ControlPath=none",
        "ExitOnForwardFailure=yes",
        "ServerAliveInterval=20",
        "ServerAliveCountMax=3",
        "ConnectTimeout=12",
        "ForwardAgent=no",
        "ForwardX11=no",
        "PermitLocalCommand=no",
        "RequestTTY=no",
        "StdinNull=no",
        "ForkAfterAuthentication=no",
    ] {
        args.extend(["-o".into(), setting.into()]);
    }
    args.extend(["-R".into(), spec, ssh::validate_ssh_alias(alias)?]);
    args.extend(["sh".into(), "-s".into()]);
    Ok(args)
}

// Keep shell quoting intact on Windows OpenSSH by using the same stdin path as provisioning.
fn handshake(remote_port: u16, hold: bool) -> String {
    let (prefix, wait) = if hold {
        ("exec ", "sys.stdin.buffer.read(1)")
    } else {
        ("", "")
    };
    format!(
        r#"{prefix}python3 -I -B -c 'import sys,os
port={remote_port}
addresses=[]
for n in ("tcp","tcp6"):
 p="/proc/net/"+n
 if os.path.exists(p):
  for l in open(p).readlines()[1:]:
   v=l.split()
   if v[3]=="0A" and int(v[1].split(":")[1],16)==port: addresses.append(v[1].split(":")[0])
if "0100007F" not in addresses or any(x not in ("0100007F","00000000000000000000000001000000") for x in addresses): sys.exit(1)
print("CODEXHUB_FORWARD_READY",flush=True)
{wait}'
"#
    )
}

// The existing client already uses this URL. Test it without writing any remote state.
pub(super) fn probe_forward(alias: &str, port: u16, local: u16) -> Result<u64, String> {
    if !network::localhost_proxy_port_is_open(local) {
        return Err("The original local proxy is unavailable.".into());
    }
    let started = std::time::Instant::now();
    let check = handshake(port, false);
    let script = format!(
        r#"set -e
{check}
code=$(curl -q -s --noproxy '' --proxy http://127.0.0.1:{port} --max-time 12 -o /dev/null -w '%{{http_code}}' https://auth.openai.com/.well-known/openid-configuration)
test "$code" = 200 && echo CODEXHUB_FORWARD_VERIFIED
"#
    );
    let result = ssh::run_ssh_script(alias, &script, 28000)
        .map_err(|_| "Cannot check the original SSH forward.")?;
    if !result.success()
        || !result
            .stdout
            .lines()
            .any(|l| l.trim() == "CODEXHUB_FORWARD_READY")
        || !result
            .stdout
            .lines()
            .any(|l| l.trim() == "CODEXHUB_FORWARD_VERIFIED")
    {
        return Err("Could not verify the original loopback proxy through SSH.".into());
    }
    Ok(started.elapsed().as_millis() as u64)
}

pub(super) struct Connection {
    pub child: Child,
    // Tokio's Child::wait closes the child's stdin on the first poll. Keep the write
    // end here for the lifetime of the forward, including cancelled monitor polls.
    _keepalive: ChildStdin,
    pub receipt: Option<recovery::Receipt>,
    last_pulse: Option<(std::time::Instant, bool)>,
    pub relay: Relay,
    pub upstream: u16,
}

pub(super) async fn forward(
    alias: &str,
    remote_port: u16,
    local_port: u16,
) -> Result<Child, String> {
    // An adopted supervisor forward must never acquire an authenticated guardian.
    Ok(open_ssh(alias, remote_port, local_port, None).await?.0)
}

// Respect SSH configuration, but never authorize recovery on shared/extra forwards.
fn dedicated(config: &str, remote: u16, local: u16) -> bool {
    let expected = format!("remoteforward [127.0.0.1]:{remote} [127.0.0.1]:{local}");
    let mut forwards = config.lines().filter(|s| {
        matches!(
            s.split_whitespace().next(),
            Some("remoteforward" | "localforward" | "dynamicforward")
        )
    });
    forwards.next() == Some(expected.as_str())
        && forwards.next().is_none()
        && config
            .lines()
            .any(|s| matches!(s, "controlmaster false" | "controlmaster no"))
        && !config
            .lines()
            .any(|s| s.starts_with("controlpath ") && s != "controlpath none")
}

async fn dedicated_config(args: &[String], remote: u16, local: u16) -> bool {
    let mut cmd = Command::new("ssh");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let check = cmd
        .arg("-G")
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    matches!(timeout(Duration::from_secs(5),check).await, Ok(Ok(out)) if out.status.success()
        && dedicated(&String::from_utf8_lossy(&out.stdout),remote,local))
}

async fn open_ssh(
    alias: &str,
    remote_port: u16,
    local_port: u16,
    tunnel: Option<String>,
) -> Result<(Child, Option<recovery::Receipt>), String> {
    let args = args(alias, remote_port, local_port)?;
    let tunnel = if tunnel.is_some() && dedicated_config(&args, remote_port, local_port).await {
        tunnel
    } else {
        None
    };
    let mut cmd = Command::new("ssh");
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = cmd
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "Could not start OpenSSH.")?;
    let script = match &tunnel {
        Some(id) => recovery::handshake(remote_port, id),
        None => handshake(remote_port, true),
    };
    let send = child
        .stdin
        .as_mut()
        .ok_or("SSH input unavailable.")?
        .write_all(script.as_bytes());
    timeout(Duration::from_secs(20), send)
        .await
        .map_err(|_| "SSH handshake timed out.")?
        .map_err(|_| "SSH handshake failed.")?;
    let mut reader = BufReader::new(
        child
            .stdout
            .take()
            .ok_or("SSH output unavailable.")?
            .take(16384),
    );
    let ready = timeout(Duration::from_secs(20), async {
        let mut line = String::new();
        for _ in 0..12 {
            line.clear();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                break;
            }
            if line.trim() == "CODEXHUB_FORWARD_READY" {
                return Some(None);
            }
            if let Some(data) = line.trim_end().strip_prefix("CODEXHUB_FORWARD_READY ") {
                let receipt =
                    recovery::Receipt::parse(data, tunnel.clone()?, child.id()?, remote_port)?;
                return Some(Some(receipt));
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
    .ok_or(
        "SSH did not confirm a loopback-only forward. Check SSH access and port availability.",
    )?;
    Ok((child, ready))
}

impl Connection {
    pub async fn open(cfg: &Saved, upstream: u16, token: &str) -> Result<Self, String> {
        let relay = Relay::bind(upstream, token).await?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let (child, receipt) = open_ssh(&cfg.alias, cfg.port, relay.port(), Some(id)).await?;
        let mut link = Self::from_forward(child, relay, upstream)?;
        link.receipt = receipt;
        Ok(link)
    }

    fn from_forward(mut child: Child, relay: Relay, upstream: u16) -> Result<Self, String> {
        let keepalive = child.stdin.take().ok_or("SSH input unavailable.")?;
        Ok(Self {
            child,
            _keepalive: keepalive,
            receipt: None,
            last_pulse: None,
            relay,
            upstream,
        })
    }

    pub async fn arm(&mut self, key: &str, enabled: bool) -> Result<(), String> {
        self.write(key.as_bytes()).await?;
        self.pulse(enabled).await
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), String> {
        timeout(Duration::from_secs(4), self._keepalive.write_all(data))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| "SSH tunnel disconnected.".into())
    }

    // The monitor samples the live option without replacing an active transport.
    pub async fn pulse(&mut self, enabled: bool) -> Result<(), String> {
        if self.receipt.is_none() || !pulse_due(self.last_pulse, enabled) {
            return Ok(());
        }
        self.write(if enabled { b"1" } else { b"0" }).await?;
        self.last_pulse = Some((std::time::Instant::now(), enabled));
        Ok(())
    }

    pub async fn verify(&mut self, cfg: &Saved, token: &str) -> Result<(), String> {
        let alias = cfg.alias.clone();
        let port = cfg.port;
        let secret = token.to_owned();
        let before = self.relay.stats().2;
        let probe = tokio::task::spawn_blocking(move || remote::verify(&alias, port, &secret));
        // The bounded blocking probe must finish before a requested stop releases the port.
        probe
            .await
            .map_err(|_| "Proxy verification worker stopped.")??;
        if self.relay.stats().2 <= before || !self.alive() {
            return Err("The remote check did not traverse this authenticated relay.".into());
        }
        Ok(())
    }

    pub fn alive(&mut self) -> bool {
        self.relay.is_alive() && matches!(self.child.try_wait(), Ok(None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_periodic_traffic_when_disabled_and_no_burst_after_sleep() {
        let now = std::time::Instant::now();
        assert_eq!(HEARTBEAT, Duration::from_secs(30));
        for enabled in [false, true] {
            assert!(pulse_due(None, enabled));
            assert!(pulse_due(Some((now, !enabled)), enabled));
            assert!(!pulse_due(Some((now, enabled)), enabled));
            assert_eq!(
                pulse_due(Some((now - HEARTBEAT, enabled)), enabled),
                enabled
            );
        }
    }
    #[test]
    fn never_guard_an_extra_or_multiplexed_forward() {
        let cfg = "controlmaster false\nremoteforward [127.0.0.1]:23111 [127.0.0.1]:35678\n";
        assert!(dedicated(cfg, 23111, 35678));
        for extra in [
            "remoteforward /tmp/sock remote:1",
            "localforward 5900 [localhost]:0",
            "dynamicforward 3000",
            "controlpath /tmp/shared",
        ] {
            assert!(!dedicated(&format!("{cfg}{extra}"), 23111, 35678));
        }
        assert!(!dedicated(&cfg.replace("false", "true"), 23111, 35678));
        assert!(!dedicated(cfg, 23111, 35679));
    }

    #[test]
    fn windows_proxy_only_uses_anonymous_http_loopback() {
        assert_eq!(
            system_endpoint("http=127.0.0.1:7890;https=localhost:7892"),
            Some(7892)
        );
        for v in [
            "http://a:b@localhost:8080",
            "https://127.0.0.1:443",
            "http://example.org:9000",
            "localhost:9000/test",
            "socks=localhost:9876",
        ] {
            assert_eq!(system_endpoint(v), None)
        }
    }
    #[test]
    fn forward_cannot_supply_flags_and_never_binds_a_public_address() {
        let args = args("gpu-box", 25789, 34567).unwrap();
        assert!(args.iter().any(|a| a == "127.0.0.1:25789:127.0.0.1:34567"));
        assert!(args.iter().any(|a| a == "ExitOnForwardFailure=yes"));
        assert!(super::args("-evil", 25789, 34567).is_err());
    }

    // Run a local child with the same EOF contract as the remote SSH handshake.
    #[tokio::test]
    async fn monitor_keeps_forward_open_until_explicit_close() {
        const PIPE_CHILD: &str = "CODEXHUB_PROXY_STDIN_TEST";
        if std::env::var_os(PIPE_CHILD).is_some() {
            use std::io::Read;
            let mut byte = [0u8; 1];
            assert_eq!(std::io::stdin().read(&mut byte).unwrap(), 0);
            return;
        }
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        let child = cmd
            .arg("monitor_keeps_forward_open_until_explicit_close")
            .env(PIPE_CHILD, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let relay = Relay::bind(7892, &"a".repeat(64)).await.unwrap();
        let mut link = Connection::from_forward(child, relay, 7892).unwrap();
        for _ in 0..2 {
            assert!(timeout(Duration::from_millis(250), link.child.wait())
                .await
                .is_err());
            assert!(link.alive());
        }
        drop(link._keepalive);
        assert!(timeout(Duration::from_secs(5), link.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }

    // Explicit opt-in only. Open a transient forward without installing a proxy or reloading Codex.
    #[tokio::test]
    #[ignore = "requires a user-selected SSH alias and loopback HTTP proxy port"]
    async fn temporary_proxy_route() {
        let alias = std::env::var("CODEXHUB_PROXY_ACCEPTANCE_ALIAS").expect("explicit SSH alias");
        let upstream = std::env::var("CODEXHUB_PROXY_ACCEPTANCE_PORT")
            .expect("explicit local proxy")
            .parse::<u16>()
            .unwrap();
        let port = super::super::store::random_port();
        let cfg = Saved {
            alias: ssh::validate_ssh_alias(&alias).unwrap(),
            host_id: "probe".into(),
            identity: "probe".into(),
            options: super::super::Options {
                remote_port: None,
                auto_recover: true,
                auto_reconnect: false,
                restore_on_startup: false,
            },
            port,
            enabled: false,
            paused: false,
            restore_pending: false,
            installed: false,
            legacy: false,
            adoption: None,
            detached: false,
        };
        let entry = remote::inspect(&cfg.alias, port).unwrap();
        assert!(
            entry.port_available && entry.launcher_ready,
            "Preflight requires a free port and a working Codex launcher."
        );
        let key = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let mut link = Connection::open(&cfg, upstream, &key).await.unwrap();
        link.verify(&cfg, &key)
            .await
            .expect("Check the initial authenticated route.");
        // Exercise the monitor branch before sending a second request on the same forward.
        assert!(timeout(Duration::from_secs(2), link.child.wait())
            .await
            .is_err());
        let result = link.verify(&cfg, &key).await;
        drop(link._keepalive);
        let exited = timeout(Duration::from_secs(8), link.child.wait())
            .await
            .unwrap()
            .unwrap();
        assert!(
            exited.success(),
            "The temporary channel did not close cleanly."
        );
        result.expect("Check for HTTP 407, then an authenticated 200 through the local relay.");
    }
}
