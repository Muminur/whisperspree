// E2E-2 — deterministic Tauri IPC adapter for Playwright (CLAUDE.md §5).
//
// Installs a `window.__TAURI_INTERNALS__` shim BEFORE any @tauri-apps/api
// import touches the runtime, so `vite dev` pages behave like real windows:
// `invoke` is answered by registered handlers and §9.2 events can be emitted
// from specs through `window.__TAURI_MOCK__.emit`. Opt-in per page via the
// `?e2e=1` query parameter; production windows never install it.

import type { ModelInfo, Settings } from "./ipc";

export interface IpcMock {
  emit: (event: string, payload: unknown) => void;
  /** Live subscriptions, so specs can wait for a window to start listening. */
  listenerCount: (event: string) => number;
  invoked: Array<{ cmd: string; args: unknown }>;
  /** The next `download_model` fails in the background with `app:error`. */
  failNextDownload: () => void;
  /**
   * Downloads stand still from now on, the running ones included. A reload
   * of the page sets them going again, so a spec can reload mid-download
   * without racing the 750 ms a download takes.
   */
  pauseDownloads: () => void;
}

// A download sends a progress event per tick, the last one with every byte,
// and the model is installed one tick later: 750 ms in all. A failing one
// stops at its third tick.
const DOWNLOAD_TICK_MS = 150;
const DOWNLOAD_TICKS = 4;
const DOWNLOAD_FAILS_AT_TICK = 3;

// The backend outlives a window; the adapter lives in the page. So that a
// reloaded page finds its download still running, the running downloads are
// kept for the tab: { [id]: { tick, fails } }. Installed models are not kept.
const RUNNING_DOWNLOADS_KEY = "ipc.mock.downloads";
type RunningDownloads = Record<string, { tick: number; fails: boolean }>;

function readRunningDownloads(): RunningDownloads {
  try {
    return (JSON.parse(window.sessionStorage.getItem(RUNNING_DOWNLOADS_KEY) ?? "{}") ?? {}) as RunningDownloads;
  } catch {
    // Not what this adapter wrote: nothing was running.
    return {};
  }
}

// The shipped manifest as `list_models` answers it; nothing is installed. The
// pack size includes the voice detector it requires.
const initialModels = (): ModelInfo[] => [
  {
    id: "en-es-it-pt",
    label: "TinyASR Multilingual",
    sizeBytes: 34_138_702,
    installed: false,
    engine: "tinyasr",
    languages: ["en", "es", "it", "pt"],
    downloading: false,
  },
  {
    id: "small",
    label: "Small",
    sizeBytes: 487_601_967,
    installed: false,
    engine: "whisper",
    languages: [],
    downloading: false,
  },
  {
    id: "large-v3-turbo",
    label: "Large v3 Turbo",
    sizeBytes: 1_624_555_275,
    installed: false,
    engine: "whisper",
    languages: [],
    downloading: false,
  },
];

// The §8.3 defaults (src-tauri/src/store/settings.rs).
const defaultSettings = (): Settings => ({
  version: 1,
  mode: "auto",
  hotkey: { mode: "push_to_talk", pushToTalkKey: "AltRight", toggleCombo: "Ctrl+Alt+Space", escCancels: true },
  audio: { inputDeviceId: null },
  asr: {
    localEngine: "tinyasr",
    localModel: "small",
    effectiveLocalModel: null,
    cloudProvider: "deepgram",
    language: "auto",
  },
  postprocess: {
    enabled: true,
    personaId: "clean",
    llmProvider: "anthropic",
    modelFast: "claude-haiku-4-5",
    modelQuality: "claude-sonnet-4-6",
    timeoutMs: 6000,
  },
  translation: { enabled: false, targetLanguage: "en" },
  context: { enabled: true },
  commands: { enabled: true },
  injection: { typeThresholdChars: 200, restoreClipboardDelayMs: 600 },
  history: { saveText: true, retentionDays: 30, saveAudio: false },
  hud: { showPartials: true },
  launchAtLogin: false,
});

const isSection = (value: unknown): value is Record<string, unknown> =>
  typeof value === "object" && value !== null;

/** `update_settings` semantics: sections merge, plain values are replaced. */
function deepMerge<Value>(base: Value, patch: unknown): Value {
  if (!isSection(base) || !isSection(patch)) return patch as Value;
  const merged: Record<string, unknown> = { ...base };
  for (const [key, value] of Object.entries(patch)) merged[key] = deepMerge(base[key], value);
  return merged as Value;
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

  // Model and settings state lives as long as the page.
  const models = initialModels();
  let settings = defaultSettings();
  // Every download the backend has, by model id, with the timer that drives
  // it. One taken over from before a reload has none until the page first
  // lists the models: a window must be able to find it running.
  const downloads = new Map<string, number | undefined>();
  const running = readRunningDownloads();
  let failNextDownload = false;
  let paused = false;
  const saveRunning = () =>
    window.sessionStorage.setItem(RUNNING_DOWNLOADS_KEY, JSON.stringify(running));

  const emit = (event: string, payload: unknown) => {
    for (const subscription of subscribersOf(event)) subscription.deliver(payload);
  };
  const modelById = (id: string) => {
    const model = models.find((candidate) => candidate.id === id);
    // What the command boundary rejects with (`ApiErrorLike`).
    if (!model) throw { code: "ASR-LOAD", message: `ipc.mock: unknown model ${id}` };
    return model;
  };
  const stopDownload = (id: string) => {
    window.clearInterval(downloads.get(id));
    downloads.delete(id);
    delete running[id];
    saveRunning();
  };
  /** Set the download of `model` going from where `running` has it. */
  const runDownload = (model: ModelInfo) => {
    const { id, sizeBytes: total } = model;
    const { fails } = running[id]!;
    let { tick } = running[id]!;
    downloads.set(
      id,
      paused ? undefined : window.setInterval(() => {
        tick += 1;
        running[id] = { tick, fails };
        saveRunning();
        if (fails && tick === DOWNLOAD_FAILS_AT_TICK) {
          stopDownload(id);
          emit("app:error", { code: "ASR-LOAD", message: `ipc.mock: download of ${id} failed`, recoverable: true });
        } else if (tick > DOWNLOAD_TICKS) {
          stopDownload(id);
          model.installed = true;
        } else {
          emit("model:download:progress", { id, received: Math.round((total * tick) / DOWNLOAD_TICKS), total });
        }
      }, DOWNLOAD_TICK_MS),
    );
  };
  const startDownload = (model: ModelInfo, fails: boolean) => {
    // Like the backend: one download of a model at a time.
    if (downloads.has(model.id)) {
      throw { code: "ASR-LOAD", message: `ipc.mock: model download already active: ${model.id}` };
    }
    running[model.id] = { tick: 0, fails };
    saveRunning();
    runDownload(model);
  };
  // What was running before a reload is running still, but stands still.
  for (const id of Object.keys(running)) {
    if (models.some((model) => model.id === id)) downloads.set(id, undefined);
    else delete running[id];
  }
  const resumeDownloads = () => {
    for (const [id, timer] of downloads) {
      if (timer === undefined && !paused) runDownload(models.find((model) => model.id === id)!);
    }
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
      const { id = "" } = (args ?? {}) as { id?: string };
      switch (cmd) {
        case "check_permissions":
          return snapshot;
        case "open_permission_pane": {
          // Stands in for the user granting it in System Settings.
          const { kind } = args as unknown as { kind: string };
          snapshot = { ...snapshot, [kind]: "granted" };
          return null;
        }
        case "list_models": {
          const listed = models.map((model) => ({ ...model, downloading: downloads.has(model.id) }));
          resumeDownloads();
          return listed;
        }
        case "download_model":
          startDownload(modelById(id), failNextDownload);
          failNextDownload = false;
          return null;
        case "cancel_download":
          stopDownload(id);
          return null;
        case "delete_model":
          modelById(id).installed = false;
          return null;
        case "get_settings":
          return settings;
        case "update_settings":
          settings = deepMerge(settings, (args as unknown as { patch: unknown }).patch);
          return settings;
        default:
          throw new Error(`ipc.mock: no handler for ${cmd}`);
      }
    },
  };

  w.__TAURI_MOCK__ = {
    invoked,
    listenerCount: (event: string) => subscribersOf(event).length,
    emit,
    failNextDownload: () => {
      failNextDownload = true;
    },
    pauseDownloads: () => {
      paused = true;
      for (const [id, timer] of downloads) {
        window.clearInterval(timer);
        downloads.set(id, undefined);
      }
    },
  };
  return w.__TAURI_MOCK__;
}
