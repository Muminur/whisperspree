import { getCurrentWindow } from "@tauri-apps/api/window";
import { useCallback, useEffect, useState } from "react";
import { checkPermissions, openPermissionPane, type PermissionSnapshot } from "../../lib/ipc";
import { useModelDownload } from "../../lib/useModelDownload";
import { ModelStep, speechModelInstalled } from "./steps/ModelStep";
import { PermissionStep, type PermissionKey } from "./steps/PermissionStep";

const steps: Array<{ key: PermissionKey; label: string; description: string }> = [
  { key: "microphone", label: "Microphone", description: "Capture speech only while dictation is active." },
  { key: "inputMonitoring", label: "Input Monitoring", description: "Listen for the global push-to-talk shortcut." },
  { key: "accessibility", label: "Accessibility", description: "Type into the focused application when permitted." },
];

// Headless-safe: outside a real Tauri webview there is no window to close.
function closeOnboardingWindow() {
  try {
    // The ACL can reject the call; that must not become an unhandled rejection.
    void getCurrentWindow().close().catch(() => undefined);
  } catch {
    // No Tauri runtime (tests / plain browser).
  }
}

export function OnboardingWindow({
  check = checkPermissions,
  open = openPermissionPane,
  onFinish = closeOnboardingWindow,
  recheckMs,
}: {
  check?: () => Promise<PermissionSnapshot>;
  open?: (kind: string) => Promise<void>;
  onFinish?: () => void;
  /** How often a finished model download is checked for being installed. */
  recheckMs?: number;
}) {
  const [permissions, setPermissions] = useState<PermissionSnapshot | null>(null);
  const [error, setError] = useState<string | null>(null);
  const downloads = useModelDownload({ recheckMs });
  const [modelSkipped, setModelSkipped] = useState(false);

  const refresh = useCallback(async () => {
    try {
      setPermissions(await check());
      setError(null);
    } catch {
      setError("Permissions could not be checked. Try again.");
    }
  }, [check]);

  useEffect(() => { void refresh(); }, [refresh]);

  return (
    <main data-testid="onboarding-content" className="mx-auto max-w-xl space-y-5 p-6">
      <header>
        <p className="text-xs uppercase tracking-widest text-slate-500">WhisperSpree</p>
        <h1 className="text-2xl font-semibold">Set up permissions</h1>
        <p className="mt-2 text-sm text-slate-600">Grant only the capabilities you want to use. You can change them later in System Settings.</p>
      </header>
      <section aria-label="Required permissions" className="space-y-3">
        {steps.map(({ key, label, description }) => {
          const state = permissions?.[key] ?? "undetermined";
          return (
            <PermissionStep
              key={key}
              permission={{ key, label, description }}
              state={state}
              onOpen={() => void open(key).catch(() => setError(`Could not open ${label} settings.`))}
            />
          );
        })}
      </section>
      {error && <p role="alert">{error}</p>}
      <button type="button" onClick={() => void refresh()}>Recheck permissions</button>
      <ModelStep downloads={downloads} skipped={modelSkipped} onSkip={() => setModelSkipped(true)} />
      <button
        type="button"
        disabled={!(modelSkipped || speechModelInstalled(downloads))}
        onClick={() => onFinish()}
      >
        Finish setup
      </button>
    </main>
  );
}
