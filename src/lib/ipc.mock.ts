// E2E-2 — deterministic Tauri IPC adapter for Playwright (CLAUDE.md §5).
//
// Installs a `window.__TAURI_INTERNALS__` shim BEFORE any @tauri-apps/api
// import touches the runtime, so `vite dev` pages behave like real windows:
// `invoke` is answered by registered handlers and §9.2 events can be emitted
// from specs through `window.__TAURI_MOCK__.emit`. Opt-in per page via the
// `?e2e=1` query parameter; production windows never install it.

export interface IpcMock {
  emit: (event: string, payload: unknown) => void;
  /** Live subscriptions, so specs can wait for a window to start listening. */
  listenerCount: (event: string) => number;
  invoked: Array<{ cmd: string; args: unknown }>;
}

export function installIpcMock(): IpcMock {
  const w = window as unknown as {
    __TAURI_INTERNALS__?: unknown;
    __TAURI_EVENT_PLUGIN_INTERNALS__?: unknown;
    __TAURI_MOCK__?: IpcMock;
  };
  if (w.__TAURI_INTERNALS__ && w.__TAURI_MOCK__) return w.__TAURI_MOCK__;

  // Subscriptions by event id, which is what unlisten hands back.
  const subscriptions = new Map<number, { event: string; deliver: (payload: unknown) => void }>();
  const subscribersOf = (event: string) =>
    [...subscriptions.values()].filter((subscription) => subscription.event === event);
  let nextEventId = 1;
  const invoked: Array<{ cmd: string; args: unknown }> = [];
  // Deliberately mixed: "undetermined" everywhere is also what the UI shows
  // when the check never reached the adapter.
  let snapshot: Record<string, string> = {
    microphone: "granted",
    accessibility: "undetermined",
    inputMonitoring: "denied",
  };

  const label =
    new URLSearchParams(window.location.search).get("window") ?? "main";

  // @tauri-apps/api calls this from unlisten() before invoking the command.
  w.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
    unregisterListener: (_event: string, eventId: number) => {
      subscriptions.delete(eventId);
    },
  };

  w.__TAURI_INTERNALS__ = {
    metadata: {
      currentWindow: { label },
      currentWebview: { label },
    },
    transformCallback: (callback: (result: unknown) => void) => {
      const id = window.crypto.randomUUID();
      (window as unknown as Record<string, unknown>)[`_callback_${id}`] =
        callback;
      return id;
    },
    invoke: async (cmd: string, args?: { event?: string; payload?: unknown }) => {
      if (cmd === "plugin:event|listen") {
        const event = args?.event ?? "";
        const eventId = nextEventId++;
        const callbackId = (args as { handler?: number })?.handler;
        // @tauri-apps/api v2 passes the transformed callback id; resolve it.
        const cb = (
          window as unknown as Record<string, ((e: unknown) => void) | undefined>
        )[`_callback_${callbackId}`];
        if (cb) {
          subscriptions.set(eventId, {
            event,
            deliver: (payload) => cb({ event, id: eventId, payload }),
          });
        }
        return eventId;
      }
      if (cmd === "plugin:event|unlisten") {
        subscriptions.delete((args as unknown as { eventId: number }).eventId);
        return null;
      }
      invoked.push({ cmd, args });
      switch (cmd) {
        case "check_permissions":
          return snapshot;
        case "open_permission_pane": {
          // Stands in for the user granting it in System Settings.
          const { kind } = args as unknown as { kind: string };
          snapshot = { ...snapshot, [kind]: "granted" };
          return null;
        }
        default:
          throw new Error(`ipc.mock: no handler for ${cmd}`);
      }
    },
  };

  w.__TAURI_MOCK__ = {
    invoked,
    listenerCount: (event: string) => subscribersOf(event).length,
    emit: (event: string, payload: unknown) => {
      for (const subscription of subscribersOf(event)) subscription.deliver(payload);
    },
  };
  return w.__TAURI_MOCK__;
}
