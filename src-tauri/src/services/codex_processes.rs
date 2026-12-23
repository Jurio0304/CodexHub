use crate::*;

const PROCESS_LIMIT: usize = 128;
const PROCESS_SCANNER: &str = include_str!("codex_processes.py");
const REMOTE_SCAN_LIMIT_S: u64 = 90;

// Reserve a quarter of the SSH budget for connection setup, reporting and exit.
fn scan_budget_s(ssh_ms: u64) -> u64 {
    (ssh_ms * 3 / 4 / 1000).clamp(1, REMOTE_SCAN_LIMIT_S)
}

#[derive(Clone, Debug)]
pub(crate) enum RemoteCodexProcessGate {
    Bypass,
    ExpectClear,
    Terminate(Vec<RemoteCodexProcessIdentity>),
    ForceTerminate(Vec<RemoteCodexProcessIdentity>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteCodexProcessGateResult {
    pub(crate) targeted: usize,
    pub(crate) stopped: usize,
    pub(crate) message: String,
}

pub(crate) fn inspect_remote_codex_processes(
    alias: &str,
    timeout_ms: u64,
) -> RemoteCodexProcessPreflightItem {
    let timeout_ms = ssh::normalize_timeout_ms(Some(timeout_ms));
    let script = remote_codex_process_preflight_script(scan_budget_s(timeout_ms));
    let output = ssh::run_process_gate_script(alias, &script, timeout_ms).unwrap_or_else(|error| {
        ssh::SshCommandOutput {
            command: format!("ssh {alias} inspect remote Codex processes"),
            stdout: String::new(),
            stderr: format!("Could not inspect remote Codex processes: {error}"),
            exit_code: None,
            duration_ms: 0,
            timed_out: false,
        }
    });
    match parse_remote_codex_process_preflight(&output.stdout) {
        Ok(processes) if output.success() => {
            let message = if processes.is_empty() {
                "No running process references a managed standalone Codex release.".into()
            } else {
                format!(
                    "{} running process(es) reference managed standalone Codex releases.",
                    processes.len()
                )
            };
            RemoteCodexProcessPreflightItem {
                host_alias: alias.into(),
                ok: true,
                processes,
                message: with_scan_metrics(&output, &message),
            }
        }
        Ok(_) | Err(_) => RemoteCodexProcessPreflightItem {
            host_alias: alias.into(),
            ok: false,
            processes: Vec::new(),
            message: with_scan_metrics(&output, &preflight_failure_message(&output)),
        },
    }
}

pub(crate) fn enforce_remote_codex_process_gate(
    alias: &str,
    gate: &RemoteCodexProcessGate,
    timeout_ms: u64,
) -> Result<RemoteCodexProcessGateResult, String> {
    match gate {
        RemoteCodexProcessGate::Bypass => Ok(RemoteCodexProcessGateResult {
            targeted: 0,
            stopped: 0,
            message: "Process-impact gating was not requested for this single-host operation."
                .into(),
        }),
        RemoteCodexProcessGate::ExpectClear => {
            let inspected = inspect_remote_codex_processes(alias, timeout_ms);
            if !inspected.ok {
                return Err(inspected.message);
            }
            if !inspected.processes.is_empty() {
                return Err(format!(
                    "Process impact changed after preview. Retry the batch update. {}",
                    inspected.message
                ));
            }
            Ok(RemoteCodexProcessGateResult {
                targeted: 0,
                stopped: 0,
                message: inspected.message,
            })
        }
        RemoteCodexProcessGate::Terminate(processes)
        | RemoteCodexProcessGate::ForceTerminate(processes) => {
            let force = matches!(gate, RemoteCodexProcessGate::ForceTerminate(_));
            validate_approved_processes(processes)?;
            let ssh_ms = ssh::normalize_timeout_ms(Some(timeout_ms.max(30_000)));
            let script =
                remote_codex_process_termination_script(processes, force, scan_budget_s(ssh_ms));
            let output = ssh::run_process_gate_script(alias, &script, ssh_ms).map_err(|error| {
                format!("Could not terminate approved Codex processes: {error}")
            })?;
            let mut result = parse_remote_codex_process_termination(&output, force)
                .map_err(|reason| with_scan_metrics(&output, &reason))?;
            if result.targeted != processes.len() {
                return Err(with_scan_metrics(
                    &output,
                    "Remote process termination returned an inconsistent approval count.",
                ));
            }
            result.message = with_scan_metrics(&output, &result.message);
            Ok(result)
        }
    }
}

const SSH_SCAN_TIMEOUT: &str = "SSH timed out during the process scan.";
const REMOTE_SCAN_TIMEOUT: &str = "Remote process scan reached its deadline.";

pub(crate) fn scan_timed_out(message: &str) -> bool {
    message.starts_with(SSH_SCAN_TIMEOUT) || message.starts_with(REMOTE_SCAN_TIMEOUT)
}

// Progress records contain only a fixed stage, counters and elapsed time. Preserve
// the latest complete record on timeout without persisting raw SSH output.
fn with_scan_metrics(output: &ssh::SshCommandOutput, message: &str) -> String {
    let Some(line) = marker_value(&output.stdout, "CODEXHUB_PROCESS_METRICS") else {
        return message.into();
    };
    let fields = line.split(':').collect::<Vec<_>>();
    let [engine, stage, scans, matched, term, kill, elapsed] = fields.as_slice() else {
        return message.into();
    };
    if !matches!(*engine, "python" | "shell")
        || !matches!(
            *stage,
            "preview" | "before-term" | "after-term" | "after-kill" | "confirm-empty" | "complete"
        )
        || [scans, matched, term, kill]
            .iter()
            .any(|s| s.is_empty() || s.len() > 6 || !s.bytes().all(|b| b.is_ascii_digit()))
        || elapsed.is_empty()
        || elapsed.len() > 9
        || !elapsed.bytes().all(|b| b.is_ascii_digit())
    {
        return message.into();
    }
    let elapsed = if output.timed_out {
        output.duration_ms
    } else {
        elapsed.parse().unwrap_or_default()
    };
    format!("{message} Process scan [engine={engine}, stage={stage}, scans={scans}, matched={matched}, term={term}, kill={kill}, elapsedMs={elapsed}].")
}

fn preflight_failure_message(output: &ssh::SshCommandOutput) -> String {
    if output.timed_out {
        return SSH_SCAN_TIMEOUT.into();
    }
    let reason = marker_value(&output.stdout, "CODEXHUB_PROCESS_PREFLIGHT_REASON")
        .filter(|value| safe_reason(value))
        .unwrap_or_else(|| "identity-unavailable".into());
    if reason == "deadline-exceeded" {
        return REMOTE_SCAN_TIMEOUT.into();
    }
    format!(
        "Running Codex processes could not be verified safely ({reason}). Exit related processes and retry."
    )
}

fn parse_remote_codex_process_preflight(
    stdout: &str,
) -> Result<Vec<RemoteCodexProcessIdentity>, String> {
    if marker_value(stdout, "CODEXHUB_PROCESS_PREFLIGHT_STATUS").as_deref() != Some("ready") {
        return Err("Remote process preflight did not complete safely.".into());
    }
    let expected = marker_value(stdout, "CODEXHUB_PROCESS_PREFLIGHT_COUNT")
        .ok_or_else(|| "Remote process preflight did not return a count.".to_string())?
        .parse::<usize>()
        .map_err(|_| "Remote process preflight returned an invalid count.".to_string())?;
    if expected > PROCESS_LIMIT {
        return Err("Remote process preflight exceeded the process limit.".into());
    }
    let mut processes = Vec::new();
    for line in stdout.lines() {
        let Some(value) = line.strip_prefix("CODEXHUB_PROCESS=") else {
            continue;
        };
        let fields = value.split('\t').collect::<Vec<_>>();
        if fields.len() != 6 {
            return Err("Remote process preflight returned a malformed process row.".into());
        }
        let pid = fields[0]
            .parse::<u32>()
            .map_err(|_| "Remote process preflight returned an invalid PID.".to_string())?;
        if pid <= 1
            || fields[1].parse::<u64>().is_err()
            || !fields[1].bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err("Remote process preflight returned an invalid identity.".into());
        }
        let process_name = decode_hex(fields[2])?;
        let process_kind = match fields[3] {
            "app-server" => RemoteCodexProcessKind::AppServer,
            "app-server-proxy" => RemoteCodexProcessKind::AppServerProxy,
            "codex-session" => RemoteCodexProcessKind::CodexSession,
            "unknown" => RemoteCodexProcessKind::Unknown,
            _ => return Err("Remote process preflight returned an invalid process kind.".into()),
        };
        let version = decode_hex(fields[4])?;
        let release_path = decode_hex(fields[5])?;
        if process_name.is_empty()
            || process_name.len() > 128
            || process_name.contains(['\n', '\r', '\t'])
            || version.is_empty()
            || version.len() > 128
            || release_path.is_empty()
            || release_path.len() > 4096
            || release_path.contains(['\n', '\r', '\t'])
        {
            return Err("Remote process preflight returned unsafe process metadata.".into());
        }
        processes.push(RemoteCodexProcessIdentity {
            pid,
            start_time: fields[1].into(),
            process_name,
            process_kind,
            version,
            release_path,
        });
    }
    if processes.len() != expected {
        return Err("Remote process preflight returned an inconsistent count.".into());
    }
    processes.sort_by_key(|process| process.pid);
    if processes.windows(2).any(|pair| pair[0].pid == pair[1].pid) {
        return Err("Remote process preflight returned duplicate PIDs.".into());
    }
    Ok(processes)
}

fn validate_approved_processes(processes: &[RemoteCodexProcessIdentity]) -> Result<(), String> {
    if processes.is_empty() || processes.len() > PROCESS_LIMIT {
        return Err("Approved process selection is empty or exceeds the safety limit.".into());
    }
    let mut pids = std::collections::HashSet::new();
    for process in processes {
        if process.pid <= 1
            || process.pid > i32::MAX as u32
            || !pids.insert(process.pid)
            || process.start_time.parse::<u64>().is_err()
            || !process.start_time.bytes().all(|byte| byte.is_ascii_digit())
            || process.process_name.is_empty()
            || process.process_name.len() > 128
            || process.process_name.contains(['\n', '\r', '\t', '\0'])
            || process.process_kind == RemoteCodexProcessKind::Unknown
            || !process.release_path.starts_with('/')
            || process.release_path.len() > 4096
            || process.release_path.contains(['\n', '\r', '\t', '\0'])
        {
            return Err("Approved process identity is invalid.".into());
        }
    }
    Ok(())
}

fn parse_remote_codex_process_termination(
    output: &ssh::SshCommandOutput,
    force: bool,
) -> Result<RemoteCodexProcessGateResult, String> {
    // SSH can expire before the remote script emits its terminal counters.
    if output.timed_out {
        return Err(SSH_SCAN_TIMEOUT.into());
    }
    let status = marker_value(&output.stdout, "CODEXHUB_PROCESS_TERMINATION_STATUS")
        .unwrap_or_else(|| "failed".into());
    let reason = marker_value(&output.stdout, "CODEXHUB_PROCESS_TERMINATION_REASON")
        .filter(|value| safe_reason(value))
        .unwrap_or_else(|| "identity-unavailable".into());
    if reason == "deadline-exceeded" {
        return Err(REMOTE_SCAN_TIMEOUT.into());
    }
    if status != "stopped" || !output.success() {
        return Err(format!(
            "Approved Codex processes were not safely stopped ({reason})."
        ));
    }
    let targeted = marker_usize(&output.stdout, "CODEXHUB_PROCESS_TERMINATION_TARGETED")?;
    let stopped = marker_usize(&output.stdout, "CODEXHUB_PROCESS_TERMINATION_STOPPED")?;
    let forced = marker_usize(&output.stdout, "CODEXHUB_PROCESS_TERMINATION_FORCED")?;
    if stopped > targeted || (force && stopped != targeted) || (!force && forced != 0) {
        return Err("Remote process termination returned inconsistent stop counts.".into());
    }
    Ok(RemoteCodexProcessGateResult {
        targeted,
        stopped,
        message: if force {
            format!(
                "Force-cleared {stopped}/{targeted} approved Codex process(es); SIGKILL was required {forced} time(s) for stubborn or restarted processes."
            )
        } else {
            format!("Stopped {stopped}/{targeted} approved Codex process(es) with SIGTERM.")
        },
    })
}

fn marker_usize(stdout: &str, marker: &str) -> Result<usize, String> {
    marker_value(stdout, marker)
        .ok_or_else(|| format!("Remote process termination did not return {marker}."))?
        .parse::<usize>()
        .map_err(|_| format!("Remote process termination returned invalid {marker}."))
}

fn marker_value(stdout: &str, marker: &str) -> Option<String> {
    let prefix = format!("{marker}=");
    stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(&prefix).map(str::trim))
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn safe_reason(value: &str) -> bool {
    value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn decode_hex(value: &str) -> Result<String, String> {
    if value.is_empty()
        || value.len() % 2 != 0
        || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("Remote process preflight returned invalid hexadecimal metadata.".into());
    }
    let bytes = value
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let text = std::str::from_utf8(pair).map_err(|_| "Invalid hexadecimal metadata.")?;
            u8::from_str_radix(text, 16).map_err(|_| "Invalid hexadecimal metadata.")
        })
        .collect::<Result<Vec<_>, _>>()?;
    String::from_utf8(bytes).map_err(|_| "Remote process metadata was not UTF-8.".into())
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn remote_codex_process_termination_script(
    processes: &[RemoteCodexProcessIdentity],
    force: bool,
    budget_s: u64,
) -> String {
    // JSON arrays of numbers and strings are also Python literals. The quoted
    // heredoc keeps approved metadata out of shell expansion and process argv.
    let approvals: Vec<_> = processes
        .iter()
        .map(|p| {
            (
                p.pid,
                &p.start_time,
                &p.release_path,
                &p.process_name,
                process_kind_wire_value(&p.process_kind),
            )
        })
        .collect();
    let rows = serde_json::to_string(&approvals).expect("string and integer identities");
    process_script(
        &rows,
        force,
        budget_s,
        &shell_termination_script(processes, force),
    )
}

fn shell_termination_script(processes: &[RemoteCodexProcessIdentity], force: bool) -> String {
    let approved_rows = processes
        .iter()
        .map(|process| {
            format!(
                "printf '%s\\t%s\\t%s\\t%s\\t%s\\n' {} {} {} {} {} >>\"$approved_file\"\n",
                shell_single_quote(&process.pid.to_string()),
                shell_single_quote(&process.start_time),
                shell_single_quote(&process.release_path),
                shell_single_quote(&process.process_name),
                shell_single_quote(process_kind_wire_value(&process.process_kind)),
            )
        })
        .collect::<String>();
    complete_termination_template(force).replace("__APPROVED_ROWS__", &approved_rows)
}

fn process_kind_wire_value(kind: &RemoteCodexProcessKind) -> &'static str {
    match kind {
        RemoteCodexProcessKind::AppServer => "app-server",
        RemoteCodexProcessKind::AppServerProxy => "app-server-proxy",
        RemoteCodexProcessKind::CodexSession => "codex-session",
        RemoteCodexProcessKind::Unknown => "unknown",
    }
}

const PROCESS_DISCOVERY_FUNCTIONS: &str = r#"
# Linux uptime is monotonic. Check inside long scans and again before each signal.
read_gate_clock() {
  IFS=' .' read -r seconds hundredths unused 2>/dev/null </proc/uptime || return 2
  case "$seconds" in ''|*[!0-9]*) return 2 ;; esac
  case "$hundredths" in [0-9][0-9]) ;; *) return 2 ;; esac
  clock_ms=$((seconds * 1000 + (1$hundredths - 100) * 10))
}
emit_metrics() {
  printf 'CODEXHUB_PROCESS_METRICS=shell:%s:%s:%s:%s:%s:%s\n' "$phase" "$scans" "$peak" "$terms" "$forced" "$elapsed_ms" || exit 141
}
check_deadline() {
  read_gate_clock || { emit_result failed clock-unavailable; exit 4; }
  elapsed_ms=$((clock_ms - start_ms))
  if [ "$elapsed_ms" -lt 0 ] || [ "$elapsed_ms" -ge "$budget_ms" ]; then
    emit_result failed deadline-exceeded
    exit 4
  fi
}
begin_gate() {
  phase=$1
  scans=0 peak=0 terms=0 forced=0 elapsed_ms=0
  budget_ms=$(( ${codexhub_budget_s:-90} * 1000 ))
  read_gate_clock || { emit_result failed clock-unavailable; exit 4; }
  start_ms=$clock_ms
  metrics_ready=yes
  emit_metrics
}

# Cache direct, canonical children per scan. This also prevents an unrelated PID
# from running readlink once for every installed version.
begin_scan() {
  check_deadline
  [ -d "$release_root_real" ] && [ ! -L "$release_root_real" ] || return 2
  cached_releases=''
  for release_dir in "$release_root_real"/*; do
    [ -d "$release_dir" ] && [ ! -L "$release_dir" ] || continue
    case "$release_dir" in *[[:cntrl:]]*) return 2 ;; esac
    [ "$(readlink -f "$release_dir" 2>/dev/null)" = "$release_dir" ] || return 2
    cached_releases="$cached_releases
$release_dir"
  done
  scan_size=0
}
finish_scan() {
  check_deadline
  scans=$((scans + 1))
  [ "$scan_size" -le "$peak" ] || peak=$scan_size
  emit_metrics
}

read_uid_start() {
  identity_dir=$1
  observed_uid=''
  while read -r field value effective saved fs_uid rest; do
    if [ "$field" = Uid: ]; then observed_uid=$value; break; fi
  done 2>/dev/null <"$identity_dir/status"
  case "$observed_uid" in ''|*[!0-9]*) [ ! -d "$identity_dir" ] && return 1; return 2 ;; esac
  [ "$observed_uid" = "$current_uid" ] || return 1
  observed_ids="$effective:$saved:$fs_uid"
  IFS= read -r stat_line 2>/dev/null <"$identity_dir/stat" || return 2
  # The comm field itself can contain spaces and parentheses.
  case "$stat_line" in "$candidate_pid ("*") "*) ;; *) return 2 ;; esac
  stat_fields=${stat_line##*) }
  case "$stat_fields" in ''|*[!A-Za-z0-9[:space:]-]*) return 2 ;; esac
  set -- $stat_fields
  observed_start=${20:-}
  case "$observed_start" in ''|*[!0-9]*) return 2 ;; esac
  return 0
}

find_managed_release() {
  match_dir=$1
  matched_release=""
  match_exe=$(readlink -f "$match_dir/exe" 2>/dev/null || true)
  case "$match_exe" in
    "$release_root_real"/*/*) relative_exe=${match_exe#"$release_root_real/"}; matched_release="$release_root_real/${relative_exe%%/*}" ;;
    *)
      # One maps read covers all releases. Only the path field may match.
      matched_release=$(LC_ALL=C PREFIX="$release_root_real/" MAPS="$match_dir/maps" awk '
        BEGIN {
          prefix=ENVIRON["PREFIX"]
          file=ENVIRON["MAPS"]
          while ((rc=getline <file)>0) {
            if (!index($0, prefix)) continue
            for (i=0; i<5; i++) sub(/^[^[:space:]]+[[:space:]]+/, "")
            if (index($0, prefix)!=1) continue
            path=substr($0, length(prefix)+1)
            sep=index(path, "/")
            if (sep<2) continue
            entry=substr(path, 1, sep-1)
            if (found!="" && found!=entry) exit 2
            found=entry
          }
          if (rc<0) exit 3
          if (found!="") print prefix found
        }
      ' 2>/dev/null)
      case "$?" in
        0) ;;
        3) # Non-dumpable helpers may hide maps. Never silently skip a suspected Codex.
          case "$candidate_comm" in codex|codex-*) return 2 ;; *) return 1 ;; esac ;;
        *) return 2 ;;
      esac
      [ -n "$matched_release" ] || return 1
      ;;
  esac
  case "$matched_release" in *[[:cntrl:]]*) return 2 ;; esac
  case "$cached_releases
" in *"
$matched_release
"*) [ -d "$matched_release" ] && [ ! -L "$matched_release" ] && return 0 ;; esac
  return 2
}

classify_cmdline_hex() {
  cmdline_hex=$1
  managed_kind=unknown
  case "$cmdline_hex" in
    *006170702d7365727665720070726f787900) managed_kind=app-server-proxy ;;
    *006170702d736572766572002d2d6c697374656e00*) managed_kind=app-server ;;
    ?*00) managed_kind=codex-session ;;
  esac
}

read_managed_process() {
  candidate_dir=$1
  candidate_pid=${candidate_dir##*/}
  case "$candidate_pid" in ''|0*|*[!0-9]*) return 2 ;; esac
  [ -d "$candidate_dir" ] || return 1
  read_uid_start "$candidate_dir" || return $?
  first_uid=$observed_uid
  first_start=$observed_start
  first_ids=$observed_ids
  IFS= read -r candidate_comm 2>/dev/null <"$candidate_dir/comm" || return 2
  case "$candidate_comm" in ''|*[[:cntrl:]]*) return 2 ;; esac
  find_managed_release "$candidate_dir"
  release_status=$?
  case "$release_status" in
    0) [ "$candidate_pid" != 1 ] || return 2; first_release=$matched_release ;;
    1)
      case "$candidate_comm" in codex|codex-*) [ -r "$candidate_dir/exe" ] && [ -n "$match_exe" ] || return 2 ;; esac
      return 1
      ;;
    *) return 2 ;;
  esac
  # Classification exposes only a bounded label; raw argv never leaves the host.
  [ "$first_ids" = "$current_uid:$current_uid:$current_uid" ] || return 2
  managed_kind=unknown
  # A maps-only reference or an unrelated bundled tool must remain unknown.
  known_binary=no
  case "$match_exe:$candidate_comm" in
    "$first_release/codex:codex"|"$first_release/bin/codex:codex"|\
    "$first_release/bin/codex-code-mode-host:codex-code-mode"|\
    "$first_release/codex-resources/voice/bin/codex-voice-host:codex-voice-hos") known_binary=yes ;;
  esac
  if [ "$known_binary" = yes ] && [ -r "$candidate_dir/cmdline" ]; then
    cmdline_data=$(od -An -v -tx1 "$candidate_dir/cmdline" 2>/dev/null) || return 2
    cmdline_hex=$(printf '%s' "$cmdline_data" | tr -d '[:space:]') || return 2
    classify_cmdline_hex "$cmdline_hex"
  fi
  read_uid_start "$candidate_dir" || return 2
  [ "$observed_uid" = "$first_uid" ] && [ "$observed_ids" = "$first_ids" ] && [ "$observed_start" = "$first_start" ] || return 2
  IFS= read -r candidate_comm_after 2>/dev/null <"$candidate_dir/comm" || return 2
  [ "$candidate_comm_after" = "$candidate_comm" ] || return 2
  [ "$(readlink -f "$candidate_dir/exe" 2>/dev/null)" = "$match_exe" ] || return 2
  [ -d "$first_release" ] && [ "$(readlink -f "$first_release" 2>/dev/null)" = "$first_release" ] || return 2
  managed_pid=$candidate_pid
  managed_start=$first_start
  managed_comm=$candidate_comm
  managed_release=$first_release
  return 0
}

scan_managed_processes() {
  destination=$1
  : >"$destination" || return 2
  begin_scan || return 2
  for candidate_dir in "$proc_root"/[0-9]*; do
    [ -d "$candidate_dir" ] || continue
    check_deadline
    read_managed_process "$candidate_dir"
    candidate_status=$?
    case "$candidate_status" in
      0)
        scan_size=$((scan_size + 1))
        [ "$scan_size" -le 128 ] || { emit_result failed process-limit-exceeded; exit 4; }
        printf '%s\t%s\t%s\t%s\t%s\n' "$managed_pid" "$managed_start" "$managed_release" "$managed_comm" "$managed_kind" >>"$destination" || return 2
        ;;
      1) ;;
      *) return 2 ;;
    esac
  done
  finish_scan
  return 0
}
"#;

const REMOTE_CODEX_PROCESS_PREFLIGHT_SCRIPT: &str = r#"set -u
umask 077
proc_root=/proc
release_root="$HOME/.codex/packages/standalone/releases"
count=0
metrics_ready=no
emit_result() {
  if [ "$metrics_ready" = yes ]; then emit_metrics; fi
  printf 'CODEXHUB_PROCESS_PREFLIGHT_STATUS=%s\n' "$1"
  printf 'CODEXHUB_PROCESS_PREFLIGHT_COUNT=%s\n' "$count"
  printf 'CODEXHUB_PROCESS_PREFLIGHT_REASON=%s\n' "$2"
}
for tool in id awk readlink od tr; do
  command -v "$tool" >/dev/null 2>&1 || { emit_result failed required-tool-unavailable; exit 4; }
done
[ -d "$proc_root" ] || { emit_result failed proc-unavailable; exit 4; }
current_uid=$(id -u 2>/dev/null) || { emit_result failed uid-unavailable; exit 4; }
if [ ! -e "$release_root" ] && [ ! -L "$release_root" ]; then
  for parent in "$HOME" "$HOME/.codex" "$HOME/.codex/packages" "$HOME/.codex/packages/standalone"; do
    [ -e "$parent" ] || [ -L "$parent" ] || break
    [ -d "$parent" ] && [ -x "$parent" ] || { emit_result failed release-root-identity-unknown; exit 4; }
  done
  emit_result ready no-managed-releases
  exit 0
fi
release_root_real=$(readlink -f "$release_root" 2>/dev/null || true)
[ "$release_root_real" = "$release_root" ] && [ -d "$release_root_real" ] && [ ! -L "$release_root_real" ] || { emit_result failed release-root-identity-unknown; exit 4; }
"#;

const REMOTE_CODEX_PROCESS_PREFLIGHT_TAIL: &str = r#"
begin_gate preview
begin_scan || { emit_result failed release-root-identity-unknown; exit 4; }
for candidate_dir in "$proc_root"/[0-9]*; do
  [ -d "$candidate_dir" ] || continue
  check_deadline
  read_managed_process "$candidate_dir"
  candidate_status=$?
  case "$candidate_status" in
    0)
      count=$((count + 1))
      [ "$count" -le 128 ] || { emit_result failed process-limit-exceeded; exit 4; }
      comm_hex=$(printf '%s' "$managed_comm" | od -An -v -tx1 | tr -d '[:space:]') || { emit_result failed process-name-unavailable; exit 4; }
      version=${managed_release##*/}
      version_hex=$(printf '%s' "$version" | od -An -v -tx1 | tr -d '[:space:]') || { emit_result failed version-unavailable; exit 4; }
      release_hex=$(printf '%s' "$managed_release" | od -An -v -tx1 | tr -d '[:space:]') || { emit_result failed release-path-unavailable; exit 4; }
      printf 'CODEXHUB_PROCESS=%s\t%s\t%s\t%s\t%s\t%s\n' "$managed_pid" "$managed_start" "$comm_hex" "$managed_kind" "$version_hex" "$release_hex"
      ;;
    1) ;;
    *) emit_result failed process-identity-unknown; exit 4 ;;
  esac
done
scan_size=$count
finish_scan
phase=complete
emit_result ready scan-complete
"#;

const REMOTE_CODEX_PROCESS_TERMINATION_TEMPLATE: &str = r#"set -u
umask 077
proc_root=/proc
release_root="$HOME/.codex/packages/standalone/releases"
work_dir="${TMPDIR:-/tmp}/codexhub-process-stop.$$"
approved_file="$work_dir/approved"
current_file="$work_dir/current"
second_file="$work_dir/second"
targeted=0
stopped=0
forced=0
metrics_ready=no
emit_result() {
  if [ "$metrics_ready" = yes ]; then emit_metrics; fi
  printf 'CODEXHUB_PROCESS_TERMINATION_STATUS=%s\n' "$1"
  printf 'CODEXHUB_PROCESS_TERMINATION_TARGETED=%s\n' "$targeted"
  printf 'CODEXHUB_PROCESS_TERMINATION_STOPPED=%s\n' "$stopped"
  printf 'CODEXHUB_PROCESS_TERMINATION_FORCED=%s\n' "$forced"
  printf 'CODEXHUB_PROCESS_TERMINATION_REASON=%s\n' "$2"
}
cleanup() { rm -f "$approved_file" "$current_file" "$second_file"; rmdir "$work_dir" 2>/dev/null || true; }
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 141' PIPE
for tool in id awk readlink grep kill sleep od tr; do
  command -v "$tool" >/dev/null 2>&1 || { emit_result failed required-tool-unavailable; exit 4; }
done
[ -d "$proc_root" ] || { emit_result failed proc-unavailable; exit 4; }
current_uid=$(id -u 2>/dev/null) || { emit_result failed uid-unavailable; exit 4; }
[ -d "$release_root" ] || { emit_result failed managed-release-missing; exit 4; }
release_root_real=$(readlink -f "$release_root" 2>/dev/null || true)
[ "$release_root_real" = "$release_root" ] && [ -d "$release_root_real" ] && [ ! -L "$release_root_real" ] || { emit_result failed release-root-identity-unknown; exit 4; }
mkdir "$work_dir" 2>/dev/null || { emit_result failed work-dir-unavailable; exit 4; }
trap cleanup EXIT
: >"$approved_file" || { emit_result failed work-file-unavailable; exit 4; }
__APPROVED_ROWS__
"#;

const REMOTE_CODEX_PROCESS_TERMINATION_TAIL: &str = r#"
begin_gate before-term
targeted=$(awk 'END { print NR + 0 }' "$approved_file" 2>/dev/null) || { emit_result failed approval-unavailable; exit 4; }
[ "$targeted" -gt 0 ] && [ "$targeted" -le 128 ] || { emit_result failed approval-invalid; exit 4; }
scan_managed_processes "$current_file" || { emit_result failed process-identity-unknown; exit 4; }
tab_character=$(printf '\t')
while IFS="$tab_character" read -r pid start release comm kind; do
  grep -F -x "$pid$tab_character$start$tab_character$release$tab_character$comm$tab_character$kind" "$approved_file" >/dev/null 2>&1 || { emit_result failed process-impact-changed; exit 4; }
done <"$current_file"
scan_managed_processes "$second_file" || { emit_result failed process-identity-unknown; exit 4; }
while IFS= read -r row; do grep -F -x "$row" "$second_file" >/dev/null 2>&1 || { emit_result failed process-impact-changed; exit 4; }; done <"$current_file"
while IFS= read -r row; do grep -F -x "$row" "$current_file" >/dev/null 2>&1 || { emit_result failed process-impact-changed; exit 4; }; done <"$second_file"
while IFS="$tab_character" read -r pid start release comm kind; do
  [ -n "$pid" ] || continue
  emit_metrics
  read_managed_process "$proc_root/$pid" || { emit_result failed process-impact-changed; exit 4; }
  [ "$managed_start" = "$start" ] && [ "$managed_release" = "$release" ] && [ "$managed_comm" = "$comm" ] && [ "$managed_kind" = "$kind" ] && [ "$kind" != unknown ] || { emit_result failed process-impact-changed; exit 4; }
  check_deadline
  kill -TERM "$pid" 2>/dev/null || { emit_result failed term-failed; exit 4; }
  terms=$((terms + 1))
done <"$second_file"
phase=after-term
elapsed=0
while [ "$elapsed" -lt 5 ]; do
  scan_managed_processes "$current_file" || { emit_result failed process-identity-unknown; exit 4; }
  [ "$scan_size" -eq 0 ] && break
  sleep 1
  elapsed=$((elapsed + 1))
done
phase=confirm-empty
scan_managed_processes "$current_file" || { emit_result failed process-identity-unknown; exit 4; }
[ "$scan_size" -eq 0 ] || { emit_result failed old-process-still-running; exit 4; }
stopped=$(awk 'END { print NR + 0 }' "$second_file" 2>/dev/null) || { emit_result failed process-count-unavailable; exit 4; }
check_deadline
phase=complete
emit_result stopped completed
"#;

const REMOTE_CODEX_PROCESS_FORCE_TERMINATION_TAIL: &str = r#"
begin_gate before-term
targeted=$(awk 'END { print NR + 0 }' "$approved_file" 2>/dev/null) || { emit_result failed approval-unavailable; exit 4; }
[ "$targeted" -gt 0 ] && [ "$targeted" -le 128 ] || { emit_result failed approval-invalid; exit 4; }

# Explicit Update authorization permits exact-PID escalation only inside approved releases.
approved_release_contains() {
  wanted_release=$1
  release_allowed=no
  while IFS="$(printf '\t')" read -r approved_pid approved_start approved_release approved_comm approved_kind; do
    [ "$approved_release" != "$wanted_release" ] || release_allowed=yes
    # A fresh PID may belong to a restarted service; a recycled approved PID is ambiguous.
    if [ "$approved_pid" = "$pid" ]; then
      [ "$approved_start" = "$start" ] && [ "$approved_release" = "$release" ] &&
        [ "$approved_comm" = "$comm" ] && [ "$approved_kind" = "$kind" ] || return 5
    fi
  done <"$approved_file"
  [ "$release_allowed" = yes ] || return 3
  return 0
}

validate_force_snapshot() {
  snapshot_file=$1
  snapshot_count=0
  while IFS="$(printf '\t')" read -r pid start release comm kind; do
    [ -n "$pid" ] || continue
    [ "$kind" != unknown ] || return 2
    approved_release_contains "$release" || return $?
    snapshot_count=$((snapshot_count + 1))
    [ "$snapshot_count" -le 128 ] || return 2
  done <"$snapshot_file"
  return 0
}

snapshots_match() {
  left_file=$1
  right_file=$2
  while IFS= read -r row; do grep -F -x "$row" "$right_file" >/dev/null 2>&1 || return 1; done <"$left_file"
  while IFS= read -r row; do grep -F -x "$row" "$left_file" >/dev/null 2>&1 || return 1; done <"$right_file"
  return 0
}

stable_force_scan() {
  scan_managed_processes "$current_file" || return 2
  validate_force_snapshot "$current_file" || return $?
  scan_managed_processes "$second_file" || return 2
  validate_force_snapshot "$second_file" || return $?
  snapshots_match "$current_file" "$second_file" || return 4
  return 0
}

# Recheck the entire approved identity immediately before the exact PID signal.
signal_force_snapshot() {
  mode=$1
  while IFS="$(printf '\t')" read -r pid start release comm kind; do
    [ -n "$pid" ] || continue
    emit_metrics
    read_managed_process "$proc_root/$pid"
    identity_status=$?
    case "$identity_status" in
      0)
        [ "$managed_start" = "$start" ] && [ "$managed_release" = "$release" ] && [ "$managed_comm" = "$comm" ] && [ "$managed_kind" = "$kind" ] && [ "$kind" != unknown ] || return 2
        check_deadline
        if [ "$mode" = TERM ]; then
          if kill -TERM "$pid" 2>/dev/null; then terms=$((terms + 1)); else [ ! -d "$proc_root/$pid" ] || return 2; fi
        else
          if kill -KILL "$pid" 2>/dev/null; then forced=$((forced + 1)); else [ ! -d "$proc_root/$pid" ] || return 2; fi
        fi
        ;;
      1) ;;
      *) return 2 ;;
    esac
  done <"$second_file"
  return 0
}

cycles=0
empty_checks=0
# Reuse the post-TERM double scan. After cycle six only confirmation scans may run.
while :; do
  stable_force_scan
  scan_status=$?
  case "$scan_status" in
    0) ;;
    3) emit_result failed process-outside-approved-release; exit 4 ;;
    5) emit_result failed process-impact-changed; exit 4 ;;
    4)
      empty_checks=0
      [ "$phase" = after-term ] || cycles=$((cycles + 1))
      [ "$cycles" -lt 6 ] || break
      phase=before-term
      sleep 1
      continue
      ;;
    *) emit_result failed process-identity-unknown; exit 4 ;;
  esac
  if [ "$snapshot_count" -eq 0 ]; then
    empty_checks=$((empty_checks + 1))
    if [ "$empty_checks" -ge 2 ]; then
      check_deadline
      phase=complete
      stopped=$targeted
      emit_result stopped force-completed
      exit 0
    fi
    phase=confirm-empty
  elif [ "$phase" = after-term ]; then
    empty_checks=0
    signal_force_snapshot KILL || { emit_result failed kill-failed; exit 4; }
    phase=after-kill
  else
    empty_checks=0
    [ "$cycles" -lt 6 ] || break
    cycles=$((cycles + 1))
    phase=before-term
    signal_force_snapshot TERM || { emit_result failed term-failed; exit 4; }
    phase=after-term
  fi
  check_deadline
  emit_metrics
  sleep 1 || { emit_result failed wait-failed; exit 4; }
done
emit_result failed force-stop-respawn-limit
exit 4
"#;

fn complete_preflight_script() -> String {
    format!(
        "{REMOTE_CODEX_PROCESS_PREFLIGHT_SCRIPT}{PROCESS_DISCOVERY_FUNCTIONS}{REMOTE_CODEX_PROCESS_PREFLIGHT_TAIL}"
    )
}

fn complete_termination_template(force: bool) -> String {
    let tail = if force {
        REMOTE_CODEX_PROCESS_FORCE_TERMINATION_TAIL
    } else {
        REMOTE_CODEX_PROCESS_TERMINATION_TAIL
    };
    format!("{REMOTE_CODEX_PROCESS_TERMINATION_TEMPLATE}{PROCESS_DISCOVERY_FUNCTIONS}{tail}")
}

fn remote_codex_process_preflight_script(budget_s: u64) -> String {
    process_script("None", false, budget_s, &complete_preflight_script())
}

fn process_script(rows: &str, force: bool, budget_s: u64, shell: &str) -> String {
    let escalation = if force { "signal.SIGKILL" } else { "None" };
    // Select a single engine before any signal. Never retry a failed Python
    // operation through the fallback, which could otherwise repeat a partial stop.
    format!(
        r#"set +x
codexhub_budget_s={budget_s}
if command -v python3 >/dev/null 2>&1; then
  exec python3 -I -B -u - 2>/dev/null <<'CODEXHUB_PROCESS_PY'
{PROCESS_SCANNER}
run({rows}, {budget_s}, {escalation})
CODEXHUB_PROCESS_PY
else
{shell}
fi
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[cfg(unix)]
    fn write_fake_process(
        proc_root: &std::path::Path,
        release_binary: &std::path::Path,
        pid: u32,
        start_time: &str,
    ) {
        use std::os::unix::fs::{symlink, MetadataExt};

        let process_dir = proc_root.join(pid.to_string());
        std::fs::create_dir_all(&process_dir).expect("fake process directory");
        let uid = std::fs::metadata(proc_root).expect("proc metadata").uid();
        std::fs::write(
            process_dir.join("status"),
            format!("Name:\tcodex\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .expect("fake status");
        // Linux stat field 22 is the start time; after removing pid/comm it is awk field 20.
        std::fs::write(
            process_dir.join("stat"),
            format!("{pid} (codex) S {} {start_time}\n", vec!["0"; 18].join(" ")),
        )
        .expect("fake stat");
        std::fs::write(process_dir.join("comm"), "codex\n").expect("fake comm");
        std::fs::write(process_dir.join("cmdline"), b"codex\0resume\0").expect("fake cmdline");
        symlink(release_binary, process_dir.join("exe")).expect("fake executable link");
    }

    fn assert_posix_shell_syntax(script: &str) -> bool {
        let mut child = match Command::new("sh").arg("-n").stdin(Stdio::piped()).spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(error) => panic!("could not start sh -n: {error}"),
        };
        child
            .stdin
            .as_mut()
            .expect("sh stdin")
            .write_all(script.as_bytes())
            .expect("write shell script");
        assert!(child.wait().expect("wait for sh -n").success());
        true
    }

    fn run_posix_shell(script: &str) -> Option<String> {
        // Match SSH's stdin transport. Large fixtures can exceed MSYS argument limits.
        let mut child = match Command::new("sh")
            .arg("-s")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => panic!("could not execute sh: {error}"),
        };
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .expect("send fixture");
        let output = child.wait_with_output().expect("wait for fixture");
        assert!(output.status.success(), "{output:?}");
        Some(String::from_utf8(output.stdout).expect("shell output"))
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn python_process_gate_offline_fixtures() {
        let suite = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../scripts/test-codex-processes.py");
        let output = Command::new("python3")
            .args(["-I", "-B"])
            .arg(suite)
            .output()
            .expect("run isolated Python process fixtures");
        assert!(output.status.success(), "{output:?}");
    }

    #[test]
    fn process_gate_timeout_precedes_partial_counters_and_reports_only_safe_metrics() {
        assert_eq!(scan_budget_s(120_000), 90);
        assert_eq!(scan_budget_s(30_000), 22);
        let mut output = ssh::SshCommandOutput {
            command: String::new(),
            stdout: "CODEXHUB_PROCESS_METRICS=python:before-term:0:0:0:0:1\nCODEXHUB_PROCESS_METRICS=python:after-term:2:2:2:0:750\n".into(),
            stderr: "private diagnostic".into(),
            exit_code: None,
            timed_out: true,
            duration_ms: 120_028,
        };
        let err = parse_remote_codex_process_termination(&output, true).unwrap_err();
        assert_eq!(err, SSH_SCAN_TIMEOUT);
        assert_eq!(preflight_failure_message(&output), SSH_SCAN_TIMEOUT);
        assert_eq!(with_scan_metrics(&output, &err),
            "SSH timed out during the process scan. Process scan [engine=python, stage=after-term, scans=2, matched=2, term=2, kill=0, elapsedMs=120028].");
        output.timed_out = false;
        output.exit_code = Some(4);
        output
            .stdout
            .push_str("CODEXHUB_PROCESS_TERMINATION_REASON=deadline-exceeded\n");
        let err = parse_remote_codex_process_termination(&output, true).unwrap_err();
        assert_eq!(err, REMOTE_SCAN_TIMEOUT);
        assert!(scan_timed_out(&with_scan_metrics(&output, &err)));
        output
            .stdout
            .push_str("CODEXHUB_PROCESS_METRICS=shell:private:2:2:1:0:1\n");
        assert_eq!(with_scan_metrics(&output, &err), REMOTE_SCAN_TIMEOUT);
    }

    #[test]
    fn process_gate_selects_one_engine_before_any_signal() {
        let preview = remote_codex_process_preflight_script(90);
        assert!(preview.contains("exec python3 -I -B -u -"));
        assert!(preview.contains("run(None, 90, None)"));
        assert!(!preview.contains("signal.SIGKILL"));
        let approved = RemoteCodexProcessIdentity {
            pid: 42,
            start_time: "1234".into(),
            release_path: "/home/a b/releases/1".into(),
            version: "1".into(),
            process_name: "a'b\"c".into(),
            process_kind: RemoteCodexProcessKind::CodexSession,
        };
        let script = remote_codex_process_termination_script(&[approved], true, 22);
        assert!(script.contains(r#"run([[42,"1234","/home/a b/releases/1","a'b\"c","codex-session"]], 22, signal.SIGKILL)"#));
        assert!(script.contains("codexhub_budget_s=22"));
        assert!(!script.contains("CODEXHUB_PROC_ROOT"));
        assert!(!script.contains("CODEXHUB_RELEASE_ROOT"));
        assert_posix_shell_syntax(&script);
    }

    #[test]
    fn shell_process_gate_simulates_six_scans_and_a_remote_deadline() {
        // Exercise the actual fallback on Windows Git sh and POSIX without real signals or procfs.
        let script = complete_termination_template(true)
            .replace("proc_root=/proc", "proc_root=\"$fixture/proc\"")
            .replace("</proc/uptime", "<\"$fixture/uptime\"")
            .replace("__APPROVED_ROWS__", r#"printf '42\t1234\t%s\tcodex\tcodex-session\n' "$release_root_real/1" >>"$approved_file""#)
            .replace("kill -TERM \"$pid\"", "fixture_term \"$pid\"")
            .replace("kill -KILL \"$pid\"", "exit 92")
            .replace("sleep 1", ":");
        assert!(!script.contains("kill -") && !script.contains("=/proc"));
        let harness = r#"set -u
fixture=$(mktemp -d) || exit 1
trap 'rm -rf "$fixture"' EXIT
fixture=$(readlink -f "$fixture") || exit 1
export HOME="$fixture" TMPDIR="$fixture"
fixture_release="$fixture/.codex/packages/standalone/releases/1"
d="$fixture/proc/42"
mkdir -p "$fixture_release/bin" "$d" "$fixture/proc/43" || exit 1
id() { printf '1000\n'; }
readlink() {
  if [ "$2" = "$d/exe" ]; then printf '%s/bin/codex\n' "$fixture_release"; else command readlink "$@"; fi
}
fixture_term() { [ "$1" = 42 ] && mv "$d" "$fixture/gone"; }
printf 'Uid: 1000 1000 1000 1000\n' >"$d/status"
printf 'Uid: 1001 1001 1001 1001\n' >"$fixture/proc/43/status"
printf '42 (a tricky ) name) S 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 1234\n' >"$d/stat"
printf 'codex\n' >"$d/comm"
printf 'codex\000resume\000' >"$d/cmdline"
printf '123.07 99.10\n' >"$fixture/uptime"
exercise() (
  codexhub_budget_s=$1
  __SHELL__
)
exercise 0 && exit 93
[ -d "$d" ] || exit 94
exercise 90
"#
        .replace("__SHELL__", &script);
        let Some(stdout) = run_posix_shell(&harness) else {
            return;
        };
        assert!(stdout.contains("CODEXHUB_PROCESS_TERMINATION_REASON=deadline-exceeded"));
        assert!(stdout.contains("CODEXHUB_PROCESS_METRICS=shell:complete:6:1:1:0:0"));
        assert!(stdout.contains("CODEXHUB_PROCESS_TERMINATION_STATUS=stopped"));
    }

    #[test]
    fn process_preflight_parser_returns_compact_safe_metadata() {
        let output = concat!(
            "CODEXHUB_PROCESS=42\t1234\t636f646578\tapp-server\t302e3134352e30\t2f686f6d652f752f2e636f6465782f7061636b616765732f7374616e64616c6f6e652f72656c65617365732f302e3134352e30\n",
            "CODEXHUB_PROCESS_PREFLIGHT_STATUS=ready\n",
            "CODEXHUB_PROCESS_PREFLIGHT_COUNT=1\n",
            "CODEXHUB_PROCESS_PREFLIGHT_REASON=scan-complete\n"
        );
        let parsed = parse_remote_codex_process_preflight(output).expect("process preflight");
        assert_eq!(parsed[0].pid, 42);
        assert_eq!(parsed[0].process_name, "codex");
        assert_eq!(parsed[0].process_kind, RemoteCodexProcessKind::AppServer);
        assert_eq!(parsed[0].version, "0.145.0");
    }

    #[test]
    fn approved_process_identity_rejects_delimiter_characters() {
        let process = RemoteCodexProcessIdentity {
            pid: 42,
            start_time: "1234".into(),
            process_name: "codex\tworker".into(),
            process_kind: RemoteCodexProcessKind::CodexSession,
            version: "0.145.0".into(),
            release_path: "/home/u/.codex/packages/standalone/releases/0.145.0".into(),
        };
        assert!(validate_approved_processes(&[process]).is_err());
    }

    #[test]
    fn termination_script_uses_only_identity_checked_sigterm() {
        let process = RemoteCodexProcessIdentity {
            pid: 42,
            start_time: "1234".into(),
            process_name: "codex-code-mode".into(),
            process_kind: RemoteCodexProcessKind::AppServer,
            version: "0.145.0".into(),
            release_path: "/home/u/.codex/packages/standalone/releases/0.145.0".into(),
        };
        let script = remote_codex_process_termination_script(&[process], false, 90);
        assert!(script.contains("kill -TERM \"$pid\""));
        assert!(script.contains("managed_start"));
        assert!(script.contains("managed_kind"));
        assert!(script.contains("process-impact-changed"));
        for forbidden in ["pkill", "killall", "SIGKILL", "kill -9", "kill -TERM -"] {
            assert!(!script.contains(forbidden), "unexpected {forbidden}");
        }
    }

    #[test]
    fn force_termination_is_explicit_bounded_and_identity_checked() {
        let process = RemoteCodexProcessIdentity {
            pid: 42,
            start_time: "1234".into(),
            process_name: "codex-code-mode".into(),
            process_kind: RemoteCodexProcessKind::AppServer,
            version: "0.145.0".into(),
            release_path: "/home/u/.codex/packages/standalone/releases/0.145.0".into(),
        };
        let script = remote_codex_process_termination_script(&[process], true, 90);
        for required in [
            "kill -TERM \"$pid\"",
            "kill -KILL \"$pid\"",
            "[ \"$cycles\" -lt 6 ]",
            "approved_release_contains \"$release\"",
            "[ \"$managed_start\" = \"$start\" ]",
            "[ \"$managed_kind\" = \"$kind\" ]",
            "process-outside-approved-release",
            "force-stop-respawn-limit",
        ] {
            assert!(script.contains(required), "missing {required}");
        }
        for forbidden in ["pkill", "killall", "kill -9", "kill -- -", "kill -KILL -"] {
            assert!(!script.contains(forbidden), "unexpected {forbidden}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn force_termination_fixture_escalates_and_requires_two_empty_scans() {
        let fixture_root = std::env::temp_dir().join(format!(
            "codexhub-force-stop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let proc_root = fixture_root.join("proc");
        let release_root = fixture_root.join("releases");
        let release_dir = release_root.join("0.145.0");
        let release_binary = release_dir.join("bin/codex");
        std::fs::create_dir_all(release_binary.parent().expect("release bin"))
            .expect("release fixture");
        std::fs::write(&release_binary, "fixture").expect("release binary");
        write_fake_process(&proc_root, &release_binary, 42, "1234");

        let process = RemoteCodexProcessIdentity {
            pid: 42,
            start_time: "1234".into(),
            process_name: "codex".into(),
            process_kind: RemoteCodexProcessKind::CodexSession,
            version: "0.145.0".into(),
            release_path: release_dir.to_string_lossy().into_owned(),
        };
        let script = shell_termination_script(&[process], true)
            .replace("proc_root=/proc", "proc_root=\"$CODEXHUB_PROC_ROOT\"")
            .replace("</proc/uptime", "<\"$TMPDIR/uptime\"")
            .replace(
                "release_root=\"$HOME/.codex/packages/standalone/releases\"",
                "release_root=\"$CODEXHUB_RELEASE_ROOT\"",
            )
            .replace(
                "kill -TERM \"$pid\" 2>/dev/null",
                "fixture_kill TERM \"$pid\"",
            )
            .replace(
                "kill -KILL \"$pid\" 2>/dev/null",
                "fixture_kill KILL \"$pid\"",
            )
            .replace("sleep 1", ":");
        std::fs::write(fixture_root.join("uptime"), "123.45 100.00\n").unwrap();
        assert!(!script.contains("kill -") && !script.contains("=/proc"));
        let script = format!(
            "fixture_kill() {{ [ \"$1\" = TERM ] || mv \"$CODEXHUB_PROC_ROOT/$2\" \"$CODEXHUB_PROC_ROOT/stopped-$2\"; }}\n{script}"
        );
        let output = Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("CODEXHUB_PROC_ROOT", &proc_root)
            .env("CODEXHUB_RELEASE_ROOT", &release_root)
            .env("TMPDIR", &fixture_root)
            .output()
            .expect("run force-stop fixture");
        let stdout = String::from_utf8(output.stdout).expect("fixture stdout");
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("CODEXHUB_PROCESS_TERMINATION_STATUS=stopped"));
        assert!(stdout.contains("CODEXHUB_PROCESS_TERMINATION_FORCED=1"));
        assert!(stdout.contains("CODEXHUB_PROCESS_TERMINATION_REASON=force-completed"));
        std::fs::remove_dir_all(&fixture_root).expect("remove fixture");
    }

    #[test]
    fn unknown_process_kind_cannot_be_approved_for_termination() {
        let process = RemoteCodexProcessIdentity {
            pid: 42,
            start_time: "1234".into(),
            process_name: "codex".into(),
            process_kind: RemoteCodexProcessKind::Unknown,
            version: "0.145.0".into(),
            release_path: "/home/u/.codex/packages/standalone/releases/0.145.0".into(),
        };
        assert!(validate_approved_processes(&[process]).is_err());
    }

    #[test]
    fn preflight_script_covers_executable_and_memory_mapping_identity() {
        let script = remote_codex_process_preflight_script(90);
        assert!(script.contains("$candidate_dir/exe"));
        assert!(script.contains("$match_dir/maps"));
        assert!(script.contains("CODEXHUB_PROCESS_PREFLIGHT_STATUS"));
    }

    #[test]
    fn process_kind_classification_matches_app_services_and_sessions() {
        let cases = [
            (
                "2f62696e2f636f646578006170702d7365727665720070726f787900",
                "app-server-proxy",
            ),
            (
                "2f62696e2f636f646578002d630066656174757265732e636f64655f6d6f64655f686f73743d74727565006170702d736572766572002d2d6c697374656e00756e69783a2f2f00",
                "app-server",
            ),
            ("2f62696e2f636f64657800726573756d6500", "codex-session"),
            ("", "unknown"),
        ];
        for (cmdline_hex, expected) in cases {
            let script = format!(
                "{PROCESS_DISCOVERY_FUNCTIONS}\nclassify_cmdline_hex '{cmdline_hex}'\nprintf '%s' \"$managed_kind\""
            );
            let Some(actual) = run_posix_shell(&script) else {
                return;
            };
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn process_gate_scripts_are_posix_shell_syntax() {
        let process = RemoteCodexProcessIdentity {
            pid: 42,
            start_time: "1234".into(),
            process_name: "codex-code-mode".into(),
            process_kind: RemoteCodexProcessKind::AppServerProxy,
            version: "0.145.0".into(),
            release_path: "/home/u/.codex/packages/standalone/releases/0.145.0".into(),
        };
        if !assert_posix_shell_syntax(&remote_codex_process_preflight_script(90)) {
            return;
        }
        assert!(assert_posix_shell_syntax(
            &remote_codex_process_termination_script(&[process.clone()], false, 90)
        ));
        assert!(assert_posix_shell_syntax(
            &remote_codex_process_termination_script(&[process], true, 90)
        ));
    }
}
