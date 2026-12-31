import type { ActiveDownload } from "../../lib/useModelDownload";

/** The bar and its reading for a running model download. */
export function DownloadProgress({ label, download }: { label: string; download: ActiveDownload }) {
  const { percent, finishing } = download;
  // A download adopted from the backend has no reading until its next
  // progress event: a bar without a value is indeterminate.
  const reading = percent === null ? {} : { "aria-valuenow": percent, value: percent };
  return (
    <div className="flex items-center gap-2">
      <progress
        aria-label={label}
        aria-valuemin={0}
        aria-valuemax={100}
        max={100}
        className="h-2 min-w-0 flex-1"
        {...reading}
      />
      {/* All bytes arrived; the backend is still verifying and unpacking. */}
      <span className="text-xs tabular-nums">
        {finishing ? "Finishing…" : percent === null ? "Downloading…" : `${percent}%`}
      </span>
    </div>
  );
}
