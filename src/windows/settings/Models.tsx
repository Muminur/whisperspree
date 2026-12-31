// T3.19 — speech-model management panel (FR-1.2): what is installed, explicit
// downloads with progress, cancel and delete. Nothing downloads on its own.

import { useEffect, useId, useRef, useState } from "react";

import { deleteModel, type ModelInfo } from "../../lib/ipc";
import {
  errorCode,
  formatSize,
  languageName,
  recommendedModel,
  SPEECH_ENGINES,
  withCode,
} from "../../lib/models";
import {
  useModelDownload,
  type Failure,
  type ModelDownloadOptions,
  type ModelDownloads,
} from "../../lib/useModelDownload";
import { DownloadProgress } from "../shared/DownloadProgress";

const BUTTON = "rounded border px-2 py-1 text-xs disabled:opacity-50";

/** The panel on its own download flow. */
export function Models({
  remove,
  ...options
}: ModelDownloadOptions & { remove?: (id: string) => Promise<void> }) {
  return <ModelsPanel downloads={useModelDownload(options)} remove={remove} />;
}

/** The panel over a download flow its host also uses (Settings). */
export function ModelsPanel({
  downloads,
  remove = deleteModel,
}: {
  downloads: ModelDownloads;
  remove?: (id: string) => Promise<void>;
}) {
  const headingId = useId();
  // The model whose delete is waiting for confirmation, and the last refusal.
  const [confirming, setConfirming] = useState<string | null>(null);
  const [deleteError, setDeleteError] = useState<(Failure & { id: string }) | null>(null);
  const { listError, reload } = downloads;
  const models = downloads.models ?? [];
  const recommended = recommendedModel(models);

  const confirmDelete = (id: string) => {
    setConfirming(null);
    setDeleteError(null);
    remove(id).then(reload, (error: unknown) => setDeleteError({ id, code: errorCode(error) }));
  };

  return (
    <section aria-labelledby={headingId} className="mt-6 space-y-4 text-sm">
      <h2 id={headingId} className="text-base font-semibold">Speech models</h2>
      {listError ? (
        <div className="flex items-center gap-3">
          <p role="alert" className="text-red-400">{withCode("Models could not be listed", listError.code)}</p>
          <button type="button" className={BUTTON} onClick={() => void reload()}>Try again</button>
        </div>
      ) : (
        SPEECH_ENGINES.map(({ engine, name }) => {
          const rows = models.filter((model) => model.engine === engine);
          if (rows.length === 0) return null;
          return (
            <div key={engine} role="group" aria-label={name} className="space-y-2">
              <h3 className="font-medium">{name}</h3>
              <ul className="space-y-2">
                {rows.map((model) => (
                  <ModelRow
                    key={model.id}
                    model={model}
                    recommended={model === recommended}
                    downloads={downloads}
                    confirming={confirming === model.id}
                    deleteError={deleteError?.id === model.id ? deleteError : null}
                    onAskDelete={() => setConfirming(model.id)}
                    onKeep={() => setConfirming(null)}
                    onConfirmDelete={() => confirmDelete(model.id)}
                  />
                ))}
              </ul>
            </div>
          );
        })
      )}
    </section>
  );
}

function ModelRow({
  model,
  recommended,
  downloads,
  confirming,
  deleteError,
  onAskDelete,
  onKeep,
  onConfirmDelete,
}: {
  model: ModelInfo;
  recommended: boolean;
  downloads: ModelDownloads;
  confirming: boolean;
  deleteError: Failure | null;
  onAskDelete: () => void;
  onKeep: () => void;
  onConfirmDelete: () => void;
}) {
  const { id, label } = model;
  const download = downloads.active?.id === id ? downloads.active : null;
  const failed = downloads.failed?.id === id ? downloads.failed : null;

  // The delete confirmation swaps the buttons under the keyboard: Delete goes
  // when it opens, its own buttons go when it closes, and a delete that went
  // through replaces Delete with Download. Focus follows each swap.
  const rowRef = useRef<HTMLLIElement>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);
  /** The one button the row offers outside the confirmation. */
  const actionRef = useRef<HTMLButtonElement>(null);
  const focusOwed = useRef<"confirm" | "action" | "afterDelete" | null>(null);
  useEffect(() => {
    const owed = focusOwed.current;
    if (owed === null) return;
    if (owed === "confirm") {
      confirmRef.current?.focus();
      focusOwed.current = null;
      return;
    }
    const focused = document.activeElement;
    if (focused === null || focused === document.body) {
      // The focused button is gone. A disabled one cannot take the focus.
      const action = actionRef.current;
      (action && !action.disabled ? action : rowRef.current)?.focus();
    } else if (!rowRef.current?.contains(focused)) {
      // The user has moved on; leave the focus there.
      focusOwed.current = null;
    }
    // A delete swaps the buttons once more when it settles.
    if (owed === "action" || !model.installed || deleteError) focusOwed.current = null;
  });
  const moveFocus = (to: NonNullable<typeof focusOwed.current>, then: () => void) => () => {
    focusOwed.current = to;
    then();
  };

  return (
    <li ref={rowRef} tabIndex={-1} aria-label={label} className="space-y-2 rounded-lg border p-3">
      <div className="flex items-center justify-between gap-3">
        <div className="min-w-0">
          <p className="flex items-center gap-2 font-medium">
            <span>{label}</span>
            {recommended && <span className="rounded-full border px-2 text-xs font-normal">Recommended</span>}
          </p>
          <p className="text-xs text-slate-500">
            <span>{formatSize(model.sizeBytes)}</span>
            {model.languages.length > 0 && <span> · {model.languages.map(languageName).join(", ")}</span>}
          </p>
        </div>
        <div className="flex flex-none items-center gap-2">
          <span className="text-xs">{model.installed ? "Installed" : "Not installed"}</span>
          {download ? (
            <button ref={actionRef} type="button" className={BUTTON} onClick={() => downloads.cancel(id)}>
              Cancel download of {label}
            </button>
          ) : model.installed ? (
            !confirming && (
              <button ref={actionRef} type="button" className={BUTTON} onClick={moveFocus("confirm", onAskDelete)}>
                Delete {label}
              </button>
            )
          ) : (
            // One download at a time: a failure event names no model.
            <button
              ref={actionRef}
              type="button"
              className={BUTTON}
              disabled={downloads.active !== null}
              onClick={() => downloads.start(id)}
            >
              {failed ? "Retry download of " : "Download "}{label}
            </button>
          )}
        </div>
      </div>
      {download && <DownloadProgress label={`Download progress for ${label}`} download={download} />}
      {download?.cancelError && (
        <p role="alert" className="text-xs text-red-400">{withCode("Could not cancel", download.cancelError.code)}</p>
      )}
      {failed && <p role="alert" className="text-xs text-red-400">{withCode("Download failed", failed.code)}</p>}
      {confirming && (
        <div className="flex items-center gap-2 text-xs">
          <span>Delete {label}?</span>
          <button ref={confirmRef} type="button" className={BUTTON} onClick={moveFocus("afterDelete", onConfirmDelete)}>
            Confirm delete
          </button>
          <button type="button" className={BUTTON} onClick={moveFocus("action", onKeep)}>Keep model</button>
        </div>
      )}
      {deleteError && <p role="alert" className="text-xs text-red-400">{withCode("Delete failed", deleteError.code)}</p>}
    </li>
  );
}
