import { useEffect, useState } from "react";
import { createPortal } from "react-dom";
import type { ReactNode } from "react";
import { api, formatInvokeError } from "../api";
import { ActionButton, StatusBadge } from "../components/UI";
import type { ProxyAction, ProxyCleanupPreview, ProxyOptions, ProxyPreview, ProxyStatus } from "../models";
import { ModalFrame } from "../ui/ModalFrame";
import { usePersonalInfoMasking } from "../ui/PersonalInfoMasking";
import type { ProxyCopy } from "./copy";
import { localizeProxyError } from "./copy";
import type { ProxyTunnels } from "./useProxyTunnels";

export type TunnelRow = ProxyStatus & { alias: string; missing: boolean };
export type ProxyRequest = { action: Exclude<ProxyAction, "detach"> | "check"; hosts: TunnelRow[]; preferencesOnly?: boolean; separate?: boolean };
type CheckResult = { result: ProxyPreview; blocked: boolean } | { error: string; blocked: true };

export function Switch({ label, on, disabled, onToggle }: {
  label: string;
  on: boolean;
  disabled?: boolean;
  onToggle: () => void;
}) {
  return (
    <button
      className="pillToggle" type="button" role="switch"
      data-enabled={on} aria-checked={on} aria-label={label} disabled={disabled} onClick={onToggle}
    >
      <span className="pillToggleThumb" aria-hidden="true" />
    </button>
  );
}

function Dialog({ title, close, busy, children, onClose }: {
  title: string;
  close: string;
  busy?: boolean;
  children: ReactNode;
  onClose: () => void;
}) {
  return createPortal(
    <div className="modalBackdrop proxyBackdrop" role="presentation">
      <ModalFrame className="sshHostModal proxyDialog" titleId="proxy-dialog-title">
        <div className="modalHeader taskLogModalHeader">
          <h2 id="proxy-dialog-title">{title}</h2>
          <button className="modalCloseButton" disabled={busy} type="button" onClick={onClose} aria-label={close}>
            <span aria-hidden="true">×</span>
          </button>
        </div>
        {children}
      </ModalFrame>
    </div>,
    document.body
  );
}

export function ProxyOptionsDialog({ host, draft, copy, launchAtLogin, direct, onClose, onSubmit }: {
  host: TunnelRow;
  draft: ProxyOptions;
  copy: ProxyCopy;
  launchAtLogin: boolean;
  direct: boolean;
  onClose: () => void;
  onSubmit: (request: ProxyRequest) => void;
}) {
  const [auto, setAuto] = useState(!host.adopted && draft.remotePort === null);
  const [port, setPort] = useState(String((host.adopted ? host.remotePort : draft.remotePort) ?? host.remotePort ?? ""));
  const [autoReconnect, setReconnect] = useState(draft.autoReconnect);
  const [autoRecover, setRecover] = useState(draft.autoRecover);
  const [restoreOnStartup, setRestore] = useState(draft.restoreOnStartup);
  const remotePort = auto ? null : Number(port);
  const invalid = !auto && (!/^\d{1,5}$/.test(port) || Number(port) < 1024 || Number(port) > 65535);
  const options: ProxyOptions = { remotePort, autoReconnect, autoRecover, restoreOnStartup };
  const changed = host.options.remotePort !== remotePort || host.options.autoReconnect !== autoReconnect ||
    host.options.restoreOnStartup !== restoreOnStartup || host.options.autoRecover !== autoRecover;
  const submit = (action: "save" | "start") => onSubmit({
    action, hosts: [{ ...host, options }],
    preferencesOnly: action === "save" && options.remotePort === host.options.remotePort
  });
  return (
    <Dialog title={host.alias + " · " + copy.settings} close={copy.close} onClose={onClose}>
      <div className="proxyOption">
        <strong>{copy.remote}</strong>
        <div className="segmentedControl" data-options="2" role="group" aria-label={copy.remote}>
          <button type="button" disabled={host.adopted} data-active={auto} aria-pressed={auto} onClick={() => setAuto(true)}>{copy.auto}</button>
          <button type="button" disabled={host.adopted} data-active={!auto} aria-pressed={!auto} onClick={() => setAuto(false)}>{copy.manual}</button>
        </div>
      </div>
      {auto ? <p>{copy.autoHint}</p> : (
        <label className="fieldGroup">
          <span>{copy.remote}</span>
          <input type="text" disabled={host.adopted} inputMode="numeric" autoComplete="off" placeholder="1024–65535" value={port}
            aria-invalid={invalid} onChange={(event) => setPort(event.target.value.trim())} />
        </label>
      )}
      {invalid && <p className="proxyIssue" role="alert">{copy.invalidPort}</p>}
      {host.adopted && <p>{copy.adopted} · {copy.compatibility}</p>}
      <div className="proxyOption">
        <strong>{copy.autoReconnect}</strong>
        <Switch label={copy.autoReconnect} on={autoReconnect} onToggle={() => setReconnect(!autoReconnect)} />
      </div>
      {!host.adopted && <>
        <div className="proxyOption">
          <strong>{copy.autoRecover}</strong>
          <Switch label={copy.autoRecover} on={autoRecover} onToggle={() => setRecover(!autoRecover)} />
        </div>
        <p>{copy.recoveryHint}</p>
      </>}
      <div className="proxyOption">
        <strong>{copy.restore}</strong>
        <Switch label={copy.restore} on={restoreOnStartup} onToggle={() => setRestore(!restoreOnStartup)} />
      </div>
      {restoreOnStartup && !launchAtLogin && <p>{copy.noAutostart}</p>}
      <div className="modalActions">
        {!host.adopted && <ActionButton disabled={invalid} onClick={() => onSubmit({ action: "check", hosts: [{ ...host, options }] })}>
          {copy.actions.check}
        </ActionButton>}
        <ActionButton disabled={invalid || !changed} variant={host.enabled ? "primary" : "secondary"} onClick={() => submit("save")}>
          {copy.actions.save}
        </ActionButton>
        {!host.enabled && <ActionButton variant="primary" disabled={invalid || direct} onClick={() => submit("start")}>{copy.actions.start}</ActionButton>}
      </div>
    </Dialog>
  );
}

// Detaching only releases this host. Never run a launcher check or start a replacement here.
export function DetachProxyDialog({ host, copy, tunnels, onClose, onDone }: {
  host: TunnelRow;
  copy: ProxyCopy;
  tunnels: ProxyTunnels;
  onClose: () => void;
  onDone: () => void;
}) {
  const personal = usePersonalInfoMasking();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const current = tunnels.statuses?.find((row) => row.hostId === host.hostId);
  const changed = !current?.adopted || current.phase !== host.phase ||
    (current.remotePort ?? current.options.remotePort) !== (host.remotePort ?? host.options.remotePort);
  const disabled = changed || tunnels.discovering || !!tunnels.error;
  async function detach() {
    if (busy || disabled || !current) return;
    setBusy(true);
    setError(null);
    try {
      await tunnels.apply(host.hostId, "detach", current.options);
      onDone();
    } catch (reason) {
      setError(formatInvokeError(reason));
      setBusy(false);
    }
  }
  return (
    <Dialog title={copy.detach + " · " + host.alias} close={copy.close} busy={busy} onClose={onClose}>
      <strong>{copy.remote} · {host.remotePort ?? host.options.remotePort} · {copy.phases[host.phase]}</strong>
      <p className="proxyWarning">{copy.detachHint}</p>
      <p>{copy.detachNext}</p>
      {changed && !busy && <p role="alert" className="proxyIssue">{copy.detachChanged}</p>}
      {!changed && (error || tunnels.error) && (
        <p role="alert" className="proxyIssue">{personal.maskText(localizeProxyError(copy, error ?? tunnels.error ?? ""))}</p>
      )}
      <div className="modalActions">
        <ActionButton disabled={busy} onClick={onClose}>{copy.close}</ActionButton>
        <ActionButton variant="danger" loading={busy} disabled={disabled} onClick={() => void detach()}>
          {error ? copy.retry : copy.confirm + " · " + copy.detach}
        </ActionButton>
      </div>
    </Dialog>
  );
}

export function cleanupCandidate(host: TunnelRow) {
  return host.enabled && !host.adopted && !host.missing && host.cleanupCandidate === true &&
    (host.phase === "retrying" || host.phase === "error");
}

export function CleanupProxyDialog({ host, current, copy, tunnels, disabled, onClose, onDone }: {
  host: TunnelRow;
  current?: TunnelRow;
  copy: ProxyCopy;
  tunnels: ProxyTunnels;
  disabled: boolean;
  onClose: () => void;
  onDone: () => void;
}) {
  const personal = usePersonalInfoMasking();
  const [preview, setPreview] = useState<(ProxyCleanupPreview & { expiresAt: number }) | null>(null);
  const [attempt, setAttempt] = useState(0);
  const [error, setError] = useState<string | null>(null);
  const [invalidated, setInvalidated] = useState(false);
  const [expired, setExpired] = useState(false);
  const [busy, setBusy] = useState(false);
  const port = host.remotePort ?? host.options.remotePort;
  // A background retry briefly switches the same tunnel to Starting. Keep its preview, but block submission.
  const retrying = current?.phase === "starting";
  const changed = invalidated || !current || current.missing || current.adopted || !current.enabled ||
    current.restartId !== host.restartId || current.alias !== host.alias ||
    (current.remotePort ?? current.options.remotePort) !== port || (!retrying && !cleanupCandidate(current));

  useEffect(() => {
    if (changed) {
      setInvalidated(true);
      return;
    }
    let active = true;
    let expiry: number | undefined;
    // A cancelled inspection never queues a cleanup. Refresh discards the previous approval.
    const timer = window.setTimeout(() => {
      void api.previewProxyCleanup(host.hostId).then((result) => {
        if (!active) return;
        if (result.remotePort !== port || !result.confirmationId) {
          setError(copy.cleanupChanged);
          return;
        }
        const ttl = result.expiresInSecs * 1000;
        setPreview({ ...result, expiresAt: Date.now() + ttl });
        expiry = window.setTimeout(() => setExpired(true), ttl);
      }).catch((reason: unknown) => {
        if (active) setError(formatInvokeError(reason));
      });
    }, 0);
    return () => { active = false; window.clearTimeout(timer); window.clearTimeout(expiry); };
  }, [attempt, changed, host.hostId, port, copy.cleanupChanged]);

  const checking = !preview && !error;
  const locked = disabled || changed || retrying || busy;
  async function confirm() {
    if (locked || expired || !preview || error) return;
    if (Date.now() >= preview.expiresAt) {
      setExpired(true);
      return;
    }
    setBusy(true);
    try {
      await tunnels.forceReconnect(host.hostId, preview.confirmationId);
      onDone();
    } catch (reason) {
      setPreview(null);
      setError(formatInvokeError(reason));
      setBusy(false);
    }
  }

  return (
    <Dialog title={copy.cleanup + " · " + host.alias} close={copy.close} busy={busy} onClose={onClose}>
      {changed && !busy ? <p role="alert" className="proxyIssue">{copy.cleanupChanged}</p> : <>
        {checking && <p role="status">{copy.cleanupCheck}</p>}
        {preview && <>
          <p>{copy.cleanupEvidence}</p>
          <dl className="proxyCleanupFacts">
            <div><dt>{copy.remote}</dt><dd>{preview.remotePort}</dd></div>
            <div><dt>{copy.cleanupPid}</dt><dd>{preview.sshPid}</dd></div>
            <div><dt>{copy.cleanupClients}</dt><dd>{preview.connections}</dd></div>
            <div><dt>{copy.cleanupPulse}</dt><dd>{copy.secondsAgo(preview.heartbeatSeconds)}</dd></div>
          </dl>
          <p className="proxyWarning" id="proxy-cleanup-risk">{copy.cleanupRisk}</p>
          <p>{copy.reload}</p>
          {expired && !busy && <p role="alert" className="proxyIssue">{copy.cleanupExpired}</p>}
        </>}
        {retrying && !busy && <p role="status">{copy.cleanupRetrying}</p>}
        {(error || tunnels.error) && <p className="proxyIssue" role="alert">
          {personal.maskText(localizeProxyError(copy, error ?? tunnels.error ?? ""))}
        </p>}
      </>}
      <div className="modalActions">
        <ActionButton disabled={busy} onClick={onClose}>{copy.cancel}</ActionButton>
        {!changed && <ActionButton disabled={locked || checking} onClick={() => {
          setPreview(null);
          setError(null);
          setExpired(false);
          setAttempt(n => n + 1);
        }}>{copy.cleanupRefresh}</ActionButton>}
        <ActionButton variant="danger" loading={busy} disabled={locked || !preview || expired || !!error}
          aria-describedby={preview && !changed ? "proxy-cleanup-risk" : undefined} onClick={() => void confirm()}>
          {copy.confirm + " · " + copy.cleanup}
        </ActionButton>
      </div>
    </Dialog>
  );
}

function portUsable(host: TunnelRow, result: ProxyPreview) {
  if (result.portAvailable) return true;
  if (result.remotePort !== (host.options.remotePort ?? host.remotePort)) return false;
  return (result.portOwner === "active" && host.phase === "running") ||
    (result.portOwner === "recoverable" && host.options.autoRecover);
}

async function preflight(host: TunnelRow): Promise<CheckResult> {
  try {
    const result = await api.previewProxyTunnel(host.hostId, host.options.remotePort);
    const fixedPortBusy = host.options.remotePort !== null && !portUsable(host, result);
    return { result, blocked: !result.launcherReady || !result.localPort || fixedPortBusy };
  } catch (error) {
    return { error: formatInvokeError(error), blocked: true };
  }
}

// Run bounded read-only checks. Neither a failed nor a cancelled preview starts a tunnel.
function usePreflight(request: ProxyRequest) {
  const [checks, setChecks] = useState(new Map<string, CheckResult>());
  const [attempt, setAttempt] = useState(0);
  // Adopted forwards keep their original endpoint. Launcher checks apply only to managed proxy injection.
  const checkCount = request.hosts.filter((host) => !host.adopted).length;
  const check = request.action === "check" || request.action === "start" || request.action === "restart" ||
    (request.action === "save" && !request.preferencesOnly && request.hosts.some((host) => host.enabled && host.phase !== "paused"));
  useEffect(() => {
    if (!check || !checkCount) return;
    let active = true;
    const pending = request.hosts.filter((host) => !host.adopted);
    async function next() {
      while (active) {
        const host = pending.shift();
        if (!host) return;
        const status = await preflight(host);
        if (active) setChecks((old) => new Map(old).set(host.hostId, status));
      }
    }
    // StrictMode's first mount can be cancelled before it reaches the SSH command.
    const timer = window.setTimeout(() => {
      for (let i = 0; i < Math.min(checkCount, 3); i++) void next();
    }, 0);
    return () => { active = false; window.clearTimeout(timer); };
  }, [check, checkCount, request, attempt]);
  return {
    checks, checkCount, waiting: check && checks.size !== checkCount,
    retry: () => { setChecks(new Map()); setAttempt((n) => n + 1); }
  };
}

function Diagnostic({ host, copy, result }: { host: TunnelRow; copy: ProxyCopy; result: ProxyPreview }) {
  const available = portUsable(host, result);
  const label = result.portAvailable ? copy.available : result.portOwner === "active" ? copy.activePort :
    result.portOwner === "recoverable" && available ? copy.recoverable :
      result.portOwner === "protected" ? copy.protectedPort : copy.occupied;
  return (
    <>
      <div className="proxyCheckInfo">
        <span>SSH · {result.latencyMs} ms</span>
        <span className={result.localPort ? "" : "proxyIssue"}>{result.localPort ? copy.local + " · " + result.localPort : copy.none}</span>
        <span className={available ? "" : "proxyIssue"}>
          {host.options.remotePort === null && result.portAvailable ? copy.candidate : copy.remote} · {result.remotePort} · {label}
        </span>
        <span className={result.launcherReady ? "" : "proxyIssue"}>
          {result.launcherReady ? copy.launcher + " · " + copy.ready : copy.launcherMissing}
        </span>
      </div>
      {!available && host.options.remotePort === null && <p>{copy.autoHint}</p>}
      {result.legacy && <p className={result.legacyListening === false ? "" : "proxyWarning"}>
        {result.legacyListening === undefined ? copy.legacy : result.legacyListening ? copy.legacyListening : copy.legacyStopped}
      </p>}
    </>
  );
}

export function ProxyConfirmDialog({ request, copy, tunnels, onClose, onDone, onBlockedRestart }: {
  request: ProxyRequest;
  copy: ProxyCopy;
  tunnels: ProxyTunnels;
  onClose: () => void;
  onDone: (accepted: number, skipped: string[], restart?: ProxyStatus) => void;
  onBlockedRestart: (host: TunnelRow) => void;
}) {
  const personal = usePersonalInfoMasking();
  const { action, hosts } = request;
  const { checks, checkCount, waiting, retry } = usePreflight(request);
  const [busy, setBusy] = useState(false);
  const [issues, setIssues] = useState(new Map<string, string>());
  const [accepted, setAccepted] = useState(0);
  const pending = hosts.filter((host) => !checks.get(host.hostId)?.blocked && (!issues.size || issues.has(host.hostId)));
  const readonly = action === "check";
  const blocked = Array.from(checks.values()).some((item) => item.blocked);
  const adopted = hosts.some((host) => host.adopted);
  const reload = checkCount > 0 && !request.preferencesOnly && action !== "pause" && action !== "check" &&
    (action !== "save" || hosts.some((host) => host.enabled && host.phase !== "paused"));
  const label = request.separate ? copy.separate : copy.actions[action];

  // A fixed port may block a manual retry before a restart job can be queued.
  useEffect(() => {
    if (action !== "restart" || hosts.length !== 1 || !cleanupCandidate(hosts[0])) return;
    const host = hosts[0];
    const check = checks.get(host.hostId);
    if (!check?.blocked || !("result" in check)) return;
    const result = check.result;
    if (result.launcherReady && result.localPort && !result.portAvailable &&
        result.remotePort === (host.remotePort ?? host.options.remotePort) &&
        (result.portOwner === "recoverable" || result.portOwner === "protected")) onBlockedRestart(host);
  }, [action, hosts, checks, onBlockedRestart]);

  async function confirm() {
    if (busy || waiting || action === "check" || !pending.length) return;
    setBusy(true);
    const failures = new Map<string, string>();
    let restart: ProxyStatus | undefined;
    // Each host is queued separately. Retry only the hosts rejected by the backend.
    for (const host of pending) {
      try {
        const status = await tunnels.apply(host.hostId, action, host.options);
        if (action === "restart" && hosts.length === 1 && !host.adopted) restart = status;
      } catch (error) {
        failures.set(host.hostId, formatInvokeError(error));
      }
    }
    const total = accepted + pending.length - failures.size;
    setBusy(false);
    setAccepted(total);
    setIssues(failures);
    if (!failures.size) onDone(total, hosts.filter((host) => checks.get(host.hostId)?.blocked).map((host) => host.hostId), restart);
  }

  return (
    <Dialog title={(readonly ? copy.diagnosing : label) + " · " + hosts.length}
      busy={busy} close={copy.close} onClose={onClose}>
      {reload && <p>{copy.reload}</p>}
      {request.separate && <p className="proxyWarning">{copy.separateHint}</p>}
      {action === "pause" && <p>{adopted ? copy.pauseAdopted : copy.pauseHint}</p>}
      {action === "stop" && adopted && <p>{copy.stopAdopted}</p>}
      {action === "stop" && checkCount > 0 && <p>{copy.restoreHint}</p>}
      {reload && action !== "stop" && <p>{copy.privacy}</p>}
      {waiting && <p role="status">{copy.checkingHosts} {checks.size} / {checkCount}</p>}
      {blocked && <p role="alert" className="proxyIssue">{copy.trouble}</p>}
      <div className="proxyPreviewRows">
        {hosts.map((host) => {
          const diagnostic = checks.get(host.hostId);
          const issue = issues.get(host.hostId);
          const saved = accepted > 0 && !issue && !diagnostic?.blocked;
          return (
            <div className="proxyPreviewRow" key={host.hostId}>
              <strong>{host.alias}</strong>
              {host.adopted && <p>{copy.adopted} {host.remotePort ?? host.options.remotePort} · {copy.compatibility}</p>}
              {action !== "check" && action !== "stop" && action !== "pause" && (
                <div className="proxyCheckInfo">
                  <span>{copy.remote} · {host.options.remotePort ?? copy.auto}</span>
                  <span>{copy.autoReconnect} · {host.options.autoReconnect ? "✓" : "—"}</span>
                  {!host.adopted && <span>{copy.autoRecover} · {host.options.autoRecover ? "✓" : "—"}</span>}
                  <span>{copy.restore} · {host.options.restoreOnStartup ? "✓" : "—"}</span>
                </div>
              )}
              {diagnostic && ("result" in diagnostic
                ? <Diagnostic result={diagnostic.result} host={host} copy={copy} />
                : <p className="proxyIssue">{personal.maskText(localizeProxyError(copy, diagnostic.error))}</p>)}
              {!diagnostic && host.legacy && !host.adopted && !request.separate && <p className="proxyWarning">{copy.legacy}</p>}
              {issue && <p role="alert" className="proxyIssue">{personal.maskText(localizeProxyError(copy, issue))}</p>}
              {saved && <StatusBadge tone="success">{copy.done(1)}</StatusBadge>}
            </div>
          );
        })}
      </div>
      <div className="modalActions">
        {!readonly && !waiting && <small>{copy.summary(pending.length)}</small>}
        <ActionButton disabled={busy} onClick={onClose}>{copy.close}</ActionButton>
        {blocked && !waiting && !accepted && <ActionButton disabled={busy} onClick={retry}>{copy.retry}</ActionButton>}
        {!readonly && (
          <ActionButton variant="primary" loading={busy} disabled={waiting || !pending.length} onClick={() => void confirm()}>
            {issues.size ? copy.retry : copy.confirm + " · " + label}
          </ActionButton>
        )}
      </div>
    </Dialog>
  );
}
