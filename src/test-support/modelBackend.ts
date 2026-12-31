// T3.19 — shared fixtures for the model-management tests (Models panel,
// Settings language/engine controls, onboarding model step).
//
// Test support only: nothing under src/ outside *.test.* files may import it.
// It stands in for the two boundaries those screens talk to:
//   - the model commands (`list_models`, `download_model`, `cancel_download`,
//     `delete_model`), as a small stateful backend, and
//   - the §9.2 event transport (`model:download:progress`, `app:error`).
//
// The fixtures are written against the T3.19 `ModelInfo` shape:
//   engine: "whisper" | "tinyasr",   languages: string[]   and
//   downloading: boolean (a download of the model is running in the backend)

import type { listen } from "@tauri-apps/api/event";
import { vi } from "vitest";

import type { ModelInfo } from "../lib/ipc";

/** The default pack: 32,201,841 B pack + 1,936,861 B voice detector to fetch. */
export const PACK: ModelInfo = {
  id: "tinyasr-en-es-it-pt",
  label: "TinyASR Multilingual",
  sizeBytes: 34_138_702,
  installed: false,
  engine: "tinyasr",
  languages: ["en", "es", "it", "pt"],
  downloading: false,
};

export const PACK_DE_FR: ModelInfo = {
  id: "tinyasr-de-fr",
  label: "TinyASR German French",
  sizeBytes: 30_000_000,
  installed: false,
  engine: "tinyasr",
  languages: ["de", "fr"],
  downloading: false,
};

export const WHISPER_SMALL: ModelInfo = {
  id: "small",
  label: "Whisper Small",
  sizeBytes: 487_601_967,
  installed: false,
  engine: "whisper",
  languages: [],
  downloading: false,
};

export const WHISPER_TURBO: ModelInfo = {
  id: "large-v3-turbo",
  label: "Whisper Large v3 Turbo",
  sizeBytes: 1_624_555_275,
  installed: false,
  engine: "whisper",
  languages: [],
  downloading: false,
};

/** The backend hides these; the UI must not show one even if it slips through. */
export const VAD = {
  id: "silero-vad",
  label: "Silero VAD",
  sizeBytes: 1_936_861,
  installed: true,
  engine: "vad",
  languages: [],
  downloading: false,
} as unknown as ModelInfo;

export const installed = (model: ModelInfo): ModelInfo => ({
  ...model,
  installed: true,
});

/** A model whose download is running, e.g. started from another window. */
export const downloading = (model: ModelInfo): ModelInfo => ({
  ...model,
  downloading: true,
});

/** An error as the IPC boundary rejects with (`ApiErrorLike`). */
export const apiError = (code: string, message: string) => ({ code, message });

/** In-memory model commands; `list` always answers with the current state. */
export function fakeModelBackend(initial: readonly ModelInfo[]) {
  let models = initial.map((model) => ({ ...model }));
  const change = (id: string, values: Partial<ModelInfo>) => {
    models = models.map((model) =>
      model.id === id ? { ...model, ...values } : model,
    );
  };
  // Like the backend: a finished download is no longer running.
  const setInstalled = (id: string, value: boolean) =>
    change(id, value ? { installed: true, downloading: false } : { installed: false });
  return {
    list: vi.fn(async (): Promise<ModelInfo[]> =>
      models.map((model) => ({ ...model })),
    ),
    /** Like the real command: resolves at once, the work continues behind it. */
    download: vi.fn(async (id: string): Promise<void> =>
      change(id, { downloading: true }),
    ),
    cancel: vi.fn(async (id: string): Promise<void> =>
      change(id, { downloading: false }),
    ),
    remove: vi.fn(async (id: string): Promise<void> => setInstalled(id, false)),
    /** What the background download does once its files are verified. */
    setInstalled,
    /**
     * What `list` says about a download: true for one that runs (also one
     * another window started), false for one whose task has ended.
     */
    setDownloading: (id: string, value: boolean) =>
      change(id, { downloading: value }),
  };
}

export type FakeModelBackend = ReturnType<typeof fakeModelBackend>;

type Handler = (event: { payload: unknown }) => void;

/** In-memory §9.2 transport with any number of subscribers per event. */
export function fakeEventBus() {
  const handlers = new Map<string, Set<Handler>>();
  const subscribers = (name: string) => {
    const existing = handlers.get(name);
    if (existing) return existing;
    const created = new Set<Handler>();
    handlers.set(name, created);
    return created;
  };
  const subscribe = vi.fn(async (name: string, handler: Handler) => {
    subscribers(name).add(handler);
    return () => {
      subscribers(name).delete(handler);
    };
  });
  return {
    listen: subscribe as unknown as typeof listen,
    /** Deliver `payload` to every current subscriber of `name`. */
    emit: (name: string, payload: unknown) => {
      for (const handler of [...subscribers(name)]) handler({ payload });
    },
    listenerCount: (name: string) => subscribers(name).size,
  };
}

export type FakeEventBus = ReturnType<typeof fakeEventBus>;
