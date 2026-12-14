//! Handover is restricted to the signed layout of the original local Windows supervisor.
//! No SSH command lines are returned to Rust. Discovery never controls a process.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Forward {
    pub alias: String,
    pub local_port: u16,
    pub remote_port: u16,
    pub pid: u32,
    pub parent_pid: u32,
    pub started: String,
    pub released: bool,
    pub owner: String,
}

const INVALID: &str = "Could not verify the original SSH tunnel and supervisor.";
const RECHECK: &str = "SSH handover failed. Inspect the supervisor and the timestamped script backup before retrying.";

fn valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 128
        && !alias.starts_with('-')
        && alias
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn valid_owner(owner: &str) -> bool {
    owner.len() == 64
        && owner
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn parse(text: &str) -> Result<Vec<Forward>, String> {
    let mut found = Vec::<Forward>::new();
    for line in text.lines() {
        let mut fields = line.split('|');
        let mut number = || -> Result<u32, String> {
            fields
                .next()
                .and_then(|f| f.parse().ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| INVALID.into())
        };
        let pid = number()?;
        let parent_pid = number()?;
        let local_port = u16::try_from(number()?).map_err(|_| INVALID)?;
        let remote_port = u16::try_from(number()?).map_err(|_| INVALID)?;
        let alias = fields.next().ok_or(INVALID)?;
        let started = fields.next().ok_or(INVALID)?;
        let owner = fields.next().ok_or(INVALID)?;
        if fields.next().is_some()
            || pid == parent_pid
            || !valid_alias(alias)
            || !started.bytes().all(|c| c.is_ascii_digit())
            || started.parse::<i64>().unwrap_or(0) <= 0
            || (!owner.is_empty() && !valid_owner(owner))
            || found
                .iter()
                .any(|f| f.pid == pid || f.alias.eq_ignore_ascii_case(alias))
        {
            return Err(INVALID.into());
        }
        found.push(Forward {
            alias: alias.into(),
            local_port,
            remote_port,
            pid,
            parent_pid,
            started: started.into(),
            released: !owner.is_empty(),
            owner: owner.into(),
        });
    }
    Ok(found)
}

pub(super) fn discover() -> Result<Vec<Forward>, String> {
    parse(&probe("discover", "")?)
}

pub(super) fn owns(
    alias: &str,
    owner: &str,
    local_port: u16,
    remote_port: u16,
) -> Result<bool, String> {
    if !valid_alias(alias) || !valid_owner(owner) || local_port == 0 || remote_port == 0 {
        return Err(INVALID.into());
    }
    let request = format!("{alias}|{owner}|{local_port}|{remote_port}");
    match probe("owns", &request)?.trim() {
        "yes" => Ok(true),
        "no" | "" => Ok(false),
        _ => Err(INVALID.into()),
    }
}

pub(super) fn release(f: &Forward, owner: &str) -> Result<(), String> {
    handover("release", f, owner)
}

#[cfg(test)]
pub(super) fn preview_release(f: &Forward) -> Result<(), String> {
    let owner = if f.released {
        f.owner.clone()
    } else {
        "a".repeat(64)
    };
    handover("preview", f, &owner)
}

fn handover(mode: &str, f: &Forward, owner: &str) -> Result<(), String> {
    if !valid_alias(&f.alias)
        || !valid_owner(owner)
        || (f.released && f.owner != owner)
        || f.pid == 0
        || f.parent_pid == 0
        || f.pid == f.parent_pid
        || f.local_port == 0
        || f.remote_port == 0
        || f.started.parse::<i64>().unwrap_or(0) <= 0
    {
        return Err(INVALID.into());
    }
    let request = format!(
        "{}|{}|{}|{}|{}|{}|{}",
        f.alias, owner, f.local_port, f.remote_port, f.pid, f.parent_pid, f.started
    );
    match probe(mode, &request)?.trim() {
        "ok" => Ok(()),
        "restored" => {
            Err("SSH handover failed. The previous supervisor configuration was restored.".into())
        }
        "check" => Err(RECHECK.into()),
        _ => Err(INVALID.into()),
    }
}

#[cfg(not(windows))]
fn probe(mode: &str, _: &str) -> Result<String, String> {
    match mode {
        "discover" | "owns" => Ok(String::new()),
        _ => Err("External SSH handover requires Windows.".into()),
    }
}

#[cfg(windows)]
fn probe(mode: &str, input: &str) -> Result<String, String> {
    use std::io::{BufRead, BufReader, Read};
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use winreg::{enums::HKEY_LOCAL_MACHINE, RegKey};
    // PowerShell 7 can be installed on another drive. Use only machine-registered paths.
    let installed = RegKey::predef(HKEY_LOCAL_MACHINE)
        .open_subkey(r"SOFTWARE\Microsoft\PowerShellCore\InstalledVersions")
        .ok()
        .and_then(|versions| {
            versions.enum_keys().flatten().find_map(|key| {
                let entry = versions.open_subkey(key).ok()?;
                if !entry
                    .get_value::<String, _>("SemanticVersion")
                    .ok()?
                    .starts_with("7.")
                {
                    return None;
                }
                let exe = PathBuf::from(entry.get_value::<String, _>("InstallLocation").ok()?)
                    .join("pwsh.exe");
                (exe.is_absolute() && exe.is_file()).then_some(exe)
            })
        });
    let ps7 = installed.or_else(|| {
        std::env::var_os("ProgramFiles")
            .map(|p| PathBuf::from(p).join(r"PowerShell\7\pwsh.exe"))
            .filter(|path| path.is_file())
    });
    let powershell = ps7
        .or_else(|| {
            std::env::var_os("SystemRoot")
                .map(|p| PathBuf::from(p).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"))
        })
        .ok_or(INVALID)?;
    let mut child = Command::new(powershell)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("external.ps1"),
        ])
        .env("CODEXHUB_TUNNEL_MODE", mode)
        .env("CODEXHUB_TUNNEL_ROW", input)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| INVALID)?;
    // The pinned script defines only two short records, well below pipe capacity.
    let start = Instant::now();
    let budget = Duration::from_secs(if mode == "release" { 90 } else { 35 });
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(INVALID.into()),
            Ok(None) if start.elapsed() < budget => std::thread::sleep(Duration::from_millis(50)),
            // A release transaction owns its rollback. Never interrupt it mid-commit.
            _ if mode == "release" => return Err(RECHECK.into()),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("The local SSH discovery helper timed out.".into());
            }
        }
    }
    // A replacement watcher may inherit Windows pipe handles. Do not wait for EOF.
    let mut bytes = Vec::new();
    BufReader::new(child.stdout.take().ok_or(INVALID)?.take(1024))
        .read_until(b'!', &mut bytes)
        .map_err(|_| INVALID)?;
    if bytes.pop() != Some(b'!') {
        return Err(INVALID.into());
    }
    String::from_utf8(bytes).map_err(|_| INVALID.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_and_released_forwards_can_have_different_supervisors() {
        let owner = "a".repeat(64);
        let rows = parse(&format!("123|9|7892|17892|host-a|134111222333444555|{owner}\r\n124|12|7892|17892|42|134111222333444556|\r\n")).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].owner, owner);
        assert!(rows[0].released);
        assert_eq!(
            rows[1],
            Forward {
                alias: "42".into(),
                local_port: 7892,
                remote_port: 17892,
                pid: 124,
                parent_pid: 12,
                started: "134111222333444556".into(),
                owner: String::new(),
                released: false
            }
        );
        assert!(parse("").unwrap().is_empty());
    }

    #[test]
    fn reject_ambiguous_or_invalid_forward_records() {
        for bad in [
            "0|1|7892|17892|box|123|",
            "2|2|7892|17892|box|123|",
            "2|1|65536|17892|box|123|",
            "2|1|7892|17892|-flag|123|",
            "2|1|7892|17892|user@box|123|",
            "2|1|7892|17892|box|not-time|",
            "2|1|7892|17892|box|123|bad-owner",
            "2|1|7892|17892|box|123|\n3|1|7892|17892|box|234|",
        ] {
            assert_eq!(parse(bad), Err(INVALID.into()))
        }
    }
}
