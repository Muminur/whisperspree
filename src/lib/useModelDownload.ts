// T3.19 — one model download flow for every screen that offers one (FR-1.2):
// the Settings models panel and the onboarding speech-model step.
//
// What the backend gives us (src-tauri/src/ipc/commands.rs):
//   - `download_model` resolves at once; the work continues in the background.
//   - Progress arrives as `model:download:progress` { id, received, total }.
//   - There is no completion event. `received >= total` only means the bytes
//     arrived; verification and unpacking follow. A model is installed when
//     `list_models` says so.
//   - A background failure is `app:error` with code "ASR-LOAD" and no model
//     id. A dictation whose model cannot be loaded sends the same event, so
//     the code alone does not fail the active download: the list is read, and
//     the download failed only if its model is neither installed nor still
//     `downloading`. The backend lets go of a failed download just before it
//     reports the failure, so that reading already tells.
//   - `list_models` says `downloading: true` for a model whose download
//     runs, whichever window started it; no command lists downloads. A window
//     that opens meanwhile adopts the download from there, and so does one
//     whose `download_model` was refused because the download runs already.
//
// While the backend is known to have the download, the list is re-read every
// `recheckMs`. That is how the end is seen: installed is success; neither
// installed nor downloading means the task is gone.
//
// An IPC call can also never settle. A listing that a download waits for is
// therefore given up after `recheckLimitMs`, and a later answer is dropped.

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
  /** How often the list is re-read while a download runs. */
  recheckMs?: number;
  /**
   * How long rechecks may go unanswered (the list cannot be read) before the
   * download counts as failed. An answered recheck starts it again. No single
   * listing that a download waits for is waited on longer than this.
   */
  recheckLimitMs?: number;
}

/** A failure, by its code only. */
export interface Failure {
  code: string | null;
}

export interface ActiveDownload {
  id: string;
  /**
   * 0..100; null for an adopted download until its next progress event, as
   * nothing tells how far it is.
   */
  percent: number | null;
  /** Every byte arrived; waiting for the backend to report the model. */
  finishing: boolean;
  /** Set when a cancel request was refused; the download is still running. */
  cancelError: Failure | null;
  /**
   * The backend has the download: `download_model` accepted it, or the list
   * reported it. Before that a recheck could not tell it from one that ended.
   */
  confirmed: boolean;
  /** A cancel request is on its way; the backend already stopped reporting it. */
  cancelling: boolean;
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

/** Rechecks in a row that find the download gone before it counts as ended. */
const MISSING_RECHECKS = 2;

/** What a listing rejects with when it was waited on for too long. */
const UNANSWERED = Symbol("list_models unanswered");

/** A download this window did not start, or cannot tell the progress of. */
const adopted = (id: string): ActiveDownload => ({
  id,
  percent: null,
  finishing: false,
  cancelError: null,
  confirmed: true,
  cancelling: false,
});

const sameModels = (left: readonly ModelInfo[] | null, right: readonly ModelInfo[]) =>
  left !== null && JSON.stringify(left) === JSON.stringify(right);

export function useModelDownload({
  list = listModels,
  download = downloadModel,
  cancel = cancelDownload,
  eventListener = listen,
  recheckMs = 500,
  recheckLimitMs = 120_000,
}: ModelDownloadOptions = {}): ModelDownloads {
  const [state, setState] = useState(INITIAL);
  // Event handlers and promise callbacks outlive the render that made them and
  // need the state as it is now.
  const current = useRef(state);
  const mounted = useRef(false);
  /** An "ASR-LOAD" error that may belong to the download of `id`. */
  const reported = useRef<{ id: string; code: string } | null>(null);
  /** The deadlines of the listings still waited for. */
  const deadlines = useRef(new Set<number>());
  /** Numbers each `start`, to tell an attempt from a later one. */
  const attempts = useRef(0);

  useEffect(() => {
    mounted.current = true;
    const pending = deadlines.current;
    return () => {
      mounted.current = false;
      pending.forEach((deadline) => window.clearTimeout(deadline));
    };
  }, []);

  /** `list`, rejecting with `UNANSWERED` after `recheckLimitMs`. */
  const listInTime = useCallback(
    () =>
      new Promise<ModelInfo[]>((resolve, reject) => {
        const deadline = window.setTimeout(() => reject(UNANSWERED), recheckLimitMs);
        deadlines.current.add(deadline);
        void list()
          .finally(() => {
            window.clearTimeout(deadline);
            deadlines.current.delete(deadline);
          })
          .then(resolve, reject);
      }),
    [list, recheckLimitMs],
  );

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

  /**
   * Take a fresh listing: an installed model ends its download, and a model
   * the backend is downloading becomes the active download when none is.
   */
  const absorb = useCallback(
    (listed: readonly ModelInfo[]) => {
      const { active, failed, models: known, listError } = current.current;
      const models = speechModels(listed);
      const patch: Partial<DownloadState> = {};
      if (!sameModels(known, models)) patch.models = models;
      if (listError) patch.listError = null;
      if (active) {
        if (models.some((model) => model.id === active.id && model.installed)) patch.active = null;
      } else {
        // An installed model whose task is still winding down is not running.
        const running = models.find((model) => model.downloading && !model.installed);
        if (running) {
          patch.active = adopted(running.id);
          if (failed?.id === running.id) patch.failed = null;
        }
      }
      if (Object.keys(patch).length > 0) update(patch);
      return models;
    },
    [update],
  );

  const reload = useCallback(
    () =>
      list().then(
        (listed) => void absorb(listed),
        (error: unknown) => update({ listError: { code: errorCode(error) } }),
      ),
    [absorb, list, update],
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
      // Whose error it is shows in the list. Until then the code is kept for
      // a recheck that finds the download gone first.
      reported.current = { id, code };
      void listInTime()
        .then(absorb, () => null)
        .then((models) => {
          // The list cannot be read: the rechecks decide, with this code.
          if (models === null) return;
          const model = models.find((candidate) => candidate.id === id);
          // Installed: `absorb` has ended the download.
          if (model?.installed) return;
          if (model?.downloading) {
            // Still running: the error came from somewhere else.
            if (reported.current?.id === id) reported.current = null;
            return;
          }
          whileActive(id, () => ({ active: null, failed: { id, code } }));
        });
    });

    return () => {
      active = false;
      unlisten.forEach((dispose) => dispose());
    };
    // Listener identity is deliberately a dependency: test adapters may change.
  }, [absorb, eventListener, listInTime, whileActive]);

  // While the backend has the download, ask it how the download stands. A
  // cancel in flight is left alone: the backend no longer reports a download
  // it is cleaning up after.
  const { active } = state;
  const watchedId =
    active && !active.cancelling && (active.confirmed || active.finishing) ? active.id : null;
  useEffect(() => {
    if (watchedId === null) return;
    let waiting = true;
    let timer: number | undefined;
    let unanswered = 0;
    let missing = 0;
    // Ended without `app:error`: there is no code to show, unless one was
    // reported that the list has not been asked about yet.
    const fail = () => {
      const code = reported.current?.id === watchedId ? reported.current.code : null;
      whileActive(watchedId, () => ({ active: null, failed: { id: watchedId, code } }));
    };
    const check = () => {
      void listInTime()
        // A recheck that fails is tried again, up to the limit. One that is
        // never answered has used up the whole limit by itself.
        .then(
          (listed) => listed,
          (error: unknown) => (error === UNANSWERED ? UNANSWERED : null),
        )
        .then((listed) => {
          // An answer from before a cancel or a failure says nothing now.
          if (!waiting) return;
          if (listed === UNANSWERED) return fail();
          if (listed === null) {
            unanswered += 1;
            if (unanswered * recheckMs >= recheckLimitMs) return fail();
          } else {
            unanswered = 0;
            const model = absorb(listed).find(({ id }) => id === watchedId);
            // `absorb` has ended the download already.
            if (model?.installed) return;
            // The backend lets go of a failed download just before it reports
            // the failure, so the first miss waits for that `app:error`.
            missing = model?.downloading ? 0 : missing + 1;
            if (missing >= MISSING_RECHECKS) return fail();
          }
          timer = window.setTimeout(check, recheckMs);
        });
    };
    check();
    return () => {
      waiting = false;
      window.clearTimeout(timer);
    };
  }, [absorb, listInTime, recheckLimitMs, recheckMs, watchedId, whileActive]);

  const start = useCallback(
    (id: string) => {
      if (current.current.active) return;
      reported.current = null;
      const attempt = ++attempts.current;
      update({
        active: { id, percent: 0, finishing: false, cancelError: null, confirmed: false, cancelling: false },
        failed: null,
      });
      download(id).then(
        () => whileActive(id, (running) => ({ active: { ...running, confirmed: true } })),
        (error: unknown) => {
          // Refused. The download may run already, started from another
          // window after this one read the list: the list tells.
          void listInTime()
            .then(speechModels, () => null)
            .then((models) => {
              // Cancelled and started again meanwhile: this is about the
              // attempt before.
              if (attempts.current !== attempt) return;
              const model = models?.find((candidate) => candidate.id === id);
              whileActive(id, () => {
                if (model?.installed) return { models: models!, active: null };
                if (model?.downloading) return { models: models!, active: adopted(id) };
                return { active: null, failed: { id, code: errorCode(error) } };
              });
            });
        },
      );
    },
    [download, listInTime, update, whileActive],
  );

  const cancelActive = useCallback(
    (id: string) => {
      whileActive(id, (running) => ({ active: { ...running, cancelError: null, cancelling: true } }));
      cancel(id)
        .then(
          () => whileActive(id, () => ({ active: null })),
          (error: unknown) => {
            whileActive(id, (running) => ({
              active: { ...running, cancelling: false, cancelError: { code: errorCode(error) } },
            }));
          },
        )
        // A cancel can lose to the final rename: the model is installed then,
        // whatever the cancel answered. A listing that fails changes nothing.
        .then(() => list().then(absorb, () => undefined));
    },
    [absorb, cancel, list, whileActive],
  );

  return { ...state, reload, start, cancel: cancelActive };
}
