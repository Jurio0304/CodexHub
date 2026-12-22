//! Proxy changes use the same per-user writer lock and launcher as profile updates.
use crate::{services::codex_runtime, ssh};

const TRANSACTION: &str = include_str!("remote_scope.py");
const MARKER: &str = "CODEXHUB_PROXY=";
const INVALID: &str = "Could not verify the remote proxy operation.";
pub(super) const FOREIGN: &str =
    "Another CodexHub installation manages this proxy. Stop it there first.";
const LAUNCHER: &str = "Install Codex in ~/.local/bin and check the login shell PATH first.";

#[derive(Debug, PartialEq)]
pub(super) struct Inspection {
    pub(super) managed: bool,
    pub(super) legacy: bool,
    pub(super) legacy_listening: bool,
    pub(super) port_available: bool,
    pub(super) launcher_ready: bool,
}

fn valid_token(token: &str) -> Result<(), String> {
    if token.len() == 64
        && token
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        Ok(())
    } else {
        Err("Invalid proxy credential.".into())
    }
}

// No SSH output, including malformed protocol lines, is forwarded to the UI.
fn response(out: &ssh::SshCommandOutput) -> Result<&str, String> {
    let mut markers = out.stdout.lines().filter_map(|s| s.strip_prefix(MARKER));
    let first = markers.next();
    if markers.next().is_some() {
        return Err(INVALID.into());
    }
    if out.success() {
        return first.ok_or_else(|| INVALID.into());
    }
    let message = match first {
        Some("dependencies") => "The remote proxy needs Python 3.6+ and curl.",
        Some("owner") => FOREIGN,
        Some("unsafe") => "Check ownership and permissions of ~/.codex-hub and its proxy files.",
        Some("launcher") => LAUNCHER,
        Some("conflict") => {
            "Remote proxy settings conflict. Inspect ~/.codex-hub/env and its backups."
        }
        Some("verify") => "Official login site unreachable through the authenticated SSH tunnel.",
        Some("challenge") => {
            "Remote port did not require proxy authentication. Check tunnel ownership."
        }
        _ if out.timed_out => "Remote proxy operation timed out. Check the SSH connection.",
        None if out.exit_code == Some(255) => {
            "Cannot run the proxy operation over SSH. Check the connection."
        }
        _ if out.stdout.contains("CODEXHUB_RUNTIME_WRITER_BLOCKED=") => {
            "Remote Codex is busy or its runtime could not be verified. Retry after maintenance."
        }
        _ => INVALID,
    };
    Err(message.into())
}

fn execute(alias: &str, script: &str, timeout: u64) -> Result<String, String> {
    let out = ssh::run_ssh_script(alias, &script.replace("\r\n", "\n"), timeout)
        .map_err(|_| "Cannot run the proxy operation over SSH. Check the connection.")?;
    response(&out).map(str::to_owned)
}

fn script(action: &str, port: u16, token: &str) -> Result<String, String> {
    if action != "inspect" {
        valid_token(token)?;
    } else if !token.is_empty() {
        return Err(INVALID.into());
    }
    if !matches!(action, "inspect" | "apply" | "restore")
        || (port < 1024 && !(port == 0 && action != "apply"))
    {
        return Err(INVALID.into());
    }
    // The literal here-doc is piped into python3 on stdin, never supplied with -c.
    let body = format!(
        r#"set +x
if ! command -v python3 >/dev/null 2>&1; then echo CODEXHUB_PROXY=dependencies; exit 1; fi
python3 -I -B - 2>/dev/null <<'CODEXHUB_PROXY_TX'
{TRANSACTION}
import sys
if sys.version_info < (3, 6):
    fail('dependencies')
result = transaction('{action}', {port}, b'{token}')
print('CODEXHUB_PROXY=' + result)
CODEXHUB_PROXY_TX
exit $?
"#
    );
    Ok(if action == "inspect" {
        body
    } else {
        codex_runtime::with_remote_codex_runtime_writer_lock(&body)
    })
}

fn parse_inspection(value: &str) -> Result<Inspection, String> {
    let bits = value.strip_prefix("inspect:").ok_or(INVALID)?.as_bytes();
    if bits.len() != 5 || !bits.iter().all(|&b| matches!(b, b'0' | b'1')) {
        return Err(INVALID.into());
    }
    Ok(Inspection {
        managed: bits[0] == b'1',
        legacy: bits[1] == b'1',
        legacy_listening: bits[2] == b'1',
        port_available: bits[3] == b'1',
        launcher_ready: bits[4] == b'1',
    })
}

pub(super) fn inspect(alias: &str, port: u16) -> Result<Inspection, String> {
    parse_inspection(&execute(alias, &script("inspect", port, "")?, 25_000)?)
}

pub(super) fn apply(alias: &str, port: u16, token: &str) -> Result<bool, String> {
    let tx = script("apply", port, token)?;
    let mut result = execute(alias, &tx, 60_000)?;
    let mut upgraded = false;
    if result == "reconcile" {
        // Reconcile acquires the writer lock itself. Never nest the two locks.
        let runtime = codex_runtime::reconcile_remote_codex_runtime(alias, 120_000, None, None)
            .map_err(|_| "Could not upgrade the Codex launcher. Check the host installation.")?;
        if !runtime.completed()
            || runtime.status == codex_runtime::CodexRuntimeReconcileStatus::NotInstalled
        {
            return Err(LAUNCHER.into());
        }
        upgraded = runtime.launcher_changed || runtime.target_changed;
        result = execute(alias, &tx, 60_000)?;
    }
    match result.as_str() {
        "changed" => Ok(true),
        "unchanged" => Ok(upgraded),
        _ => Err(INVALID.into()),
    }
}

pub(super) fn restore(alias: &str, token: &str) -> Result<bool, String> {
    match execute(alias, &script("restore", 0, token)?, 60_000)?.as_str() {
        "changed" => Ok(true),
        "unchanged" => Ok(false),
        _ => Err(INVALID.into()),
    }
}

fn verification_script(port: u16, token: &str) -> Result<String, String> {
    valid_token(token)?;
    if port < 1024 {
        return Err(INVALID.into());
    }
    // Check the anonymous challenge first. Ignore .curlrc and inherited NO_PROXY.
    Ok(format!(
        r#"set +x
if ! command -v curl >/dev/null 2>&1; then echo CODEXHUB_PROXY=dependencies; exit 1; fi
url=https://auth.openai.com/.well-known/openid-configuration
proxy=http://127.0.0.1:{port}
challenge=$(curl -q -s --max-time 5 --noproxy '' --proxy "$proxy" -o /dev/null -w '%{{http_connect}}' "$url" </dev/null)
if [ "$challenge" != 407 ]; then echo CODEXHUB_PROXY=challenge; exit 1; fi
status=$(curl -q -s --max-time 15 --noproxy '' --proxy "$proxy" --proxy-basic -K - -o /dev/null -w '%{{http_connect}}:%{{http_code}}' "$url" <<'CODEXHUB_PROXY_CURL'
proxy-user = "codexhub:{token}"
CODEXHUB_PROXY_CURL
)
if [ "$?" -ne 0 ] || [ "$status" != '200:200' ]; then echo CODEXHUB_PROXY=verify; exit 1; fi
echo CODEXHUB_PROXY=verified
"#
    ))
}

pub(super) fn verify(alias: &str, port: u16, token: &str) -> Result<(), String> {
    if execute(alias, &verification_script(port, token)?, 30_000)? != "verified" {
        return Err(INVALID.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_uses_a_bounded_protocol_and_never_echoes_remote_errors() {
        assert_eq!(
            parse_inspection("inspect:01101").unwrap(),
            Inspection {
                managed: false,
                legacy: true,
                legacy_listening: true,
                port_available: false,
                launcher_ready: true,
            }
        );
        for malformed in ["inspect:111111", "inspect:0", "inspect:21300", "raw"] {
            assert!(parse_inspection(malformed).is_err());
        }
        let output = ssh::SshCommandOutput {
            command: "ssh fixture".into(),
            exit_code: Some(1),
            stdout: "CODEXHUB_PROXY=owner\nCODEXHUB_PROXY=private-message\n".into(),
            stderr: "private-message".into(),
            duration_ms: 1,
            timed_out: false,
        };
        assert_eq!(response(&output).unwrap_err(), INVALID);
        let disconnected = ssh::SshCommandOutput {
            exit_code: Some(255),
            stdout: String::new(),
            ..output
        };
        assert_eq!(
            response(&disconnected).unwrap_err(),
            "Cannot run the proxy operation over SSH. Check the connection."
        );
        let preview = script("inspect", 0, "").unwrap();
        assert!(!preview.contains("codexhub_runtime_lock_acquire"));
        assert!(preview.contains("transaction('inspect'"));
    }

    #[test]
    fn credential_checks_precede_shell_construction_and_never_use_argv() {
        let token = "1a".repeat(32);
        for invalid in [
            "1a".repeat(31),
            token.to_uppercase(),
            format!("{token}'\n"),
            "x".repeat(64),
        ] {
            assert!(script("apply", 23456, &invalid).is_err());
            assert!(script("restore", 0, &invalid).is_err());
            assert!(verification_script(23456, &invalid).is_err());
        }
        assert!(script("apply", 0, &token).is_err());
        assert!(verification_script(1023, &token).is_err());
        for tx in [
            script("apply", 23456, &token).unwrap(),
            script("restore", 0, &token).unwrap(),
        ] {
            assert!(tx.starts_with(codex_runtime::REMOTE_CODEX_RUNTIME_WRITER_LOCK_PRELUDE));
            assert!(tx.find("<<'CODEXHUB_PROXY_TX'").unwrap() < tx.find(&token).unwrap());
            assert_eq!(tx.matches(&token).count(), 1);
        }
        let verify = verification_script(23456, &token).unwrap();
        assert_eq!(verify.matches(&token).count(), 1);
        assert!(verify.contains(&format!(
            "proxy-user = \"codexhub:{token}\"\nCODEXHUB_PROXY_CURL"
        )));
        assert!(verify.contains("--proxy-basic -K -"));
        assert!(verify.contains("!= 407"));
        assert!(verify.contains("200:200"));
    }

    // Exercise the actual generated launcher against a fake executable. No SSH,
    // real shell startup files or production runtime paths are involved.
    #[cfg(target_os = "linux")]
    #[test]
    fn scoped_proxy_migrates_and_restores_in_an_isolated_home() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let launcher = codex_runtime::REMOTE_CODEX_RUNTIME_RECONCILE_SCRIPT
            .split_once("<<'CODEXHUB_CODEX_LAUNCHER'\n")
            .unwrap()
            .1
            .split_once("\nCODEXHUB_CODEX_LAUNCHER")
            .unwrap()
            .0;
        let fixture = format!(
            r####"
import os, tempfile, subprocess
from pathlib import Path
with tempfile.TemporaryDirectory() as temp:
    os.environ.update(HOME=temp, SHELL=temp+'/login-shell', PATH='/usr/bin:/bin')
    for key in list(os.environ):
        if key.lower().endswith('_proxy'):
            del os.environ[key]
    exec({TRANSACTION:?})
    HUB.mkdir(mode=0o700)
    LAUNCHER.parent.mkdir(parents=True)
    LAUNCHER.write_text({launcher:?})
    LAUNCHER.chmod(0o700)
    login=HOME/'login-shell'
    login.write_text('#!/bin/sh\nPATH="$HOME/.local/bin:$PATH"; exec /bin/sh -c "$2"\n')
    login.chmod(0o700)
    target=HOME/'fake-codex'
    target.write_text('#!/bin/sh\ncase "$HTTPS_PROXY" in http://codexhub:*@127.0.0.1:23456) exit 0 ;; *) exit 1 ;; esac\n')
    target.chmod(0o700)
    (HUB/'codex-target').write_text(str(target)+'\n')
    orig=b"# preserved\nexport HTTPS_PROXY='http://127.0.0.1:17892'\nexport NO_PROXY='localhost,127.0.0.1,::1'\n"
    SHARED.write_bytes(orig)
    token=b'a'*64
    assert transaction('apply',23456,token)=='changed'
    assert stat.S_IMODE(PRIVATE.stat().st_mode)==0o600
    assert token not in SHARED.read_bytes()
    subprocess.run(['/bin/sh','-c','. "$HOME/.codex-hub/env"; test -z "$HTTPS_PROXY"'],check=True)
    subprocess.run([str(LAUNCHER)],check=True)
    assert transaction('apply',23456,token)=='unchanged'
    backups=list(HUB.glob('proxy-backup-*'))
    assert len(backups)==1 and (backups[0]/'env').read_bytes()==orig
    def must_fail(action, key):
        try:
            transaction(action,23456,key)
        except SystemExit as exc:
            assert exc.code==1
            return
        raise AssertionError('unexpected write')
    must_fail('apply',b'b'*64)
    must_fail('restore',b'b'*64)
    current=SHARED.read_bytes()
    SHARED.write_bytes(current+b'export HTTPS_PROXY=other\n')
    must_fail('restore',token)
    assert PRIVATE.is_file()
    SHARED.write_bytes(current+b'export OTHER=untouched\n')
    assert transaction('restore',0,token)=='changed'
    assert transaction('restore',0,token)=='unchanged'
    assert not PRIVATE.exists()
    assert SHARED.read_bytes()==orig+b'export OTHER=untouched\n'
    # Inject a failure during the second atomic move. A failed first activation
    # must leave the shared env intact and retire the staged private settings.
    replace=os.replace
    def simulated_failure(src,dst):
        if dst==SHARED:
            raise OSError('fixture')
        replace(src,dst)
    os.replace=simulated_failure
    try:
        transaction('apply',23456,token)
        raise AssertionError('missing write failure')
    except OSError:
        assert not PRIVATE.exists() and SHARED.read_bytes()==orig+b'export OTHER=untouched\n'
    finally:
        os.replace=replace
"####
        );
        let mut child = Command::new("python3")
            .args(["-I", "-B", "-"])
            .stdin(Stdio::piped())
            .spawn()
            .expect("python3 on the Linux fixture host");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(fixture.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
}
