import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Windows } from "./windows";
import "./styles.css";

const e2eParams = new URLSearchParams(window.location.search);

/**
 * Resolve the current Tauri window label (e.g. "hud", "settings", "main").
 *
 * Order: explicit `?window=` override (E2E harness) → Tauri runtime → `main`.
 */
function resolveWindowLabel(): string {
  const overridden = e2eParams.get("window");
  if (overridden) return overridden;
  try {
    return getCurrentWindow().label;
  } catch {
    return "main";
  }
}

async function start() {
  // E2E-2: `?e2e=1` pages run against the mock IPC adapter instead of a real
  // Tauri runtime (CLAUDE.md §5). It must be in place before the first render:
  // mount effects call the IPC at once and swallow their failures.
  if (e2eParams.has("e2e")) {
    const { installIpcMock } = await import("./lib/ipc.mock");
    installIpcMock();
  }
  createRoot(document.getElementById("root")!).render(
    <StrictMode>
      <Windows label={resolveWindowLabel()} />
    </StrictMode>,
  );
}

void start();
