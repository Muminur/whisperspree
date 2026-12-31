import type { ActiveDownload } from "../../lib/useModelDownload";

/** The bar and its reading for a running model download. */
export function DownloadProgress({ label, download }: { label: string; download: ActiveDownload }) {
  return (
    <div className="flex items-center gap-2">
      <progress
        aria-label={label}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={download.percent}
        max={100}
        value={download.percent}
        className="h-2 min-w-0 flex-1"
      />
      {/* All bytes arrived; the backend is still verifying and unpacking. */}
      <span className="text-xs tabular-nums">{download.finishing ? "Finishing…" : `${download.percent}%`}</span>
    </div>
  );
}
