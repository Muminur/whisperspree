// T2.4 — floating HUD view (PRD FR-5.2).
//
// The native window's transparent/non-activating/always-on-top characteristics
// are intentionally owned by `tauri.conf.json`.  This file owns only the
// event-driven React view, keeping it deterministic and testable in jsdom.

import { listen, type Event } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { useCallback, useEffect, useRef, useState } from "react";

import type {
  AppErrorPayload,
  AudioLevelPayload,
  InjectDonePayload,
  LanguageDetectedPayload,
  PostprocessDonePayload,
  SessionStatePayload,
  TranscriptPartialPayload,
} from "../../lib/ipc";
import { getSettings } from "../../lib/ipc";
import { LevelMeter } from "./LevelMeter";
import { QuickMenu } from "./QuickMenu";
import { Ticker } from "./Ticker";
// FR-5.2 click-through toggle rides Tauri's built-in window API.

const IDLE_HIDE_MS = 1_500;
const NOTICE_HIDE_MS = 4_000;

// Headless-safe wrapper: outside a real Tauri webview there is no window
// metadata, so the FR-5.2 cursor toggle degrades to a no-op.
function syncHudClickThrough(ignore: boolean) {
  try {
    // The ACL can reject the call; that must not become an unhandled rejection.
    void getCurrentWindow().setIgnoreCursorEvents(ignore).catch(() => undefined);
  } catch {
    // No Tauri runtime (tests / plain browser).
  }
}

function syncNativeHudVisibility(visible: boolean) {
  try {
    const operation = visible ? getCurrentWindow().show() : getCurrentWindow().hide();
    void operation.catch(() => undefined);
  } catch {
    // Vite/RTL runs do not have Tauri's webview runtime.
  }
}

export type HudView =
  | { kind: "idle" }
  | {
      kind: "listening";
      level: number;
      partial: string;
      engine?: string;
      language?: string;
      translation?: string;
    }
  | { kind: "processing" }
  | { kind: "injecting" }
  | { kind: "error"; code: string }
  | { kind: "notice"; message: string; fallback?: boolean };

/** Retain the beginning and end of ASR partials without making the pill grow. */
export { middleEllipsize } from "./Ticker";

function EngineBadge({ engine }: { engine?: string }) {
  if (!engine) return null;
  const isCloud = engine === "cloud" || engine === "deepgram";
  return <span className="hud-badge" title={isCloud ? "Cloud engine" : "Local engine"}>{isCloud ? "☁" : "⌂"}</span>;
}

export function Hud({ view, quickMenuAvailable = false }: { view: HudView; quickMenuAvailable?: boolean }) {
  const [quickMenu, setQuickMenu] = useState(false);
  // Actions for the last injection; never offered over a new dictation.
  const actionsOffered = quickMenuAvailable && (view.kind === "injecting" || view.kind === "idle");
  const canOpenQuickMenu = view.kind === "injecting" || actionsOffered;

  useEffect(() => {
    if (!canOpenQuickMenu) setQuickMenu(false);
  }, [canOpenQuickMenu]);

  // FR-5.2 click-through: swallow all cursor events except while there is a
  // quick menu to reach, using Tauri's window API directly (no §9.1 command).
  // A window ignoring cursor events never receives mouseenter, so it has to be
  // interactive before the pointer arrives, not only once the menu is open.
  const interactive = actionsOffered || quickMenu;
  useEffect(() => {
    syncHudClickThrough(!interactive);
  }, [interactive]);

  return (
    <div
      data-testid="hud-pill"
      className="hud-pill"
      onMouseEnter={() => canOpenQuickMenu && setQuickMenu(true)}
      onMouseLeave={() => setQuickMenu(false)}
    >
      {view.kind === "idle" && <div role="status" aria-label="Idle" className="hud-status">Ready</div>}

      {view.kind === "listening" && (
        <div role="status" aria-label="Listening" className="hud-listening">
          <span className="hud-listening-dot" aria-hidden="true" />
          <LevelMeter level={view.level} />
          <Ticker text={view.partial} />
          <EngineBadge engine={view.engine} />
          {view.language && <span className="hud-badge">{view.language.toUpperCase()} ▸</span>}
          {view.translation && <span className="hud-badge">→{view.translation.toUpperCase()}</span>}
        </div>
      )}

      {view.kind === "processing" && (
        <div role="status" aria-label="Processing" className="hud-status">
          <span data-testid="hud-spinner" className="hud-spinner" aria-hidden="true" /> polishing…
        </div>
      )}

      {view.kind === "injecting" && <div role="status" aria-label="Injecting" className="hud-status">✓</div>}

      {view.kind === "error" && <div role="alert" className="hud-error">{view.code}</div>}

      {view.kind === "notice" && (
        <div role="status" aria-label="Notice" className="hud-status">
          {view.message} {view.fallback && <span className="hud-badge">raw+</span>}
        </div>
      )}

      <QuickMenu visible={quickMenu} />
    </div>
  );
}

/** Applies the FR-5.2 idle/notice timeout policy around the visual HUD. */
export function HudWindow({ view, quickMenuAvailable = false }: { view: HudView; quickMenuAvailable?: boolean }) {
  const [visible, setVisible] = useState(view.kind !== "idle");
  // An idle HUD stays hidden until there has been something to show. Only a
  // shown view sets this, so StrictMode's effect replay cannot consume it.
  const hasShown = useRef(false);
  // Level and partial ticks replace `view` 20 times a second and must not
  // re-run the timeout policy; a new notice must, to restart its timeout.
  const notice = view.kind === "notice" ? view : undefined;

  useEffect(() => {
    if (view.kind === "idle" && !hasShown.current) return;
    hasShown.current = true;
    setVisible(true);
    if (view.kind !== "idle" && view.kind !== "notice") return;

    const timeout = window.setTimeout(
      () => setVisible(false),
      view.kind === "notice" || quickMenuAvailable ? NOTICE_HIDE_MS : IDLE_HIDE_MS,
    );
    return () => window.clearTimeout(timeout);
  }, [view.kind, notice, quickMenuAvailable]);

  // The HUD is intentionally created hidden in tauri.conf.json. Sync native
  // visibility with React only when it changes, without ever focusing it.
  useEffect(() => {
    syncNativeHudVisibility(visible);
  }, [visible]);

  return (
    <div data-testid="hud-window" className="hud-window" hidden={!visible} aria-hidden={!visible}>
      <Hud view={view} quickMenuAvailable={quickMenuAvailable} />
    </div>
  );
}

/** What a listening view shows, as last reported by settings and §9.2 events. */
type LiveValues = {
  level: number;
  partial: string;
  engine?: string;
  language?: string;
  translation?: string;
};

/**
 * Subscribe the Tauri HUD window to §9.2 events.  The optional listener keeps
 * the pure `HudWindow` usable in browser tests and the forthcoming mock-IPC
 * harness, while production uses Tauri's native event transport.
 */
export function HudEventWindow({ eventListener = listen }: { eventListener?: typeof listen }) {
  const [view, setView] = useState<HudView>({ kind: "idle" });
  const [quickMenuAvailable, setQuickMenuAvailable] = useState(false);
  // Handlers are subscribed once, so they read these at event time; render
  // state captured by their closures would stay at its mount value.
  const live = useRef<LiveValues>({ level: 0, partial: "" });
  const liveSessionId = useRef<string>();
  // True while an `app:error` code is on screen with its timer running.
  const errorActive = useRef(false);
  // True while the latest `session:state` says the mic is being listened to.
  const sessionListening = useRef(false);
  const noticeActive = useRef(false);
  const noticeSessionId = useRef<string>();
  const errorTimer = useRef<number>();
  const noticeTimer = useRef<number>();
  const quickMenuTimer = useRef<number>();

  // Record a live value and, while listening, reflect it in the view.
  const updateLive = useCallback((patch: Partial<LiveValues>) => {
    Object.assign(live.current, patch);
    setView((current) => current.kind === "listening" ? { ...current, ...patch } : current);
  }, []);

  useEffect(() => {
    let active = true;
    void getSettings()
      .then((settings) => {
        if (active && settings.translation.enabled) {
          updateLive({ translation: settings.translation.targetLanguage });
        }
      })
      // A mock/browser HUD can render without a Tauri command bridge.
      .catch(() => undefined);
    return () => { active = false; };
  }, [updateLive]);

  useEffect(() => {
    let active = true;
    const unlisten: Array<() => void> = [];
    const subscribe = <Payload,>(name: string, handler: (payload: Payload) => void) => {
      void eventListener<Payload>(name, (event: Event<Payload>) => handler(event.payload))
        .then((dispose) => {
          if (active) unlisten.push(dispose);
          else dispose();
        })
        // A direct browser load has no Tauri transport. Keep the inert HUD
        // rather than turning an unavailable IPC bridge into a visible error.
        .catch(() => undefined);
    };

    // Call before showing anything that supersedes an error, so the error's
    // timer cannot overwrite that newer view later.
    const dismissError = () => {
      errorActive.current = false;
      window.clearTimeout(errorTimer.current);
    };
    const listeningView = (): HudView => ({ kind: "listening", ...live.current });

    subscribe<SessionStatePayload>("session:state", ({ state, engine: nextEngine, notice, sessionId }) => {
      sessionListening.current = state === "listening" && !notice;
      // States other than listening report "unknown", which is no recognizer.
      if (nextEngine && nextEngine !== "unknown") live.current.engine = nextEngine;
      if (notice) {
        dismissError();
        noticeActive.current = true;
        noticeSessionId.current = sessionId;
        setView({ kind: "notice", message: notice });
        if (noticeTimer.current !== undefined) window.clearTimeout(noticeTimer.current);
        noticeTimer.current = window.setTimeout(() => { noticeActive.current = false; }, NOTICE_HIDE_MS);
      }
      else if (state === "listening") {
        dismissError();
        noticeActive.current = false;
        noticeSessionId.current = undefined;
        if (noticeTimer.current !== undefined) window.clearTimeout(noticeTimer.current);
        if (liveSessionId.current !== sessionId) {
          liveSessionId.current = sessionId;
          Object.assign(live.current, { level: 0, partial: "", language: undefined });
        }
        setView(listeningView());
      }
      else if (noticeActive.current && noticeSessionId.current === sessionId) return;
      // A dead session's trailing idle must not wipe its own failure code.
      else if (state === "idle" || state === "cancelled") {
        if (!errorActive.current) setView({ kind: "idle" });
      }
      // The specific app:error code beats the generic session one.
      else if (state === "error") {
        if (!errorActive.current) setView({ kind: "error", code: "SESSION" });
      }
      else {
        dismissError();
        setView({ kind: state === "injecting" ? "injecting" : "processing" });
      }
    });
    subscribe<AudioLevelPayload>("audio:level", ({ rms, peak }) => {
      updateLive({ level: Math.max(0, Math.min(1, Math.max(rms, peak))) });
    });
    subscribe<TranscriptPartialPayload>("transcript:partial", ({ text }) => {
      updateLive({ partial: text });
    });
    subscribe<LanguageDetectedPayload>("language:detected", ({ code }) => {
      updateLive({ language: code });
    });
    subscribe<PostprocessDonePayload>("postprocess:done", ({ fallbackUsed }) => {
      if (!fallbackUsed) return;
      dismissError();
      setView({ kind: "notice", message: "Offline cleanup applied", fallback: true });
    });
    subscribe<InjectDonePayload>("inject:done", () => {
      dismissError();
      setView({ kind: "injecting" });
      setQuickMenuAvailable(true);
      // Each injection gets the full window, not the rest of the previous one.
      window.clearTimeout(quickMenuTimer.current);
      quickMenuTimer.current = window.setTimeout(() => setQuickMenuAvailable(false), NOTICE_HIDE_MS);
    });
    subscribe<AppErrorPayload>("app:error", ({ code }) => {
      dismissError();
      errorActive.current = true;
      setView({ kind: "error", code });
      errorTimer.current = window.setTimeout(() => {
        errorActive.current = false;
        // Only a session that is still listening goes back to listening.
        setView(sessionListening.current ? listeningView() : { kind: "idle" });
      }, NOTICE_HIDE_MS);
    });

    return () => {
      active = false;
      unlisten.forEach((dispose) => dispose());
      // Nothing this subscription scheduled may outlive it, nor may the state
      // those timers would have cleared.
      dismissError();
      noticeActive.current = false;
      window.clearTimeout(noticeTimer.current);
      window.clearTimeout(quickMenuTimer.current);
      setQuickMenuAvailable(false);
    };
  // Listener identity is deliberately a dependency: test adapters may change.
  }, [eventListener, updateLive]);

  return <HudWindow view={view} quickMenuAvailable={quickMenuAvailable} />;
}
