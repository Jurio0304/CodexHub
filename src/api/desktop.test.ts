import { beforeEach, expect, test, vi } from "vitest";

const invokeMocks = vi.hoisted(() => ({
  requiredInvoke: vi.fn()
}));

vi.mock("./invoke", () => ({
  assertTauriRuntime: vi.fn(),
  requireHostAlias: (_command: string, alias: string) => alias,
  requiredInvoke: invokeMocks.requiredInvoke
}));

import { commandPolicies } from "./commands";
import { desktopApi } from "./desktop";

beforeEach(() => {
  invokeMocks.requiredInvoke.mockReset();
});

test("desktop proxy reads, probes and writes are separate operations", async () => {
  const options = { remotePort: null, autoReconnect: true, autoRecover: false, restoreOnStartup: false };
  await desktopApi.detectTunnelProxy();
  await desktopApi.listProxyTunnels();
  await desktopApi.refreshProxyTunnels(["host-a", "host-b"]);
  await desktopApi.previewProxyTunnel("host-a", null);
  await desktopApi.setProxyTunnel("host-a", "start", options);
  await desktopApi.setProxyTunnel("host-a", "detach", options);
  expect(invokeMocks.requiredInvoke.mock.calls).toEqual([
    ["detect_tunnel_proxy"],
    ["list_proxy_tunnels"],
    ["refresh_proxy_tunnels", { hostIds: ["host-a", "host-b"] }],
    ["preview_proxy_tunnel", { hostId: "host-a", remotePort: null }],
    ["set_proxy_tunnel", { hostId: "host-a", action: "start", options }],
    ["set_proxy_tunnel", { hostId: "host-a", action: "detach", options }]
  ]);
});

test("tunnel cleanup sends only the host and preview confirmation to the separate write command", async () => {
  const preview = {
    confirmationId: "one-use", remotePort: 42000, sshPid: 202,
    connections: 3, heartbeatSeconds: 120, expiresInSecs: 90
  };
  invokeMocks.requiredInvoke.mockResolvedValueOnce(preview);
  const result = await desktopApi.previewProxyCleanup("host-a");
  expect(result).toEqual(preview);
  expect(invokeMocks.requiredInvoke.mock.calls).toEqual([["preview_proxy_cleanup", { hostId: "host-a" }]]);
  invokeMocks.requiredInvoke.mockRejectedValueOnce(new Error("Expired confirmation"));
  await expect(desktopApi.forceReconnectProxy("host-a", result.confirmationId)).rejects.toThrow("Expired confirmation");
  expect(invokeMocks.requiredInvoke.mock.calls.slice(1)).toEqual([
    ["force_reconnect_proxy", { hostId: "host-a", confirmationId: "one-use" }]
  ]);
  expect(commandPolicies.preview_proxy_cleanup).toMatchObject({ effect: "read", liveSsh: true, sensitiveOutput: true });
  expect(commandPolicies.force_reconnect_proxy).toMatchObject({ effect: "remote-write", liveSsh: true, sensitiveInput: true });
});

test("desktop host tests and resource samples share the default timeout", async () => {
  invokeMocks.requiredInvoke.mockResolvedValue(undefined);
  await desktopApi.remoteProbeCodex("host-a");
  expect(invokeMocks.requiredInvoke).toHaveBeenLastCalledWith("remote_probe_codex", expect.objectContaining({ timeoutMs: 30000 }));

  await desktopApi.batchRemoteProbeCodex(["host-a"]);
  expect(invokeMocks.requiredInvoke).toHaveBeenLastCalledWith("batch_remote_probe_codex", expect.objectContaining({ timeoutMs: 30000 }));

  await desktopApi.sampleHostResources(["host-a"]);
  expect(invokeMocks.requiredInvoke).toHaveBeenLastCalledWith("sample_host_resources", expect.objectContaining({ timeoutMs: 30000 }));
});

test("desktop profile apply forwards explicit remote reload options", async () => {
  invokeMocks.requiredInvoke.mockResolvedValue({
    profileId: "profile-1",
    ok: true,
    outcome: "success",
    results: [],
    tasks: [],
    profiles: [],
    hosts: []
  });

  await desktopApi.applyProfile("profile-1", ["host-1", "host-2"], {
    remoteCodexReloadMode: "all-codex"
  });

  expect(invokeMocks.requiredInvoke).toHaveBeenCalledWith("apply_profile", {
    profileId: "profile-1",
    hostIds: ["host-1", "host-2"],
    options: { remoteCodexReloadMode: "all-codex" }
  });
});

test("desktop batch update keeps process preview and execution as separate commands", async () => {
  invokeMocks.requiredInvoke.mockResolvedValueOnce({ requestId: "batch-1", results: [] });
  await desktopApi.previewBatchRemoteCodexUpdate(["host-a", "host-b"], 120000, "batch-1");
  expect(invokeMocks.requiredInvoke).toHaveBeenLastCalledWith("preview_batch_remote_codex_update", {
    hostAliases: ["host-a", "host-b"],
    timeoutMs: 120000,
    requestId: "batch-1"
  });

  const plans = [{
    hostAlias: "host-a",
    processAction: "force-terminate" as const,
    approvedProcesses: [{
      pid: 42,
      startTime: "1234",
      processName: "codex",
      processKind: "app-server" as const,
      version: "0.145.0",
      releasePath: "/home/u/.codex/packages/standalone/releases/0.145.0"
    }]
  }];
  invokeMocks.requiredInvoke.mockResolvedValueOnce({ requestId: "batch-1", action: "update", results: [] });
  await desktopApi.batchRemoteUpdateCodex(plans, 120000, "batch-1");
  expect(invokeMocks.requiredInvoke).toHaveBeenLastCalledWith("batch_remote_update_codex", {
    plans,
    timeoutMs: 120000,
    requestId: "batch-1"
  });
});
