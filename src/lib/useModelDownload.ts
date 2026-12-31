// T3.19 — one model download flow for every screen that offers one (FR-1.2):
// the Settings models panel and the onboarding speech-model step.
//
// What the backend gives us (src-tauri/src/ipc/commands.rs):
//   - `download_model` resolves at once; the work continues in the background.
//   - Progress arrives as `model:download:progress` { id, received, total }.
//   - There is no completion event. `received >= total` only means the bytes
//     arrived; verification and unpacking follow. A model is installed when
//     `list_models` says so, so from then on the list is re-read every
//     `recheckMs` until it does.
//   - A background failure is `app:error` with code "ASR-LOAD" and no model
//     id. Only one download runs at a time here, so that code fails the active
//     download; with none running it is somebody else's error.

import { listen, type Event } from "@tauri-apps/api/event";
import { useCallback, useEffect, useRef, useState } from "react";

import {
  cancelDownload,
  downloadModel,
  listModels,
  type AppErrorPayload,
  type ModelDownloadProgressPayload,
  type ModelInfo,
} from "./ipc";
import { errorCode, speechModels } from "./models";

const DOWNLOAD_FAILURE_CODE = "ASR-LOAD";

export interface ModelDownloadOptions {
  list?: () => Promise<ModelInfo[]>;
  download?: (id: string) => Promise<void>;
  cancel?: (id: string) => Promise<void>;
  eventListener?: typeof listen;
  /** How often the list is re-read while a finished download is verified. */
  recheckMs?: number;
}

/** A failure, by its code only. */
export interface Failure {
  code: string | null;
}

export interface ActiveDownload {
  id: string;
  /** 0..100. */
  percent: number;
  /** Every byte arrived; waiting for the backend to report the model. */
  finishing: boolean;
  /** Set when a cancel request was refused; the download is still running. */
  cancelError: Failure | null;
}

interface DownloadState {
  /** Speech models as last listed; null until the first listing succeeds. */
  models: ModelInfo[] | null;
  listError: Failure | null;
  active: ActiveDownload | null;
  /** The last download that failed, until another one starts. */
  failed: (Failure & { id: string }) | null;
}

export interface ModelDownloads extends DownloadState {
  /** Read the list again, e.g. to retry a failed listing or after a delete. */
  reload: () => Promise<void>;
  /** Start downloading `id`; ignored while any download is running. */
  start: (id: string) => void;
  /** Ask the backend to stop the download of `id`. */
  cancel: (id: string) => void;
}

const INITIAL: DownloadState = { models: null, listError: null, active: null, failed: null };

export function useModelDownload({
  list = listModels,
  download = downloadModel,
  cancel = cancelDownload,
  eventListener = listen,
  recheckMs = 500,
}: ModelDownloadOptions = {}): ModelDownloads {
  const [state, setState] = useState(INITIAL);
  // Event handlers and promise callbacks outlive the render that made them and
  // need the state as it is now.
  const current = useRef(state);
  const mounted = useRef(false);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const update = useCallback((patch: Partial<DownloadState>) => {
    // Answers that arrive after unmount have nowhere to go.
    if (!mounted.current) return;
    current.current = { ...current.current, ...patch };
    setState(current.current);
  }, []);

  /** Apply `change` to the download of `id`, unless it is no longer running. */
  const whileActive = useCallback(
    (id: string, change: (active: ActiveDownload) => Partial<DownloadState>) => {
      const { active } = current.current;
      // Cancelled, failed and finished downloads can still be heard from.
      if (active?.id === id) update(change(active));
    },
    [update],
  );

  const reload = useCallback(
    () =>
      list().then(
        (listed) => update({ models: speechModels(listed), listError: null }),
        (error: unknown) => update({ listError: { code: errorCode(error) } }),
      ),
    [list, update],
  );

  useEffect(() => {
    void reload();
  }, [reload]);

  useEffect(() => {
    let active = true;
    const unlisten: Array<() => void> = [];
    const subscribe = <Payload,>(name: string, handler: (payload: Payload) => void) => {
      void eventListener<Payload>(name, (event: Event<Payload>) => handler(event.payload))
        .then((dispose) => {
          if (active) unlisten.push(dispose);
          else dispose();
        })
        // No Tauri transport (plain browser): the list still works.
        .catch(() => undefined);
    };

    subscribe<ModelDownloadProgressPayload>("model:download:progress", ({ id, received, total }) => {
      whileActive(id, (download) => ({
        active: {
          ...download,
          percent: total > 0 ? Math.min(100, Math.round((received / total) * 100)) : 0,
          finishing: total > 0 && received >= total,
        },
      }));
    });
    subscribe<AppErrorPayload>("app:error", ({ code }) => {
      const id = current.current.active?.id;
      if (code !== DOWNLOAD_FAILURE_CODE || id === undefined) return;
      whileActive(id, () => ({ active: null, failed: { id, code } }));
    });

    return () => {
      active = false;
      unlisten.forEach((dispose) => dispose());
    };
    // Listener identity is deliberately a dependency: test adapters may change.
  }, [eventListener, whileActive]);

  // While a download is finishing, ask the backend whether the model is there.
  const finishingId = state.active?.finishing ? state.active.id : null;
  useEffect(() => {
    if (finishingId === null) return;
    let waiting = true;
    let timer: number | undefined;
    const check = () => {
      void list()
        // A recheck that fails is simply tried again.
        .then(speechModels, () => null)
        .then((models) => {
          if (!waiting) return;
          if (models?.some((model) => model.id === finishingId && model.installed)) {
            // One update: the row never shows as both installed and downloading.
            update({ models, active: null });
            return;
          }
          if (models) update({ models });
          timer = window.setTimeout(check, recheckMs);
        });
    };
    check();
    return () => {
      waiting = false;
      window.clearTimeout(timer);
    };
  }, [finishingId, list, recheckMs, update]);

  const start = useCallback(
    (id: string) => {
      if (current.current.active) return;
      update({ active: { id, percent: 0, finishing: false, cancelError: null }, failed: null });
      download(id).catch((error: unknown) => {
        whileActive(id, () => ({ active: null, failed: { id, code: errorCode(error) } }));
      });
    },
    [download, update, whileActive],
  );

  const cancelActive = useCallback(
    (id: string) => {
      whileActive(id, (running) => ({ active: { ...running, cancelError: null } }));
      cancel(id).then(
        () => whileActive(id, () => ({ active: null })),
        (error: unknown) => {
          whileActive(id, (running) => ({
            active: { ...running, cancelError: { code: errorCode(error) } },
          }));
        },
      );
    },
    [cancel, whileActive],
  );

  return { ...state, reload, start, cancel: cancelActive };
}
