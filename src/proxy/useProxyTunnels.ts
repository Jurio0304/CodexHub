import { useCallback, useEffect, useRef, useState } from "react";
import { api, apiMode, formatInvokeError } from "../api";
import type { ProxyAction, ProxyOptions, ProxyStatus } from "../models";

type ProxySubscription = {
  enabled: boolean;
  visible: boolean;
  onNavigate: () => void;
  onDisconnect: (hostId: string) => void;
};

function interrupted(status: ProxyStatus) {
  return status.phase === "retrying" || status.phase === "error";
}

/** Timed reads use the local snapshot. Only a user-initiated refresh can adopt legacy tunnels. */
export function useProxyTunnels({ enabled, visible, onNavigate, onDisconnect }: ProxySubscription) {
  const [statuses, setStatuses] = useState<ProxyStatus[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [listeningError, setListeningError] = useState<string | null>(null);
  const callbacks = useRef({ onNavigate, onDisconnect });
  const snapshot = useRef<ProxyStatus[]>([]);
  const generation = useRef(0);
  const discoveryActive = useRef(false);
  const [discovering, setDiscovering] = useState(false);

  useEffect(() => {
    callbacks.current = { onNavigate, onDisconnect };
  }, [onNavigate, onDisconnect]);

  useEffect(() => {
    if (apiMode !== "desktop") return;
    let active = true;
    let dispose: (() => void) | undefined;
    void api.onProxyNavigate(() => callbacks.current.onNavigate()).then((unlisten) => {
      if (active) dispose = unlisten;
      else unlisten();
    }).catch((reason: unknown) => {
      if (active) setListeningError(formatInvokeError(reason));
    });
    return () => { active = false; dispose?.(); };
  }, []);

  const publish = useCallback((next: ProxyStatus[]) => {
    const previous = new Map(snapshot.current.map((status) => [status.hostId, status]));
    for (const status of next) {
      const last = previous.get(status.hostId);
      if (last?.enabled && !interrupted(last) && interrupted(status)) {
        callbacks.current.onDisconnect(status.hostId);
      }
    }
    snapshot.current = next;
    setStatuses(next);
    setError(null);
  }, []);

  const refresh = useCallback(async () => {
    if (discoveryActive.current) return;
    const request = ++generation.current;
    try {
      const next = await api.listProxyTunnels();
      if (request === generation.current) publish(next);
    } catch (reason) {
      if (request === generation.current) setError(formatInvokeError(reason));
    }
  }, [publish]);

  const discover = useCallback(async (hostIds: string[]) => {
    if (discoveryActive.current) return null;
    discoveryActive.current = true;
    setDiscovering(true);
    // Invalidate an older poll and suspend subsequent polls until the new snapshot is published.
    const request = ++generation.current;
    try {
      const next = await api.refreshProxyTunnels(hostIds);
      if (request !== generation.current) return null;
      publish(next);
      return next;
    } finally {
      discoveryActive.current = false;
      setDiscovering(false);
    }
  }, [publish]);

  useEffect(() => {
    if (!enabled || (!visible && apiMode === "mock")) return;
    let active = true;
    let timer: number | undefined;
    async function poll() {
      await refresh();
      if (active) timer = window.setTimeout(poll, visible ? 5000 : 20000);
    }
    void poll();
    return () => {
      active = false;
      if (!discoveryActive.current) generation.current++;
      window.clearTimeout(timer);
    };
  }, [enabled, refresh, visible]);

  // Ignore an older in-flight list response after an action returns a fresher status.
  const accept = useCallback((status: ProxyStatus) => {
    generation.current++;
    snapshot.current = [...snapshot.current.filter((item) => item.hostId !== status.hostId), status];
    setStatuses(snapshot.current);
    return status;
  }, []);

  const apply = useCallback(async (hostId: string, action: ProxyAction, options: ProxyOptions) =>
    accept(await api.setProxyTunnel(hostId, action, options)), [accept]);

  const forceReconnect = useCallback(async (hostId: string, confirmationId: string) =>
    accept(await api.forceReconnectProxy(hostId, confirmationId)), [accept]);

  return { statuses, error, listeningError, refresh, discover, discovering, apply, forceReconnect };
}

export type ProxyTunnels = ReturnType<typeof useProxyTunnels>;
