import { useEffect, useRef, useState } from "react";
import { api, apiMode, formatInvokeError } from "../api";
import type { UICopy } from "../App";
import { ActionButton, SearchBox, StatusBadge } from "../components/UI";
import { ActionIcon } from "../components/UI/ActionIcon";
import type { Host, ProxyOptions, ProxyStatus } from "../models";
import type { AppSettings, CloseButtonBehavior, NetworkProxyMode } from "../settings";
import { usePersonalInfoMasking } from "../ui/PersonalInfoMasking";
import type { ProxyCopy } from "./copy";
import { localizeProxyError } from "./copy";
import { cleanupCandidate, CleanupProxyDialog, DetachProxyDialog, ProxyConfirmDialog, ProxyOptionsDialog, Switch } from "./ProxyDialog";
import type { ProxyRequest, TunnelRow } from "./ProxyDialog";
import type { ProxyTunnels } from "./useProxyTunnels";
import "./proxy.css";

export type ProxyPageProps = {
  copy: UICopy;
  hosts: Pick<Host, "hostAlias" | "id">[];
  focusHostId: string | null;
  tunnels: ProxyTunnels;
  settings: AppSettings;
  settingsSaving: boolean;
  onSaveSettings: (next: AppSettings) => Promise<boolean>;
  onManualProxy: () => void;
  onHosts: () => void;
};

// Common line weight keeps the row controls legible at desktop toolbar size.
function Glyph({ name }: { name: "network" | "help" | "chevron" | "settings" | "pause" | "play" | "search" | "up" | "down" }) {
  const paths = {
    network: "M3 4h18v11H3z M12 15v5 M7 20h10 M8 10h2l2-3 2 5 1-2h1",
    help: "M22 12a10 10 0 1 1-20 0 10 10 0 0 1 20 0 M9 9a3 3 0 1 1 4 2.83c-.8.3-1 .8-1 1.67 M12 17h.01",
    chevron: "m9 6 6 6-6 6",
    settings: "M3 7h3m4 0h11M3 17h11m4 0h3 M10 7a2 2 0 1 1-4 0 2 2 0 1 1 4 0 M18 17a2 2 0 1 1-4 0 2 2 0 1 1 4 0",
    pause: "M8 5v14 M16 5v14",
    play: "M6 4v16l13-8z",
    search: "M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0 M15 15l6 6",
    up: "M12 20V4m-6 6 6-6 6 6",
    down: "M12 4v16m-6-6 6 6 6-6"
  };
  return <svg className="proxyGlyph" viewBox="0 0 24 24" aria-hidden="true"><path d={paths[name]} /></svg>;
}

function LocalProxy({ copy, settings, settingsSaving, onSaveSettings, onManualProxy }: Pick<ProxyPageProps,
  "copy" | "settings" | "settingsSaving" | "onSaveSettings" | "onManualProxy">) {
  const t = copy.proxy;
  const personal = usePersonalInfoMasking();
  const [detected, setDetected] = useState<number | null>(null);
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const direct = settings.networkProxyMode === "direct";
  const mock = apiMode === "mock";

  useEffect(() => {
    let active = true;
    setFailure(null);
    setDetected(null);
    setBusy(!direct && !mock);
    if (direct || mock) return;
    const timer = window.setTimeout(() => {
      void api.detectTunnelProxy().then((port) => {
        if (active) setDetected(port);
      }).catch((error: unknown) => {
        if (active) setFailure(formatInvokeError(error));
      }).finally(() => { if (active) setBusy(false); });
    }, 0);
    return () => { active = false; window.clearTimeout(timer); };
  }, [direct, mock, attempt, settings.networkProxyMode, settings.networkProxyUrl]);

  const warning = failure ? personal.maskText(localizeProxyError(t, failure))
    : direct ? t.direct : !busy && !detected && !mock ? t.none : null;
  return (
    <section className="panel proxyLocal" aria-label={t.local}>
      <div className="proxyLocalSettings">
        <div className="proxyEndpoint">
          <span className="proxyLocalIcon"><Glyph name="network" /></span>
          <div>
            <h2>{t.local}</h2>
            <span className="proxyEndpointValue" role="status" data-ready={!!detected}>
              {detected ? personal.maskText("127.0.0.1:" + detected) : busy ? t.checking : copy.settings.networkProxyOptions[settings.networkProxyMode]}
            </span>
          </div>
          <ActionButton className="proxyIconButton" variant="ghost" size="sm" icon={<ActionIcon name="scan" />}
            title={t.check} aria-label={busy ? t.checking : t.check} loading={busy}
            disabled={mock || direct || settingsSaving} onClick={() => setAttempt((n) => n + 1)} />
        </div>
        <div className="segmentedControl" role="group" aria-label={copy.settings.networkProxy} title={t.localHint}>
          {(["auto", "direct", "manual"] as NetworkProxyMode[]).map((mode) => (
            <button key={mode} type="button" disabled={settingsSaving}
              data-active={settings.networkProxyMode === mode} aria-pressed={settings.networkProxyMode === mode}
              onClick={() => mode === "manual" ? onManualProxy() : void onSaveSettings({ ...settings, networkProxyMode: mode })}>
              {copy.settings.networkProxyOptions[mode]}
            </button>
          ))}
        </div>
        <div className="proxyStartup">
          <span>{copy.settings.launchAtLogin}</span>
          <Switch label={copy.settings.launchAtLogin} disabled={settingsSaving || mock} on={settings.launchAtLogin}
            onToggle={() => void onSaveSettings({ ...settings, launchAtLogin: !settings.launchAtLogin })} />
        </div>
        <label className="proxyClose" title={t.exitHint}>
          <span>{t.onClose}</span>
          <select aria-label={copy.settings.closeButtonBehavior} value={settings.closeButtonBehavior} disabled={settingsSaving}
            onChange={(event) => void onSaveSettings({ ...settings, closeButtonBehavior: event.target.value as CloseButtonBehavior })}>
            {(["ask", "exit", "minimize-to-tray"] as const).map((choice) => (
              <option key={choice} value={choice}>{copy.settings.closeButtonOptions[choice]}</option>
            ))}
          </select>
          <Glyph name="chevron" />
        </label>
      </div>
      {warning && <p role="alert" className="proxyWarning">{warning}</p>}
      {mock && <p role="status">{t.mock}</p>}
    </section>
  );
}
function inactive(hostId: string): ProxyStatus {
  return {
    hostId, options: { remotePort: null, autoReconnect: true, autoRecover: true, restoreOnStartup: true }, enabled: false,
    phase: "off", localPort: null, remotePort: null, latencyMs: null, bytesUp: 0, bytesDown: 0,
    connections: 0, retries: 0, retryInSecs: null, message: null, legacy: false, needsReconnect: false
  };
}

function bytes(n: number) {
  const units = ["B", "KiB", "MiB", "GiB", "TiB"];
  const i = Math.min(units.length - 1, Math.floor(Math.log(Math.max(1, n)) / Math.log(1024)));
  return (n / 1024 ** i).toFixed(i ? 1 : 0) + " " + units[i];
}

const phaseTone = {
  running: "success", retrying: "warning", starting: "info", stopping: "info",
  off: "neutral", paused: "warning", error: "danger"
} as const;

function changing(host: TunnelRow) {
  return host.phase === "starting" || host.phase === "stopping";
}

function notAdopted(host: ProxyStatus) {
  return !host.adopted && !host.enabled && host.phase === "error";
}

function HostRow({ row, copy: t, selected, disabled, direct, onSelect, onAction, onEdit, onDetach, onCleanup }: {
  row: TunnelRow;
  copy: ProxyCopy;
  selected: boolean;
  disabled: boolean;
  direct: boolean;
  onSelect: () => void;
  onAction: (action: ProxyRequest["action"]) => void;
  onEdit: () => void;
  onDetach: () => void;
  onCleanup: () => void;
}) {
  const personal = usePersonalInfoMasking();
  const locked = changing(row) || disabled;
  const paused = row.phase === "paused";
  const retry = row.phase === "error" || row.phase === "retrying";
  const unclaimed = notAdopted(row);
  const unavailable = row.missing || direct;
  const name = row.alias;
  const [expanded, setExpanded] = useState(false);
  const remote = row.remotePort ?? row.options.remotePort;
  const unknown = row.adopted || unclaimed;
  const idle = row.phase === "off" && !row.connections && !row.bytesUp && !row.bytesDown;
  const route = row.localPort !== null ? (remote ?? "—") + " → " + row.localPort : String(remote ?? (unclaimed ? "—" : t.auto));
  const resume = paused ? t.resume : retry ? t.retry : t.actions.restart;
  const canInspect = cleanupCandidate(row);
  return (
    <article className="proxyHost" aria-label={name} data-selected={selected} data-phase={row.phase}>
      <div className="proxyRow">
        <div className="proxyIdentity">
          <input type="checkbox" aria-label={t.select + " " + name} checked={selected}
            disabled={locked} onChange={onSelect} />
          <button type="button" title={name + " · " + t.details} aria-label={t.details + " " + name}
            aria-expanded={expanded} onClick={() => setExpanded((value) => !value)}>
            <Glyph name="chevron" /><strong>{name}</strong>
          </button>
        </div>
        <div className="proxyToggle">
          <Switch label={t.toggle + " " + name} on={row.enabled} disabled={locked || unclaimed || (!row.enabled && unavailable)}
            onToggle={() => onAction(row.enabled ? "stop" : "start")} />
        </div>
        <div className="proxyPhase">
          <StatusBadge dot size="sm" tone={phaseTone[row.phase]}>{unclaimed ? t.notAdopted : t.phases[row.phase]}</StatusBadge>
          {row.phase === "running" && row.latencyMs !== null && <span title={t.latency}>{row.latencyMs} ms</span>}
        </div>
        <span className="proxyRoute" data-auto={remote === null} title={t.route}>{route}</span>
        {unknown ? <span className="proxyUnavailable">{t.trafficUnknown}</span> : (
          <>
            <span className="proxyAmount proxyUp" data-idle={idle} title={t.upload}>
              <Glyph name="up" />{idle ? "—" : bytes(row.bytesUp)}
            </span>
            <span className="proxyAmount proxyDown" data-idle={idle} title={t.download}>
              <Glyph name="down" />{idle ? "—" : bytes(row.bytesDown)}
            </span>
          </>
        )}
        <div className="proxyRowButtons">
          {row.enabled && !paused && <ActionButton className="proxyIconButton" variant="ghost" size="sm"
            icon={<Glyph name="pause" />} title={t.actions.pause} aria-label={t.actions.pause}
            disabled={locked} onClick={() => onAction("pause")} />}
          {!unclaimed && (paused || retry || row.phase === "running") && (
            <ActionButton className="proxyIconButton" variant="ghost" size="sm" title={resume} aria-label={resume}
              icon={paused ? <Glyph name="play" /> : <ActionIcon name="refresh" />}
              disabled={locked || unavailable} onClick={() => onAction(paused ? "start" : "restart")} />
          )}
          {!row.adopted && !unclaimed && <ActionButton className="proxyIconButton" variant="ghost" size="sm"
            title={t.actions.check} aria-label={t.actions.check} icon={<ActionIcon name="test" />}
            disabled={locked || row.missing} onClick={() => onAction("check")} />}
          {unclaimed
            ? <ActionButton size="sm" disabled={locked || unavailable} onClick={() => onAction("start")}>{t.separate}</ActionButton>
            : <ActionButton className="proxyIconButton" variant="ghost" size="sm" title={t.settings} aria-label={t.settings}
                icon={<Glyph name="settings" />} disabled={locked || row.missing} onClick={onEdit} />}
        </div>
      </div>
      {expanded && (
        <dl className="proxyDetails">
          <div><dt>{t.connections}</dt><dd>{unknown ? t.trafficUnknown : row.connections}</dd></div>
          {row.phase !== "running" && row.latencyMs !== null && <div><dt>{t.latency}</dt><dd>{row.latencyMs} ms</dd></div>}
          <div><dt>{t.autoReconnect}</dt><dd>{row.options.autoReconnect ? t.yes : t.no}</dd></div>
          {!row.adopted && <div><dt>{t.autoRecover}</dt><dd>{row.options.autoRecover ? t.yes : t.no}</dd></div>}
          <div><dt>{t.restore}</dt><dd>{row.options.restoreOnStartup ? t.yes : t.no}</dd></div>
        </dl>
      )}
      {row.missing && <p className="proxyWarning">{t.missing}</p>}
      {paused && <p>{t.paused}</p>}
      {row.phase === "running" && row.options.autoRecover && row.recoveryAvailable === false &&
        <p className="proxyWarning">{t.guardUnavailable}</p>}
      {row.needsReconnect && <p className="proxyWarning">{t.reconnect}</p>}
      {row.adopted && (
        <div className="proxyGroup proxyHostNotice">
          <p className="proxyWarning"><strong>{t.adopted}</strong> · {t.compatibility}</p>
          <ActionButton size="sm" disabled={locked} onClick={onDetach}>{t.detach}</ActionButton>
        </div>
      )}
      {unclaimed && <p className="proxyWarning">{t.failedAdoption}</p>}
      {row.legacy && !row.adopted && !unclaimed && <p className="proxyWarning">{t.legacy}</p>}
      {row.retryInSecs !== null && <p>{t.retryIn(row.retries, row.retryInSecs)}</p>}
      {(canInspect || (row.message && !row.needsReconnect)) && (
        <div className="proxyGroup proxyHostNotice">
          {row.message && <p className={retry ? "proxyIssue" : ""}>{personal.maskText(localizeProxyError(t, formatInvokeError(row.message)))}</p>}
          {canInspect && <ActionButton size="sm" disabled={locked || unavailable} onClick={onCleanup}>{t.cleanup}</ActionButton>}
        </div>
      )}
    </article>
  );
}

export default function ProxyPage(props: ProxyPageProps) {
  const { copy, hosts, settings, tunnels, focusHostId, onHosts } = props;
  const t = copy.proxy;
  const personal = usePersonalInfoMasking();
  const [search, setSearch] = useState("");
  const [showHelp, setShowHelp] = useState(false);
  const [selected, setSelected] = useState(new Set(focusHostId ? [focusHostId] : []));
  const [editing, setEditing] = useState<{ row: TunnelRow; draft: ProxyOptions } | null>(null);
  const [request, setRequest] = useState<ProxyRequest | null>(null);
  const [detaching, setDetaching] = useState<TunnelRow | null>(null);
  const [cleanup, setCleanup] = useState<TunnelRow | null>(null);
  const manualRestarts = useRef(new Map<string, string>());
  const [notice, setNotice] = useState("");
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const checkAll = useRef<HTMLInputElement>(null);
  const statuses = new Map(tunnels.statuses?.map((status) => [status.hostId, status]));
  const inventory = new Set(hosts.map((host) => host.id));
  const rows: TunnelRow[] = hosts.map((host) => ({
    ...(statuses.get(host.id) ?? inactive(host.id)), alias: personal.maskText(host.hostAlias), missing: false
  }));
  // Keep active and adopted tunnels manageable after removal from the inventory.
  for (const status of statuses.values()) {
    if (!inventory.has(status.hostId) && (status.phase !== "off" || status.adopted)) {
      rows.push({ ...status, alias: personal.maskText(status.hostId), missing: true });
    }
  }
  if (focusHostId) rows.sort((a, b) => Number(b.hostId === focusHostId) - Number(a.hostId === focusHostId));
  const visible = rows.filter((row) => row.alias.toLowerCase().includes(search.trim().toLowerCase()));
  const selectable = visible.filter((row) => !changing(row));
  const targets = selectable.filter((row) => selected.has(row.hostId));
  const start = targets.filter((row) => !row.missing && !notAdopted(row) && (!row.enabled || row.phase === "paused" || row.phase === "error"));
  const stop = targets.filter((row) => row.enabled);
  const diagnostic = targets.filter((row) => !row.missing && !row.adopted && !notAdopted(row));
  const direct = settings.networkProxyMode === "direct";
  const disabled = !tunnels.statuses || !!tunnels.error || props.settingsSaving || tunnels.discovering;
  const allSelected = selectable.length > 0 && targets.length === selectable.length;
  const running = rows.filter((row) => row.phase === "running").length;
  // A manual refresh may transfer ownership. Never include hosts hidden by a filter.
  const refreshIds = visible.filter((row) => !row.missing && (!selected.size || selected.has(row.hostId))).map((row) => row.hostId);
  async function discover() {
    setNotice("");
    setRefreshError(null);
    try {
      const next = await tunnels.discover(refreshIds);
      if (!next) return;
      const ids = new Set(refreshIds);
      const result = next.filter((status) => ids.has(status.hostId));
      setNotice(t.refreshResult(ids.size, result.filter((status) => status.adopted).length,
        result.filter((status) => status.phase === "running").length, result.filter(notAdopted).length));
    } catch (reason) {
      setRefreshError(formatInvokeError(reason));
    }
  }
  const open = (next: ProxyRequest) => {
    setNotice("");
    // Return to the same unsaved options when a preview is dismissed.
    if (editing) setEditing({ ...editing, draft: next.hosts[0].options });
    setRequest(next);
  };
  useEffect(() => {
    if (checkAll.current) checkAll.current.indeterminate = !allSelected && targets.length > 0;
  }, [allSelected, targets.length]);

  // Only this page's own manual requests can open a dialog. Consume each attempt before showing it.
  useEffect(() => {
    if (request || editing || detaching || cleanup || disabled || direct) return;
    for (const [id, restartId] of manualRestarts.current) {
      const row = rows.find(item => item.hostId === id);
      if (row?.restartId === restartId && row.phase === "starting") continue;
      manualRestarts.current.delete(id);
      if (row?.restartId === restartId && cleanupCandidate(row)) {
        setNotice("");
        setCleanup(row);
        break;
      }
    }
  }, [rows, request, editing, detaching, cleanup, disabled, direct]);

  function openCleanup(row: TunnelRow) {
    manualRestarts.current.delete(row.hostId);
    setNotice("");
    setRequest(null);
    setCleanup(row);
  }

  return (
    <div className="proxyPage">
      <LocalProxy {...props} settingsSaving={props.settingsSaving || tunnels.discovering} />
      <section className="panel proxyPanel">
        <div className="proxyHeading">
          <div className="proxyGroup">
            <h2>{t.title}</h2>
            <span className="proxyConnected" data-online={running > 0}>{t.connected(running, rows.length)}</span>
            <ActionButton className="proxyIconButton" size="sm" variant="ghost" icon={<Glyph name="help" />}
              aria-label={t.help} title={t.help} aria-expanded={showHelp} aria-controls="proxy-guide"
              onClick={() => setShowHelp((value) => !value)} />
          </div>
          <div className="proxyGroup proxyTools">
            <SearchBox value={search} onValueChange={(value) => { setSearch(value); setSelected(new Set()); }}
              icon={<Glyph name="search" />} aria-label={t.search} placeholder={t.search} clearLabel={t.clearSearch} />
            <ActionButton size="sm" icon={<ActionIcon name="refresh" />} onClick={() => void discover()}
              disabled={props.settingsSaving || !refreshIds.length} title={t.refreshHint}
              loading={tunnels.discovering} loadingLabel={t.refreshing} aria-describedby="proxy-refresh-hint">
              {selected.size ? t.refreshSelected(refreshIds.length) : search.trim() ? t.refreshVisible(refreshIds.length) : t.refresh}
            </ActionButton>
          </div>
        </div>
        <div id="proxy-guide" className="proxyGuide" hidden={!showHelp}>
          <p id="proxy-refresh-hint"><strong>{t.refresh}</strong> {t.refreshHint}</p>
          <p><strong>{t.title}</strong> {t.scope}</p>
          <p><strong>{t.local}</strong> {t.localHint} {t.exitHint}</p>
        </div>
        {refreshError && <p className="proxyIssue" role="alert">{t.refreshError} {personal.maskText(localizeProxyError(t, refreshError))}</p>}
        {tunnels.listeningError && <p role="alert" className="proxyWarning">{personal.maskText(tunnels.listeningError)}</p>}
        {tunnels.error && <p role="alert" className="proxyIssue">{t.loadError} {personal.maskText(tunnels.error)}</p>}
        {notice && <p className="proxyNotice" role="status">{notice}</p>}
        {!tunnels.statuses && !tunnels.error && <p role="status">{copy.common.loading}</p>}
        {tunnels.statuses && !rows.length && (
          <div className="proxyEmpty"><p>{t.noHosts}</p><ActionButton onClick={onHosts}>{t.addHost}</ActionButton></div>
        )}
        {rows.length > 0 && (
          <>
            <div className="proxyRow proxyRowHeader">
              <label className="proxyGroup">
                <input ref={checkAll} type="checkbox" checked={allSelected} disabled={disabled || !selectable.length} aria-label={t.selectAll}
                  onChange={() => setSelected(allSelected ? new Set() : new Set(selectable.map((row) => row.hostId)))} />
                {t.alias}
              </label>
              <span className="proxyToggle">{t.enabled}</span>
              <span className="proxyStatusTitle">{t.status}</span>
              <span className="proxyRoute">{t.route}</span>
              <span className="proxyAmount proxyUp"><Glyph name="up" />{t.upload}</span>
              <span className="proxyAmount proxyDown"><Glyph name="down" />{t.download}</span>
              <span className="proxyTrafficTitle">{t.traffic}</span>
              <span>{copy.hosts.actions}</span>
            </div>
            {!!targets.length && <div className="proxyBatch proxyGroup">
              <strong>{t.selected(targets.length)}</strong>
              <ActionButton size="sm" variant="primary" disabled={disabled || direct || !start.length}
                onClick={() => open({ action: "start", hosts: start })}>{t.actions.start} ({start.length})</ActionButton>
              <ActionButton size="sm" disabled={disabled || !stop.length}
                onClick={() => open({ action: "stop", hosts: stop })}>{t.actions.stop} ({stop.length})</ActionButton>
              <ActionButton size="sm" disabled={disabled || !diagnostic.length}
                onClick={() => open({ action: "check", hosts: diagnostic })}>{t.actions.check}</ActionButton>
              <ActionButton size="sm" variant="ghost" onClick={() => setSelected(new Set())}>{t.clear}</ActionButton>
            </div>}
            {!visible.length && <div className="proxyEmpty">{t.noMatches}</div>}
            {visible.map((row) => (
              <HostRow key={row.hostId} row={row} copy={t} direct={direct} selected={selected.has(row.hostId)} disabled={disabled}
                onSelect={() => setSelected((before) => {
                  const after = new Set(before);
                  if (after.has(row.hostId)) after.delete(row.hostId);
                  else after.add(row.hostId);
                  return after;
                })}
                onAction={(action) => notAdopted(row) && action === "start"
                  ? open({ action, hosts: [{ ...row, options: inactive(row.hostId).options }], separate: true })
                  : open({ action, hosts: [row] })}
                onEdit={() => setEditing({ row, draft: row.options })}
                onCleanup={() => openCleanup(row)}
                onDetach={() => { setNotice(""); setDetaching(row); }} />
            ))}
          </>
        )}
      </section>
      {cleanup && <CleanupProxyDialog host={cleanup} current={rows.find(row => row.hostId === cleanup.hostId)}
        copy={t} tunnels={tunnels} disabled={disabled || direct} onClose={() => setCleanup(null)}
        onDone={() => {
          setNotice(t.cleanupAccepted(cleanup.alias));
          setCleanup(null);
          void tunnels.refresh();
        }} />}
      {detaching && <DetachProxyDialog host={detaching} copy={t} tunnels={tunnels}
        onClose={() => setDetaching(null)}
        onDone={() => {
          setNotice(t.detached(detaching.alias));
          setDetaching(null);
          void tunnels.refresh();
        }} />}
      {editing && !request && <ProxyOptionsDialog copy={t} host={editing.row} draft={editing.draft} launchAtLogin={settings.launchAtLogin} direct={direct}
        onClose={() => setEditing(null)} onSubmit={open} />}
      {request && <ProxyConfirmDialog request={request} copy={t} tunnels={tunnels}
        onClose={() => setRequest(null)}
        onBlockedRestart={openCleanup}
        onDone={(n, skipped, restart) => {
          if (restart?.restartId) manualRestarts.current.set(restart.hostId, restart.restartId);
          setNotice(t.done(n) + (skipped.length ? " " + t.skipped(skipped.length) : ""));
          setSelected(new Set(skipped));
          setEditing(null);
          setRequest(null);
          void tunnels.refresh();
        }} />}
    </div>
  );
}
