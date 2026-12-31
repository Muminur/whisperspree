import { formatSize, recommendedModel, withCode } from "../../../lib/models";
import type { ModelDownloads } from "../../../lib/useModelDownload";
import { DownloadProgress } from "../../shared/DownloadProgress";

/** Whether the model the step offers is installed. */
export function speechModelInstalled(downloads: ModelDownloads): boolean {
  return recommendedModel(downloads.models ?? [])?.installed ?? false;
}

/**
 * FR-5.4 / T3.19 — the explicit speech-model download. Nothing is fetched
 * before the button is pressed, and the step can be skipped.
 */
export function ModelStep({
  downloads,
  skipped,
  onSkip,
}: {
  downloads: ModelDownloads;
  skipped: boolean;
  onSkip: () => void;
}) {
  const { models, listError, active, failed } = downloads;
  const model = recommendedModel(models ?? []);
  const installed = model?.installed ?? false;

  return (
    <section aria-label="Speech model" className="space-y-3 rounded-lg border p-3">
      <h2 className="font-medium">Download speech model</h2>
      {listError ? (
        <div className="flex items-center gap-3 text-sm">
          <p role="alert">{withCode("Speech models could not be listed", listError.code)}</p>
          <button type="button" onClick={() => void downloads.reload()}>Try again</button>
        </div>
      ) : models === null ? (
        <p className="text-xs text-slate-500">Checking speech models…</p>
      ) : !model ? (
        <p className="text-sm">No speech model is available to download.</p>
      ) : installed ? (
        <p className="text-sm">Speech model installed.</p>
      ) : active ? (
        <div className="space-y-2">
          <DownloadProgress label="Speech model download progress" download={active} />
          <button type="button" onClick={() => downloads.cancel(active.id)}>Cancel download</button>
          {active.cancelError && <p role="alert">{withCode("Could not cancel", active.cancelError.code)}</p>}
        </div>
      ) : (
        <div className="space-y-2">
          <p className="text-xs text-slate-500">
            {model.label}, about {formatSize(model.sizeBytes)}. Speech is recognized on-device with this model.
            Nothing is downloaded until you press the button.
          </p>
          {failed && <p role="alert">{withCode("Download failed", failed.code)}</p>}
          <button type="button" onClick={() => downloads.start(model.id)}>
            {failed ? "Retry download" : "Download speech model"}
          </button>
        </div>
      )}
      {!installed && !active && (
        skipped
          ? <p className="text-xs text-slate-500">Dictation will report the missing speech model until one is downloaded in Settings.</p>
          : <button type="button" onClick={onSkip}>Skip for now</button>
      )}
    </section>
  );
}
