import { act, render, renderHook, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, test, vi } from "vitest";
import { uiCopy, type UICopy } from "../App";
import { api } from "../api";
import type { ProxyCleanupPreview, ProxyPreview, ProxyStatus } from "../models";
import { defaultSettings } from "../settings";
import ProxyPage from "./ProxyPage";
import { useProxyTunnels, type ProxyTunnels } from "./useProxyTunnels";

afterEach(() => { vi.restoreAllMocks(); });

const options = { remotePort: null, autoReconnect: true, autoRecover: true, restoreOnStartup: true };
const ready: ProxyPreview = {
  localPort: 7901, remotePort: 47100, managed: false, legacy: false, launcherReady: true, portAvailable: true, portOwner: "free", latencyMs: 10
};
const adopted: ProxyStatus = {
  adopted: true, hostId: "a", phase: "running", enabled: true,
  options: { ...options, remotePort: 47100 }, localPort: 7901, remotePort: 47100,
  latencyMs: 10, bytesUp: 0, bytesDown: 0, connections: 0, retries: 0, retryInSecs: null,
  message: null, legacy: true, needsReconnect: false
};
const stalled: ProxyStatus = {
  ...adopted, phase: "retrying", legacy: false, adopted: false, cleanupCandidate: true,
  retries: 3, retryInSecs: 57, message: "The previous tunnel is still active or closing."
};
const preview: ProxyCleanupPreview = {
  confirmationId: "first", remotePort: 47100, sshPid: 12345, connections: 3, heartbeatSeconds: 290, expiresInSecs: 60
};

function page(statuses: ProxyStatus[] = [], copy: UICopy = uiCopy.en) {
  vi.spyOn(api, "detectTunnelProxy").mockResolvedValue(7901);
  const probe = vi.spyOn(api, "previewProxyTunnel").mockResolvedValue(ready);
  const apply = vi.fn<ProxyTunnels["apply"]>();
  const forceReconnect = vi.fn<ProxyTunnels["forceReconnect"]>();
  const inspect = vi.spyOn(api, "previewProxyCleanup").mockResolvedValue(preview);
  const refresh = vi.fn<ProxyTunnels["refresh"]>().mockResolvedValue();
  const discover = vi.fn<ProxyTunnels["discover"]>().mockResolvedValue(statuses);
  const view = (rows: ProxyStatus[]) => <ProxyPage
    copy={copy}
    hosts={[{ id: "a", hostAlias: "alpha" }, { id: "b", hostAlias: "beta" }]}
    focusHostId={null}
    tunnels={{ statuses: rows, error: null, listeningError: null, refresh, apply, discover, discovering: false, forceReconnect }}
    settings={defaultSettings} settingsSaving={false}
    onHosts={vi.fn()} onManualProxy={vi.fn()} onSaveSettings={vi.fn()}
  />;
  const { rerender } = render(view(statuses));
  return { user: userEvent.setup(), probe, apply, refresh, discover, inspect, forceReconnect,
    update: (rows: ProxyStatus[]) => rerender(view(rows)) };
}

test("tunnel details and help are opt-in and never initiate proxy actions", async () => {
  const { user, apply, probe, discover } = page([{
    ...adopted, adopted: false, legacy: false, connections: 23, bytesUp: 4096, bytesDown: 1048576
  }]);
  const t = uiCopy.en.proxy;
  const row = within(screen.getByRole("article", { name: "alpha" }));
  expect(row.getByTitle(t.upload)).toHaveTextContent("4.0 KiB");
  expect(row.getByTitle(t.download)).toHaveTextContent("1.0 MiB");
  expect(row.getByText(t.phases.running)).toBeVisible();
  expect(row.queryByText(t.autoReconnect)).toBeNull();
  const details = row.getByRole("button", { name: t.details + " alpha" });
  await user.click(details);
  expect(row.getByText("23")).toBeVisible();
  expect(row.getByText(t.autoReconnect)).toBeVisible();
  await user.click(details);
  expect(screen.getByText(t.scope)).not.toBeVisible();
  await user.click(screen.getByRole("button", { name: t.help }));
  expect(screen.getByText(t.scope)).toBeVisible();
  expect(screen.getByRole("button", { name: t.refresh })).toHaveAccessibleDescription(expect.stringContaining(t.refreshHint));
  expect(apply).not.toHaveBeenCalled();
  expect(probe).not.toHaveBeenCalled();
  expect(discover).not.toHaveBeenCalled();
});

test("retry and compatibility warnings stay visible without opening details", () => {
  const t = uiCopy.en.proxy;
  page([adopted, { ...adopted, hostId: "b", adopted: false, legacy: false, phase: "retrying",
    retries: 3, retryInSecs: 54, message: "SSH tunnel disconnected." }]);
  expect(screen.getByText(t.compatibility, { exact: false })).toBeVisible();
  expect(screen.getByText(t.retryIn(3, 54))).toBeVisible();
  expect(screen.getByText("SSH tunnel disconnected.")).toBeVisible();
});

test("only an accepted manual reconnect opens a single cleanup prompt on its own failure", async () => {
  const t = uiCopy.en.proxy;
  const { user, apply, inspect, forceReconnect, update } = page([stalled]);
  const attempt: ProxyStatus = { ...stalled, phase: "starting", restartId: "manual-1", cleanupCandidate: false };
  const failed = { ...stalled, restartId: attempt.restartId };
  apply.mockImplementationOnce(async () => { update([attempt]); return attempt; });
  expect(inspect).not.toHaveBeenCalled();
  await user.click(screen.getByRole("button", { name: t.retry }));
  const restart = screen.getByRole("button", { name: "Confirm · Reconnect" });
  await waitFor(() => expect(restart).toBeEnabled());
  await user.click(restart);
  expect(screen.queryByRole("dialog")).toBeNull();
  update([failed]);
  const dialog = within(await screen.findByRole("dialog", { name: t.cleanup + " · alpha" }));
  expect(await dialog.findByText(t.cleanupEvidence)).toBeVisible();
  expect(dialog.getByText("12345")).toBeVisible();
  expect(dialog.getByText("3")).toBeVisible();
  expect(dialog.getByText(t.secondsAgo(290))).toBeVisible();
  expect(dialog.getByText("47100")).toBeVisible();
  const confirm = dialog.getByRole("button", { name: "Confirm · " + t.cleanup });
  expect(confirm).toHaveAccessibleDescription(t.cleanupRisk);
  update([attempt]);
  expect(confirm).toBeDisabled();
  update([failed]);
  expect(confirm).toBeEnabled();
  await user.keyboard("{Escape}");
  update([{ ...failed, retries: 4 }]);
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(inspect.mock.calls).toEqual([["a"]]);
  expect(forceReconnect).not.toHaveBeenCalled();
});

test("a fixed port blocked by a previous protected tunnel opens the same check and requires confirmation", async () => {
  const t = uiCopy.en.proxy;
  const { user, probe, apply, inspect, forceReconnect, refresh } = page([{
    ...stalled, phase: "error", options: { ...stalled.options, autoRecover: false }
  }]);
  probe.mockResolvedValue({ ...ready, managed: true, portAvailable: false, portOwner: "protected" });
  await user.click(screen.getByRole("button", { name: t.retry }));
  expect(await screen.findByText(t.cleanupEvidence)).toBeVisible();
  expect(apply).not.toHaveBeenCalled();
  expect(forceReconnect).not.toHaveBeenCalled();
  await user.click(screen.getByRole("button", { name: "Confirm · " + t.cleanup }));
  expect(inspect.mock.calls).toEqual([["a"]]);
  expect(forceReconnect.mock.calls).toEqual([["a", "first"]]);
  expect(await screen.findByText(t.cleanupAccepted("alpha"))).toBeVisible();
  expect(refresh).toHaveBeenCalledTimes(1);
});

test("expired approval requires a fresh inspection and a changed tunnel blocks cleanup", async () => {
  const t = uiCopy.en.proxy;
  const { user, inspect, forceReconnect, update } = page([stalled]);
  inspect.mockResolvedValueOnce({ ...preview, expiresInSecs: 0 })
    .mockResolvedValueOnce({ ...preview, sshPid: 45678, confirmationId: "new" });
  await user.click(screen.getByRole("button", { name: t.cleanup }));
  expect(await screen.findByText(t.cleanupExpired)).toBeVisible();
  const confirm = screen.getByRole("button", { name: "Confirm · " + t.cleanup });
  expect(confirm).toBeDisabled();
  await user.click(screen.getByRole("button", { name: t.cleanupRefresh }));
  expect(await screen.findByText("45678")).toBeVisible();
  expect(confirm).toBeEnabled();
  update([{ ...stalled, restartId: "another-attempt" }]);
  expect(screen.getByText(t.cleanupChanged)).toBeVisible();
  expect(confirm).toBeDisabled();
  expect(forceReconnect).not.toHaveBeenCalled();
});

test("background retries, managed healthy and adopted tunnels cannot prompt for cleanup", async () => {
  const { user, inspect, update } = page([{ ...stalled, phase: "running" }, { ...stalled, hostId: "b", adopted: true }]);
  const t = uiCopy.en.proxy;
  await user.click(screen.getByRole("checkbox", { name: t.selectAll }));
  expect(screen.queryByRole("button", { name: t.cleanup })).toBeNull();
  update([{ ...stalled, restartId: "not-requested-by-this-page" }]);
  expect(screen.queryByRole("dialog")).toBeNull();
  expect(inspect).not.toHaveBeenCalled();
});

test("failed cleanup commands are localized and cannot reuse a consumed approval", async () => {
  const t = uiCopy.zh.proxy;
  const { user, forceReconnect, inspect } = page([stalled], uiCopy.zh);
  forceReconnect.mockRejectedValueOnce(new Error("force_reconnect_proxy: Tunnel cleanup expired."));
  inspect.mockResolvedValueOnce(preview).mockResolvedValueOnce({ ...preview, confirmationId: "replacement" });
  await user.click(screen.getByRole("button", { name: t.cleanup }));
  expect(await screen.findByText(t.cleanupEvidence)).toBeVisible();
  const confirm = screen.getByRole("button", { name: t.confirm + " · " + t.cleanup });
  await user.click(confirm);
  expect(await screen.findByRole("alert")).toHaveTextContent("请重新检查");
  expect(confirm).toBeDisabled();
  await user.click(screen.getByRole("button", { name: t.cleanupRefresh }));
  await waitFor(() => expect(confirm).toBeEnabled());
  await user.click(confirm);
  expect(forceReconnect.mock.calls).toEqual([["a", "first"], ["a", "replacement"]]);
});

test("a stale list response cannot overwrite a confirmed cleanup request", async () => {
  let resolveList!: (rows: ProxyStatus[]) => void;
  vi.spyOn(api, "listProxyTunnels").mockReturnValue(new Promise(resolve => { resolveList = resolve; }));
  const status: ProxyStatus = { ...stalled, phase: "starting", cleanupCandidate: false };
  const force = vi.spyOn(api, "forceReconnectProxy").mockResolvedValue(status);
  const { result } = renderHook(() => useProxyTunnels({
    enabled: true, visible: true, onNavigate: vi.fn(), onDisconnect: vi.fn()
  }));
  await act(async () => { await result.current.forceReconnect("a", "approved"); });
  await act(async () => { resolveList([stalled]); });
  expect(force.mock.calls).toEqual([["a", "approved"]]);
  expect(result.current.statuses).toEqual([status]);
});

test("manual refresh receives inventory IDs and cancelling a legacy tunnel preview makes no changes", async () => {
  const { user, probe, apply, refresh, discover } = page();
  await user.click(screen.getByRole("button", { name: uiCopy.en.proxy.refresh }));
  expect(discover).toHaveBeenCalledWith(["a", "b"]);
  expect(refresh).not.toHaveBeenCalled();
  expect(probe).not.toHaveBeenCalled();
  probe.mockResolvedValue({ ...ready, legacy: true });
  await user.click(screen.getByRole("switch", { name: "Proxy alpha" }));
  expect(await screen.findByText(uiCopy.en.proxy.legacy)).toBeVisible();
  expect(probe).toHaveBeenCalledWith("a", null);
  await user.keyboard("{Escape}");
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(apply).not.toHaveBeenCalled();
});

test("refreshing selected hosts keeps a failed refresh retryable and scoped to the selection", async () => {
  const { user, discover } = page();
  discover.mockRejectedValueOnce(new Error("SSH busy")).mockResolvedValueOnce([adopted]);
  await user.click(screen.getByRole("checkbox", { name: "Select alpha" }));
  const refresh = screen.getByRole("button", { name: uiCopy.en.proxy.refreshSelected(1) });
  await user.click(refresh);
  expect(await screen.findByRole("alert")).toHaveTextContent("SSH busy");
  await user.click(refresh);
  expect(discover.mock.calls).toEqual([[["a"]], [["a"]]]);
  expect(await screen.findByText(uiCopy.en.proxy.refreshResult(1, 1, 1, 0))).toBeVisible();
});

test("refresh cannot adopt a host hidden by search", async () => {
  const { user, discover } = page();
  discover.mockResolvedValueOnce([adopted]);
  await user.type(screen.getByPlaceholderText(uiCopy.en.proxy.search), "alpha");
  await user.click(screen.getByRole("button", { name: uiCopy.en.proxy.refreshVisible(1) }));
  expect(discover).toHaveBeenCalledWith(["a"]);
});

test("adopted rows keep the original port and stop without a launcher check or app reload", async () => {
  const { user, probe, apply } = page([adopted]);
  const row = within(screen.getByRole("article", { name: "alpha" }));
  expect(row.getByRole("switch")).toBeChecked();
  expect(row.getByText(uiCopy.en.proxy.adopted)).toBeVisible();
  expect(row.getByText("47100 → 7901")).toBeVisible();
  expect(row.queryByText(/0 B/)).toBeNull();
  await user.click(row.getByRole("button", { name: "Configure" }));
  expect(screen.getByRole("textbox", { name: "Remote port" })).toBeDisabled();
  expect(screen.getByRole("button", { name: "Automatic" })).toBeDisabled();
  expect(screen.getByRole("switch", { name: "Reconnect automatically" })).toBeEnabled();
  expect(screen.queryByRole("switch", { name: uiCopy.en.proxy.autoRecover })).toBeNull();
  await user.keyboard("{Escape}");
  await user.click(row.getByRole("switch"));
  expect(screen.getByText(uiCopy.en.proxy.stopAdopted)).toBeVisible();
  expect(screen.queryByText(uiCopy.en.proxy.reload)).toBeNull();
  await user.click(screen.getByRole("button", { name: "Confirm · Stop" }));
  expect(apply).toHaveBeenCalledWith("a", "stop", adopted.options);
  expect(probe).not.toHaveBeenCalled();
});

test("detaching only the chosen adopted host needs confirmation and never starts a replacement", async () => {
  const { user, apply, probe, refresh, discover } = page([adopted, { ...adopted, hostId: "b" }]);
  const t = uiCopy.en.proxy;
  await user.click(screen.getByRole("checkbox", { name: "Select visible hosts" }));
  const button = within(screen.getByRole("article", { name: "alpha" })).getByRole("button", { name: t.detach });
  await user.click(button);
  const dialog = within(screen.getByRole("dialog", { name: "Detach · alpha" }));
  expect(dialog.getByText(t.detachHint)).toBeVisible();
  expect(dialog.getByText(t.detachNext)).toBeVisible();
  expect(dialog.getByText(/47100/)).toBeVisible();
  expect(dialog.queryByText(t.reload)).toBeNull();
  await user.keyboard("{Escape}");
  expect(apply).not.toHaveBeenCalled();
  await user.click(button);
  await user.click(screen.getByRole("button", { name: "Confirm · Detach" }));
  expect(await screen.findByText(t.detached("alpha"))).toBeVisible();
  expect(apply.mock.calls).toEqual([["a", "detach", adopted.options]]);
  expect(refresh).toHaveBeenCalledTimes(1);
  expect(discover).not.toHaveBeenCalled();
  expect(probe).not.toHaveBeenCalled();
});

test("stopped adopted tunnels can still be detached and failures allow retry", async () => {
  const { user, apply } = page([{ ...adopted, phase: "off", enabled: false, localPort: null, remotePort: null }]);
  apply.mockRejectedValueOnce(new Error("Tunnel busy"));
  await user.click(screen.getByRole("button", { name: "Detach" }));
  expect(screen.getByText(/Remote port · 47100 · Off/)).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Confirm · Detach" }));
  expect(await screen.findByRole("alert")).toHaveTextContent("Tunnel busy");
  await user.click(screen.getByRole("button", { name: "Retry" }));
  expect(await screen.findByText(uiCopy.en.proxy.detached("alpha"))).toBeVisible();
  expect(apply.mock.calls).toEqual([["a", "detach", adopted.options], ["a", "detach", adopted.options]]);
});

test("a host with no saved tunnel starts manually with a fresh automatic port and default policies", async () => {
  const { user, apply, probe } = page();
  const row = within(screen.getByRole("article", { name: "alpha" }));
  expect(row.getByRole("switch")).not.toBeChecked();
  expect(row.getByText(uiCopy.en.proxy.auto)).toBeVisible();
  expect(row.queryByRole("button", { name: uiCopy.en.proxy.detach })).toBeNull();
  expect(probe).not.toHaveBeenCalled();
  await user.click(row.getByRole("switch"));
  const confirm = screen.getByRole("button", { name: "Confirm · Start" });
  await waitFor(() => expect(confirm).toBeEnabled());
  expect(probe).toHaveBeenCalledWith("a", null);
  expect(apply).not.toHaveBeenCalled();
  await user.click(confirm);
  expect(apply.mock.calls).toEqual([["a", "start", options]]);
});

test.each([false, true])("a manually fixed port reports whether the old proxy still listens (%s)", async (legacyListening) => {
  const { user, apply, probe } = page([{
    ...adopted, phase: "off", enabled: false, localPort: null, adopted: false, legacy: false
  }]);
  const t = uiCopy.en.proxy;
  expect(screen.queryByRole("button", { name: t.detach })).toBeNull();
  probe.mockResolvedValue({ ...ready, legacy: true, legacyListening, portAvailable: !legacyListening });
  await user.click(screen.getByRole("switch", { name: "Proxy alpha" }));
  expect(await screen.findByText(legacyListening ? t.legacyListening : t.legacyStopped)).toBeVisible();
  expect(probe).toHaveBeenCalledWith("a", 47100);
  expect(screen.getByText(t.reload)).toBeVisible();
  const confirm = screen.getByRole("button", { name: "Confirm · Start" });
  if (legacyListening) {
    expect(confirm).toBeDisabled();
    expect(apply).not.toHaveBeenCalled();
  } else {
    await user.click(confirm);
    expect(apply).toHaveBeenCalledWith("a", "start", adopted.options);
  }
});

test("unclaimed rows remain off and excluded from batch activation", async () => {
  const { user, apply } = page([{ ...adopted, adopted: false, enabled: false, phase: "error", message: "Skipped" }]);
  const row = within(screen.getByRole("article", { name: "alpha" }));
  expect(row.getByRole("switch")).not.toBeChecked();
  expect(row.getByRole("switch")).toBeDisabled();
  await user.click(screen.getByRole("checkbox", { name: "Select visible hosts" }));
  expect(screen.getByRole("button", { name: "Start (1)" })).toBeEnabled();
  await user.click(row.getByRole("button", { name: uiCopy.en.proxy.separate }));
  expect(await screen.findByText(uiCopy.en.proxy.separateHint)).toBeVisible();
  expect(apply).not.toHaveBeenCalled();
});

test("polling cannot initiate adoption or overwrite a manual refresh", async () => {
  let resolveList!: (rows: ProxyStatus[]) => void;
  let resolveDiscovery!: (rows: ProxyStatus[]) => void;
  const list = vi.spyOn(api, "listProxyTunnels").mockReturnValue(new Promise((resolve) => { resolveList = resolve; }));
  const manual = vi.spyOn(api, "refreshProxyTunnels").mockReturnValue(new Promise((resolve) => { resolveDiscovery = resolve; }));
  vi.spyOn(api, "onProxyNavigate").mockResolvedValue(() => {});
  const { result } = renderHook(() => useProxyTunnels({
    enabled: true, visible: true, onNavigate: vi.fn(), onDisconnect: vi.fn()
  }));
  expect(manual).not.toHaveBeenCalled();
  act(() => { void result.current.discover(["a"]); });
  expect(result.current.discovering).toBe(true);
  await act(async () => { await result.current.refresh(); });
  expect(list).toHaveBeenCalledTimes(1);
  await act(async () => { resolveDiscovery([adopted]); });
  await act(async () => { resolveList([]); });
  expect(result.current.discovering).toBe(false);
  expect(result.current.statuses).toEqual([adopted]);
});

test("batch confirmation excludes hosts with an unavailable launcher before queueing a start", async () => {
  const { user, probe, apply } = page();
  probe.mockImplementation(async (hostId) => ({ ...ready, launcherReady: hostId === "b" }));
  await user.click(screen.getByRole("checkbox", { name: "Select visible hosts" }));
  await user.click(screen.getByRole("button", { name: "Start (2)" }));
  expect(await screen.findByText(uiCopy.en.proxy.launcherMissing)).toBeVisible();
  expect(apply).not.toHaveBeenCalled();
  await user.click(screen.getByRole("button", { name: "Confirm · Start" }));
  await waitFor(() => expect(apply).toHaveBeenCalledTimes(1));
  expect(apply).toHaveBeenCalledWith("b", "start", options);
});

test("invalid ports block writes and a preference-only save does not contact SSH", async () => {
  const { user, probe, apply } = page();
  const host = within(screen.getByRole("article", { name: "alpha" }));
  await user.click(host.getByRole("button", { name: "Configure" }));
  await user.click(screen.getByRole("button", { name: "Fixed" }));
  const port = screen.getByRole("textbox", { name: "Remote port" });
  await user.type(port, "80");
  expect(screen.getByRole("button", { name: "Save settings" })).toBeDisabled();
  await user.clear(port);
  await user.type(port, "45678");
  await user.click(screen.getByRole("switch", { name: "Reconnect automatically" }));
  await user.click(screen.getByRole("button", { name: "Save settings" }));
  await user.click(screen.getByRole("button", { name: "Confirm · Save settings" }));
  expect(probe).not.toHaveBeenCalled();
  expect(apply).toHaveBeenCalledWith("a", "save", { ...options, autoReconnect: false, remotePort: 45678 });
});

test("a blocked fixed port keeps the draft available when returning from diagnostics", async () => {
  const { user, probe, apply } = page();
  probe.mockResolvedValue({ ...ready, portAvailable: false });
  const host = within(screen.getByRole("article", { name: "alpha" }));
  await user.click(host.getByRole("button", { name: "Configure" }));
  await user.click(screen.getByRole("button", { name: "Fixed" }));
  await user.type(screen.getByRole("textbox", { name: "Remote port" }), "47100");
  await user.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Start" }));
  expect(await screen.findByText(/Port in use/)).toBeVisible();
  expect(screen.getByRole("button", { name: "Confirm · Start" })).toBeDisabled();
  await user.keyboard("{Escape}");
  expect(await screen.findByRole("textbox", { name: "Remote port" })).toHaveValue("47100");
  expect(apply).not.toHaveBeenCalled();
});

test.each([
  ["unknown", true, false], ["protected", true, false],
  ["recoverable", false, false], ["recoverable", true, true],
  ["active", true, false]
] as const)("fixed port %s, recovery %s, allowed %s", async (portOwner, autoRecover, allowed) => {
  const current = { ...adopted, adopted: false, phase: "error" as const, legacy: false,
    options: { ...adopted.options, autoRecover } };
  const { user, probe, apply } = page([current]);
  probe.mockResolvedValue({ ...ready, managed: true, portAvailable: false, portOwner });
  await user.click(screen.getByRole("button", { name: uiCopy.en.proxy.retry }));
  const dialog = within(screen.getByRole("dialog"));
  const submit = dialog.getByRole("button", { name: "Confirm · Reconnect" });
  await waitFor(() => expect(dialog.queryByText(uiCopy.en.proxy.checkingHosts)).toBeNull());
  expect(apply).not.toHaveBeenCalled();
  if (allowed) {
    expect(await dialog.findByText(new RegExp(uiCopy.en.proxy.recoverable))).toBeVisible();
    await user.click(submit);
    expect(apply).toHaveBeenCalledWith("a", "restart", current.options);
  } else {
    expect(await dialog.findByText(uiCopy.en.proxy.trouble)).toBeVisible();
    expect(submit).toBeDisabled();
  }
});

test("recovery is independent of automatic reconnect and can change without restarting", async () => {
  const { user, apply, probe } = page([{ ...adopted, adopted: false, legacy: false }]);
  await user.click(within(screen.getByRole("article", { name: "alpha" })).getByRole("button", { name: "Configure" }));
  const toggle = screen.getByRole("switch", { name: uiCopy.en.proxy.autoRecover });
  expect(toggle).toBeChecked();
  await user.click(toggle);
  await user.click(screen.getByRole("button", { name: "Save settings" }));
  await user.click(screen.getByRole("button", { name: "Confirm · Save settings" }));
  expect(probe).not.toHaveBeenCalled();
  expect(apply).toHaveBeenCalledWith("a", "save", { ...adopted.options, autoRecover: false });
});

test("pause and stop explain their distinct effects and do not depend on a live preflight", async () => {
  const { user, apply, probe } = page([{
    hostId: "a", enabled: true, phase: "running", options,
    localPort: 7901, remotePort: 47100, latencyMs: 10, bytesUp: 12, bytesDown: 30,
    connections: 1, retries: 0, retryInSecs: null, message: null, legacy: false, needsReconnect: false
  }]);
  await user.click(screen.getByRole("button", { name: "Pause" }));
  expect(screen.getByText(uiCopy.en.proxy.pauseHint)).toBeVisible();
  await user.keyboard("{Escape}");
  await user.click(screen.getByRole("switch", { name: "Proxy alpha" }));
  expect(screen.getByText(uiCopy.en.proxy.restoreHint)).toBeVisible();
  await user.click(screen.getByRole("button", { name: "Confirm · Stop" }));
  expect(probe).not.toHaveBeenCalled();
  expect(apply).toHaveBeenCalledWith("a", "stop", options);
});
