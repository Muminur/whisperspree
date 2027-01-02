// T2.4 — HUD visual feedback tests (PRD FR-5.2 / AC-5.2).
//
// These tests are deliberately presentation-focused: the Rust event emitter is
// already contract-tested in T0.5, while this suite proves its payloads have a
// useful, accessible visual representation in the HUD.

import { StrictMode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { Hud, HudEventWindow, HudWindow, middleEllipsize } from "./hud";

const getSettings = vi.hoisted(() => vi.fn());
vi.mock("../lib/ipc", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/ipc")>()),
  getSettings,
}));

// Without a Tauri runtime the settings call rejects; tests override as needed.
beforeEach(() => {
  getSettings.mockReset().mockRejectedValue(new Error("no Tauri runtime"));
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

/** Render the event-driven HUD over an in-memory §9.2 transport. */
function renderEventHud() {
  const listeners = new Map<string, (payload: unknown) => void>();
  const eventListener = async <T,>(name: string, handler: (event: { payload: T }) => void) => {
    listeners.set(name, (payload) => handler({ payload: payload as T }));
    return () => listeners.delete(name);
  };
  const utils = render(<HudEventWindow eventListener={eventListener as never} />);
  const emit = (name: string, payload: unknown) => listeners.get(name)?.(payload);
  return { ...utils, emit };
}

describe("HUD (FR-5.2)", () => {
  it("fr_5_2_listening_renders_a_12_bar_live_meter_partial_and_active_badges", () => {
    render(
      <Hud
        view={{
          kind: "listening",
          level: 0.72,
          partial: "dictating a detailed update for the product team",
          engine: "cloud",
          language: "de",
          translation: "en",
        }}
      />,
    );

    expect(screen.getByRole("status", { name: "Listening" })).toBeInTheDocument();
    expect(screen.getAllByTestId("hud-level-bar")).toHaveLength(12);
    expect(screen.getByTestId("hud-partial-ticker")).toHaveTextContent(
      "dictating a detailed update for the product team",
    );
    expect(screen.getByText("☁")).toBeInTheDocument();
    expect(screen.getByText("DE ▸")).toBeInTheDocument();
    expect(screen.getByText("→EN")).toBeInTheDocument();
  });

  it("fr_5_2_exposes_processing_and_injecting_feedback", () => {
    const { rerender } = render(<Hud view={{ kind: "processing" }} />);
    expect(screen.getByRole("status", { name: "Processing" })).toHaveTextContent("polishing…");
    expect(screen.getByTestId("hud-spinner")).toBeInTheDocument();

    rerender(<Hud view={{ kind: "injecting" }} />);
    expect(screen.getByRole("status", { name: "Injecting" })).toHaveTextContent("✓");
  });

  it("fr_5_2_exposes_error_and_notice_states_including_fallback_badge", () => {
    const { rerender } = render(<Hud view={{ kind: "error", code: "MIC-DEV" }} />);
    expect(screen.getByRole("alert")).toHaveTextContent("MIC-DEV");

    rerender(<Hud view={{ kind: "notice", message: "Used offline cleanup", fallback: true }} />);
    expect(screen.getByRole("status", { name: "Notice" })).toHaveTextContent("Used offline cleanup");
    expect(screen.getByText("raw+")).toBeInTheDocument();
  });

  it("fr_5_2_middle_ellipsizes_a_partial_ticker_to_the_last_sixty_characters", () => {
    const text = "one two three four five six seven eight nine ten eleven twelve thirteen fourteen";
    const rendered = middleEllipsize(text);

    expect(rendered).toContain("…");
    expect(rendered.length).toBeLessThanOrEqual(60);
    expect(rendered.startsWith("one")).toBe(true);
    expect(rendered.endsWith("fourteen")).toBe(true);
  });

  it("fr_5_2_post_injection_quick_menu_appears_on_hover_and_exposes_its_shell_actions", () => {
    render(<Hud view={{ kind: "injecting" }} />);
    fireEvent.mouseEnter(screen.getByTestId("hud-pill"));

    expect(screen.getByRole("menuitem", { name: "Copy raw" })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: "Transform" })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: "Open in History" })).toBeInTheDocument();
  });

  it("fr_5_2_hud_window_auto_hides_1_5_seconds_after_idle_and_notices_after_four_seconds", () => {
    vi.useFakeTimers();
    const { rerender } = render(<HudWindow view={{ kind: "listening", level: 0, partial: "" }} />);
    expect(screen.getByTestId("hud-window")).toBeVisible();

    rerender(<HudWindow view={{ kind: "idle" }} />);
    act(() => vi.advanceTimersByTime(1499));
    expect(screen.getByTestId("hud-window")).toBeVisible();
    act(() => vi.advanceTimersByTime(1));
    expect(screen.getByTestId("hud-window")).not.toBeVisible();

    rerender(<HudWindow view={{ kind: "idle" }} quickMenuAvailable />);
    fireEvent.mouseEnter(screen.getByTestId("hud-pill"));
    expect(screen.getByRole("menuitem", { name: "Copy raw" })).toBeInTheDocument();
    act(() => vi.advanceTimersByTime(1500));
    expect(screen.getByTestId("hud-window")).toBeVisible();
    act(() => vi.advanceTimersByTime(2500));
    expect(screen.getByTestId("hud-window")).not.toBeVisible();

    rerender(<HudWindow view={{ kind: "notice", message: "Secure field" }} />);
    expect(screen.getByTestId("hud-window")).toBeVisible();
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.getByTestId("hud-window")).not.toBeVisible();
  });

  it("fr_5_2_an_idle_hud_starts_hidden_even_when_strict_mode_replays_effects", () => {
    render(<StrictMode><HudWindow view={{ kind: "idle" }} /></StrictMode>);
    expect(screen.getByTestId("hud-window")).not.toBeVisible();
  });

  it("fr_1_1_silence_only_session_state_surfaces_the_required_notice", async () => {
    const listeners = new Map<string, (payload: unknown) => void>();
    const eventListener = async <T,>(name: string, handler: (event: { payload: T }) => void) => {
      listeners.set(name, (payload) => handler({ payload: payload as T }));
      return () => listeners.delete(name);
    };
    render(<HudEventWindow eventListener={eventListener as never} />);
    await act(async () => {
      listeners.get("session:state")?.({
        state: "cancelled",
        sessionId: "session-1",
        notice: "Didn't catch anything",
      });
    });
    expect(screen.getByRole("status", { name: "Notice" })).toHaveTextContent("Didn't catch anything");
    await act(async () => {
      listeners.get("session:state")?.({ state: "post_processing", sessionId: "session-1" });
      listeners.get("session:state")?.({ state: "idle", sessionId: "session-1" });
    });
    expect(screen.getByRole("status", { name: "Notice" })).toHaveTextContent("Didn't catch anything");
    await act(async () => {
      listeners.get("session:state")?.({ state: "listening", sessionId: "session-2" });
    });
    expect(screen.getByRole("status", { name: "Listening" })).toBeInTheDocument();
  });

  it("fr_1_1_error_lifecycle_survives_idle_until_the_four_second_timeout", async () => {
    vi.useFakeTimers();
    const listeners = new Map<string, (payload: unknown) => void>();
    const eventListener = async <T,>(name: string, handler: (event: { payload: T }) => void) => {
      listeners.set(name, (payload) => handler({ payload: payload as T }));
      return () => listeners.delete(name);
    };
    render(<HudEventWindow eventListener={eventListener as never} />);
    await act(async () => {
      listeners.get("app:error")?.({ code: "MIC-DEV" });
      listeners.get("session:state")?.({ state: "idle", sessionId: "session-1" });
    });
    expect(screen.getByRole("alert")).toHaveTextContent("MIC-DEV");
    act(() => vi.advanceTimersByTime(3000));
    await act(async () => {
      listeners.get("app:error")?.({ code: "ASR-LOAD" });
    });
    expect(screen.getByRole("alert")).toHaveTextContent("ASR-LOAD");
    act(() => vi.advanceTimersByTime(3999));
    expect(screen.getByRole("alert")).toHaveTextContent("ASR-LOAD");
    act(() => vi.advanceTimersByTime(1));
    expect(screen.getByRole("status", { name: "Idle" })).toBeInTheDocument();
  });

  it("fr_1_1_recoverable_asr_error_returns_to_listening_after_timeout", async () => {
    vi.useFakeTimers();
    const listeners = new Map<string, (payload: unknown) => void>();
    const eventListener = async <T,>(name: string, handler: (event: { payload: T }) => void) => {
      listeners.set(name, (payload) => handler({ payload: payload as T }));
      return () => listeners.delete(name);
    };
    render(<HudEventWindow eventListener={eventListener as never} />);
    await act(async () => {
      listeners.get("session:state")?.({ state: "listening", sessionId: "session-1", engine: "local" });
      listeners.get("app:error")?.({ code: "ASR-SLOW", recoverable: true });
    });
    expect(screen.getByRole("alert")).toHaveTextContent("ASR-SLOW");
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.getByRole("status", { name: "Listening" })).toBeInTheDocument();
    await act(async () => {
      listeners.get("audio:level")?.({ rms: 0.7, peak: 0.8 });
      listeners.get("transcript:partial")?.({ text: "still speaking" });
    });
    expect(screen.getByRole("status", { name: "Listening" })).toHaveTextContent("still speaking");
  });

  it("fr_1_1_recoverable_error_does_not_resurrect_a_finished_session", async () => {
    vi.useFakeTimers();
    const listeners = new Map<string, (payload: unknown) => void>();
    const eventListener = async <T,>(name: string, handler: (event: { payload: T }) => void) => {
      listeners.set(name, (payload) => handler({ payload: payload as T }));
      return () => listeners.delete(name);
    };
    render(<HudEventWindow eventListener={eventListener as never} />);
    await act(async () => {
      listeners.get("session:state")?.({ state: "listening", sessionId: "session-1" });
      listeners.get("app:error")?.({ code: "ASR-SLOW", recoverable: true });
      listeners.get("session:state")?.({ state: "post_processing", sessionId: "session-1" });
      listeners.get("session:state")?.({ state: "idle", sessionId: "session-1" });
    });
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.getByRole("status", { name: "Idle", hidden: true })).toBeInTheDocument();
  });
});

// Payloads and ordering as the Rust pipeline emits them: `emit_start_failure`
// and the capture/service failure paths send state error → app:error → state
// idle for one session; a failed model download sends app:error alone.
describe("HUD error lifecycle (FR-1.1 / §9.2)", () => {
  const micDev = { code: "MIC-DEV", message: "no input device", recoverable: true };

  it("fr_1_1_start_failure_keeps_its_code_for_four_seconds_through_the_trailing_idle", async () => {
    vi.useFakeTimers();
    const { emit } = renderEventHud();
    await act(async () => {
      emit("session:state", { state: "error", sessionId: "s1", engine: "unknown" });
      emit("app:error", micDev);
      emit("session:state", { state: "idle", sessionId: "s1", engine: "unknown" });
    });
    expect(screen.getByRole("alert")).toHaveTextContent("MIC-DEV");
    act(() => vi.advanceTimersByTime(3999));
    expect(screen.getByRole("alert")).toHaveTextContent("MIC-DEV");
    act(() => vi.advanceTimersByTime(1));
    expect(screen.getByRole("status", { name: "Idle" })).toBeInTheDocument();
  });

  it("fr_1_1_capture_failure_mid_dictation_shows_the_code_then_returns_to_idle", async () => {
    vi.useFakeTimers();
    const { emit } = renderEventHud();
    await act(async () => {
      emit("session:state", { state: "listening", sessionId: "s1", engine: "local" });
      emit("session:state", { state: "error", sessionId: "s1", engine: "unknown" });
      emit("app:error", micDev);
      emit("session:state", { state: "idle", sessionId: "s1", engine: "unknown" });
    });
    expect(screen.getByRole("alert")).toHaveTextContent("MIC-DEV");
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.queryByRole("status", { name: "Listening", hidden: true })).toBeNull();
    expect(screen.getByRole("status", { name: "Idle" })).toBeInTheDocument();
  });

  it("fr_1_1_recoverable_error_without_a_live_session_never_fakes_listening", async () => {
    vi.useFakeTimers();
    const { emit } = renderEventHud();
    await act(async () => {
      emit("app:error", { code: "NET-STREAM", message: "download failed", recoverable: true });
    });
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.queryByRole("status", { name: "Listening", hidden: true })).toBeNull();
    expect(screen.getByRole("status", { name: "Idle" })).toBeInTheDocument();
  });

  it("fr_1_1_error_is_dismissed_on_time_even_when_another_session_has_reported", async () => {
    vi.useFakeTimers();
    const { emit } = renderEventHud();
    await act(async () => {
      emit("session:state", { state: "listening", sessionId: "s1" });
      emit("session:state", { state: "idle", sessionId: "s1" });
      emit("app:error", { code: "DB-IO", message: "write failed", recoverable: true });
      emit("session:state", { state: "idle", sessionId: "s2" });
    });
    expect(screen.getByRole("alert")).toHaveTextContent("DB-IO");
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.queryByRole("alert", { hidden: true })).toBeNull();
  });

  it("fr_1_1_generic_session_error_state_does_not_replace_a_specific_code", async () => {
    const { emit } = renderEventHud();
    await act(async () => {
      emit("app:error", micDev);
      emit("session:state", { state: "error", sessionId: "s1" });
    });
    expect(screen.getByRole("alert")).toHaveTextContent("MIC-DEV");
  });

  it("fr_1_1_a_view_that_replaces_the_error_also_cancels_its_timer", async () => {
    vi.useFakeTimers();
    const { emit } = renderEventHud();
    await act(async () => {
      emit("app:error", { code: "LLM-TIMEOUT", message: "slow", recoverable: true });
      emit("postprocess:done", { fallbackUsed: true });
    });
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.getByRole("status", { name: "Notice", hidden: true })).toHaveTextContent(
      "Offline cleanup applied",
    );

    await act(async () => {
      emit("app:error", { code: "LLM-TIMEOUT", message: "slow", recoverable: true });
      emit("inject:done", { sessionId: "s1", method: "paste" });
    });
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.getByRole("status", { name: "Injecting", hidden: true })).toBeInTheDocument();
  });
});

// The §9.2 subscriptions are made once, so whatever they read (settings,
// engine, language, partial) must be current at event time, not at mount.
describe("HUD live session values (FR-5.2)", () => {
  const translatingTo = (targetLanguage: string) => ({
    translation: { enabled: true, targetLanguage },
  });

  it("fr_5_2_shows_the_translation_badge_from_loaded_settings", async () => {
    getSettings.mockResolvedValue(translatingTo("en"));
    const { emit } = renderEventHud();
    await act(async () => {});
    await act(async () => {
      emit("session:state", { state: "listening", sessionId: "s1", engine: "cloud" });
    });
    expect(screen.getByText("→EN")).toBeInTheDocument();
  });

  it("fr_5_2_adds_the_translation_badge_when_settings_arrive_mid_dictation", async () => {
    let load: (settings: unknown) => void = () => {};
    getSettings.mockReturnValue(new Promise((resolve) => { load = resolve; }));
    const { emit } = renderEventHud();
    await act(async () => { emit("session:state", { state: "listening", sessionId: "s1" }); });
    expect(screen.queryByText("→FR")).toBeNull();
    await act(async () => { load(translatingTo("fr")); });
    expect(screen.getByText("→FR")).toBeInTheDocument();
  });

  it("fr_5_2_keeps_level_partial_and_badges_when_an_error_returns_to_listening", async () => {
    vi.useFakeTimers();
    const { emit } = renderEventHud();
    await act(async () => {
      emit("session:state", { state: "listening", sessionId: "s1", engine: "cloud" });
      emit("audio:level", { rms: 0.5, peak: 1 });
      emit("transcript:partial", { sessionId: "s1", text: "hello" });
      emit("language:detected", { code: "de", confidence: 0.9 });
      emit("app:error", { code: "ASR-SLOW", message: "slow", recoverable: true });
    });
    act(() => vi.advanceTimersByTime(4000));
    expect(screen.getByTestId("hud-partial-ticker")).toHaveTextContent("hello");
    expect(screen.getByText("☁")).toBeInTheDocument();
    expect(screen.getByText("DE ▸")).toBeInTheDocument();
    for (const bar of screen.getAllByTestId("hud-level-bar")) {
      expect(bar).toHaveAttribute("data-active", "true");
    }
  });

  it("fr_1_1_cloud_fallback_keeps_the_partial_and_switches_the_badge", async () => {
    const { emit } = renderEventHud();
    await act(async () => {
      emit("session:state", { state: "listening", sessionId: "s1", engine: "cloud" });
      emit("transcript:partial", { sessionId: "s1", text: "half a sentence" });
      emit("session:state", { state: "finalizing", sessionId: "s1", engine: "unknown" });
      emit("session:state", { state: "listening", sessionId: "s1", engine: "local" });
    });
    expect(screen.getByTestId("hud-partial-ticker")).toHaveTextContent("half a sentence");
    expect(screen.getByText("⌂")).toBeInTheDocument();
  });

  // T3.19: TinyASR is the first local engine that sends partials. Its wire
  // value stays "local", and each partial carries the whole uncommitted text.
  it("fr_5_2_each_local_engine_partial_replaces_the_previous_one_in_the_ticker", async () => {
    const { emit } = renderEventHud();
    await act(async () => {
      emit("session:state", { state: "listening", sessionId: "s1", engine: "local" });
    });
    expect(screen.getByTitle("Local engine")).toHaveTextContent("⌂");
    expect(screen.getByTestId("hud-partial-ticker").textContent).toBe("");

    await act(async () => { emit("transcript:partial", { sessionId: "s1", text: "send the" }); });
    expect(screen.getByTestId("hud-partial-ticker").textContent).toBe("send the");

    await act(async () => { emit("transcript:partial", { sessionId: "s1", text: "report to Anna" }); });
    expect(screen.getByTestId("hud-partial-ticker").textContent).toBe("report to Anna");
    // A committed sentence empties the uncommitted text.
    await act(async () => { emit("transcript:partial", { sessionId: "s1", text: "" }); });
    expect(screen.getByTestId("hud-partial-ticker").textContent).toBe("");
    expect(screen.getByTitle("Local engine")).toBeInTheDocument();
  });

  it("fr_5_2_remembers_the_engine_and_starts_each_session_with_a_clean_ticker", async () => {
    const { emit } = renderEventHud();
    await act(async () => {
      emit("session:state", { state: "listening", sessionId: "s1", engine: "cloud" });
      emit("transcript:partial", { sessionId: "s1", text: "old words" });
      emit("language:detected", { code: "de", confidence: 0.9 });
      // Non-listening states report engine "unknown", which is no recognizer.
      emit("session:state", { state: "idle", sessionId: "s1", engine: "unknown" });
      emit("session:state", { state: "listening", sessionId: "s2" });
    });
    expect(screen.getByText("☁")).toBeInTheDocument();
    expect(screen.getByTestId("hud-partial-ticker")).not.toHaveTextContent("old words");
    expect(screen.queryByText("DE ▸")).toBeNull();
  });
});

describe("HUD timers (FR-5.2)", () => {
  it("fr_5_2_a_second_injection_gets_its_own_full_quick_menu_window", async () => {
    vi.useFakeTimers();
    const { emit } = renderEventHud();
    const inject = async (sessionId: string) => {
      await act(async () => { emit("inject:done", { sessionId, method: "paste" }); });
      await act(async () => { emit("session:state", { state: "idle", sessionId }); });
    };
    await inject("s1");
    await act(async () => { vi.advanceTimersByTime(3000); });
    await inject("s2");
    await act(async () => { vi.advanceTimersByTime(1500); });
    fireEvent.mouseEnter(screen.getByTestId("hud-pill"));
    expect(screen.getByRole("menuitem", { name: "Copy raw" })).toBeInTheDocument();

    await act(async () => { vi.advanceTimersByTime(2500); });
    expect(screen.queryByRole("menuitem", { name: "Copy raw", hidden: true })).toBeNull();
  });

  it("fr_5_2_unmounting_cancels_every_pending_hud_timer", async () => {
    vi.useFakeTimers();
    const { emit, unmount } = renderEventHud();
    await act(async () => {
      emit("session:state", { state: "cancelled", sessionId: "s1", notice: "Didn't catch anything" });
    });
    await act(async () => { emit("inject:done", { sessionId: "s1", method: "paste" }); });
    await act(async () => {
      emit("app:error", { code: "DB-IO", message: "write failed", recoverable: true });
    });
    unmount();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("fr_1_1_resubscribing_drops_the_pending_error_instead_of_pinning_it", async () => {
    const listeners = new Map<string, (payload: unknown) => void>();
    const transport = () =>
      (async <T,>(name: string, handler: (event: { payload: T }) => void) => {
        listeners.set(name, (payload) => handler({ payload: payload as T }));
        return () => undefined;
      }) as never;
    const { rerender } = render(<HudEventWindow eventListener={transport()} />);
    await act(async () => {
      listeners.get("app:error")?.({ code: "DB-IO", message: "write failed", recoverable: true });
    });
    rerender(<HudEventWindow eventListener={transport()} />);
    await act(async () => {
      listeners.get("session:state")?.({ state: "idle", sessionId: "s1" });
    });
    expect(screen.queryByRole("alert", { hidden: true })).toBeNull();
  });
});

// FR-5.2 click-through: the HUD window ignores cursor events except while the
// pointer is over its interactive quick menu. Tauri's built-in window API is
// used directly so the pinned §9.1 command surface stays untouched.
const { setIgnoreCursorEvents, show, hide } = vi.hoisted(() => ({
  setIgnoreCursorEvents: vi.fn().mockResolvedValue(undefined),
  show: vi.fn().mockResolvedValue(undefined),
  hide: vi.fn().mockResolvedValue(undefined),
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({ setIgnoreCursorEvents, show, hide }),
  __mockSetIgnoreCursorEvents: setIgnoreCursorEvents,
}));

/** A native window call the ACL refuses; `checks` asserts it was handled. */
const refusedCall = (checks: Array<() => void>) => () => {
  const rejection = Promise.reject(new Error("window call not allowed"));
  const handler = vi.spyOn(rejection, "catch");
  checks.push(() => expect(handler).toHaveBeenCalled());
  return rejection;
};

// The HUD window is created hidden and click-through is set natively: both are
// only reachable through these calls, each of which the ACL may reject.
describe("HUD native window calls (FR-5.2)", () => {
  it("fr_5_2_shows_the_native_window_for_a_session_and_hides_it_after_idle", () => {
    vi.useFakeTimers();
    const { rerender } = render(<HudWindow view={{ kind: "listening", level: 0, partial: "" }} />);
    expect(show).toHaveBeenCalled();

    hide.mockClear();
    rerender(<HudWindow view={{ kind: "idle" }} />);
    expect(hide).not.toHaveBeenCalled();
    act(() => vi.advanceTimersByTime(1500));
    expect(hide).toHaveBeenCalled();
  });

  it("fr_5_2_level_and_partial_ticks_never_repeat_native_window_calls", async () => {
    vi.useFakeTimers();
    show.mockClear();
    const { emit } = renderEventHud();
    await act(async () => { emit("session:state", { state: "listening", sessionId: "s1" }); });
    // One act per event, as each arrives in its own task in the webview.
    for (let tick = 1; tick <= 20; tick += 1) {
      await act(async () => { emit("audio:level", { rms: tick / 20, peak: tick / 20 }); });
    }
    await act(async () => { emit("transcript:partial", { sessionId: "s1", text: "hello" }); });
    expect(show).toHaveBeenCalledTimes(1);

    hide.mockClear();
    await act(async () => { emit("session:state", { state: "idle", sessionId: "s1" }); });
    await act(async () => { vi.advanceTimersByTime(1500); });
    expect(show).toHaveBeenCalledTimes(1);
    expect(hide).toHaveBeenCalledTimes(1);
  });

  it("fr_5_2_a_new_notice_restarts_the_four_second_timeout", () => {
    vi.useFakeTimers();
    const { rerender } = render(<HudWindow view={{ kind: "notice", message: "one" }} />);
    act(() => vi.advanceTimersByTime(3000));
    rerender(<HudWindow view={{ kind: "notice", message: "two" }} />);
    act(() => vi.advanceTimersByTime(3999));
    expect(screen.getByTestId("hud-window")).toBeVisible();
    act(() => vi.advanceTimersByTime(1));
    expect(screen.getByTestId("hud-window")).not.toBeVisible();
  });

  it("fr_5_2_handles_a_rejected_click_through_call", async () => {
    const checks: Array<() => void> = [];
    setIgnoreCursorEvents.mockImplementationOnce(refusedCall(checks));
    render(<Hud view={{ kind: "idle" }} />);
    await act(async () => {});
    expect(checks).toHaveLength(1);
    checks.forEach((check) => check());
  });

  it("fr_5_2_handles_rejected_show_and_hide_calls", async () => {
    const checks: Array<() => void> = [];
    show.mockImplementationOnce(refusedCall(checks));
    hide.mockImplementationOnce(refusedCall(checks));
    const { rerender } = render(<HudWindow view={{ kind: "idle" }} />);
    rerender(<HudWindow view={{ kind: "listening", level: 0, partial: "" }} />);
    await act(async () => {});
    expect(checks).toHaveLength(2);
    checks.forEach((check) => check());
  });
});

describe("HUD click-through (FR-5.2)", () => {
  // A window that ignores cursor events never receives mouseenter, so it must
  // already be interactive when the pointer arrives.
  it("fr_5_2_stays_interactive_while_post_injection_actions_are_offered", async () => {
    const { rerender } = render(<Hud view={{ kind: "injecting" }} quickMenuAvailable />);
    await act(async () => {});
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(false);

    rerender(<Hud view={{ kind: "idle" }} quickMenuAvailable />);
    fireEvent.mouseEnter(screen.getByTestId("hud-pill"));
    fireEvent.mouseLeave(screen.getByTestId("hud-pill"));
    await act(async () => {});
    // Leaving closes the menu but must not make it unreachable.
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(false);

    rerender(<Hud view={{ kind: "idle" }} />);
    await act(async () => {});
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(true);
  });

  it("fr_5_2_never_intercepts_the_cursor_while_dictating", async () => {
    render(<Hud view={{ kind: "listening", level: 0, partial: "" }} quickMenuAvailable />);
    fireEvent.mouseEnter(screen.getByTestId("hud-pill"));
    await act(async () => {});
    expect(screen.queryByRole("menu")).toBeNull();
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(true);
  });

  it("fr_5_2_becomes_interactive_after_inject_done_until_the_actions_expire", async () => {
    vi.useFakeTimers();
    const { emit } = renderEventHud();
    await act(async () => {
      emit("inject:done", { sessionId: "s1", method: "paste" });
      emit("session:state", { state: "idle", sessionId: "s1" });
    });
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(false);
    await act(async () => { vi.advanceTimersByTime(4000); });
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(true);
  });

  it("fr_5_2_ignores_cursor_events_by_default_and_releases_them_over_the_quick_menu", async () => {
    vi.useFakeTimers();
    const { rerender } = render(<Hud view={{ kind: "idle" }} />);
    await act(async () => {});
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(true);

    rerender(<Hud view={{ kind: "injecting" }} />);
    fireEvent.mouseEnter(screen.getByTestId("hud-pill"));
    expect(screen.getByRole("menuitem", { name: "Copy raw" })).toBeInTheDocument();
    await act(async () => {});
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(false);

    fireEvent.mouseLeave(screen.getByTestId("hud-pill"));
    await act(async () => {});
    expect(setIgnoreCursorEvents).toHaveBeenLastCalledWith(true);
  });
});
