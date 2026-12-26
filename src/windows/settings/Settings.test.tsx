// T3.2 — Settings mode selection (FR-1.1 dual-engine modes).
const updateSettings = vi.hoisted(() => vi.fn().mockResolvedValue({}));
const getSettings = vi.hoisted(() =>
  vi.fn().mockResolvedValue({
    version: 1,
    mode: "auto",
    hotkey: {},
    audio: {},
    asr: { cloudProvider: "deepgram" },
    postprocess: {},
    translation: {},
    context: {},
    injection: {},
    history: {},
    appearance: {},
  }),
);
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: unknown) =>
    cmd === "update_settings" ? updateSettings(args) : Promise.resolve({}),
}));
vi.mock("../../lib/ipc", async (orig) => ({
  ...(await orig()),
  getSettings,
  updateSettings: (patch: Partial<import("../../lib/ipc").Settings>) => updateSettings(patch),
}));

import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { Settings as SettingsValue } from "../../lib/ipc";
import { Settings } from "./Settings";

afterEach(() => {
  cleanup();
});

describe("Settings mode UI (FR-1.1 / T3.2)", () => {
  it("t3_2_renders_the_mode_selector_with_the_three_prd_modes", async () => {
    render(<Settings />);
    await waitFor(() => expect(screen.getByTestId("mode-select")).toHaveValue("auto"));
    for (const m of ["auto", "local", "cloud"]) {
      expect(screen.getByRole("option", { name: m })).toBeInTheDocument();
    }
  });

  it("t3_2_changing_the_mode_persists_via_update_settings", async () => {
    render(<Settings />);
    await waitFor(() => expect(screen.getByTestId("mode-select")).toHaveValue("auto"));
    fireEvent.change(screen.getByTestId("mode-select"), { target: { value: "cloud" } });
    await waitFor(() =>
      expect(updateSettings).toHaveBeenCalledWith(expect.objectContaining({ mode: "cloud" })),
    );
  });
});

describe("Settings mode persistence (FR-1.1 / T3.2)", () => {
  const load = async () => ({ mode: "auto" }) as SettingsValue;
  const saved = (mode: string) => ({ mode }) as SettingsValue;
  const choose = (mode: string) =>
    fireEvent.change(screen.getByTestId("mode-select"), { target: { value: mode } });

  async function renderLoaded(save: (patch: Partial<SettingsValue>) => Promise<SettingsValue>) {
    render(<Settings get={load} save={save} />);
    await act(async () => {});
  }

  it("t3_2_the_selector_matches_the_store_however_overlapping_writes_complete", async () => {
    let stored = "auto";
    const pending: Array<() => void> = [];
    const save = vi.fn(
      (patch: Partial<SettingsValue>) =>
        new Promise<SettingsValue>((resolve) => {
          pending.push(() => {
            stored = patch.mode!;
            resolve(saved(stored));
          });
        }),
    );
    await renderLoaded(save);
    choose("local");
    choose("cloud");
    await act(async () => {});
    // Release the newest outstanding write first, as a blocking pool may.
    while (pending.length > 0) await act(async () => pending.pop()!());

    expect(stored).toBe("cloud");
    expect(screen.getByTestId("mode-select")).toHaveValue("cloud");
  });

  it("t3_2_an_earlier_failed_save_never_overrides_a_later_choice", async () => {
    let failFirst: (reason: Error) => void = () => {};
    const save = vi
      .fn()
      .mockReturnValueOnce(new Promise<SettingsValue>((_, reject) => { failFirst = reject; }))
      .mockResolvedValueOnce(saved("cloud"));
    await renderLoaded(save);
    choose("local");
    choose("cloud");
    await act(async () => failFirst(new Error("io")));

    expect(save).toHaveBeenLastCalledWith({ mode: "cloud" });
    expect(screen.getByTestId("mode-select")).toHaveValue("cloud");
    expect(screen.queryByTestId("settings-error")).toBeNull();
  });

  it("t3_2_failed_saves_fall_back_to_the_last_persisted_mode", async () => {
    await renderLoaded(vi.fn().mockRejectedValue(new Error("io")));
    choose("local");
    choose("cloud");

    await waitFor(() => expect(screen.getByTestId("settings-error")).toBeInTheDocument());
    expect(screen.getByTestId("mode-select")).toHaveValue("auto");
  });

  it("t3_2_a_successful_save_clears_the_previous_error", async () => {
    const save = vi
      .fn()
      .mockRejectedValueOnce(new Error("io"))
      .mockResolvedValueOnce(saved("cloud"));
    await renderLoaded(save);
    choose("local");
    await waitFor(() => expect(screen.getByTestId("settings-error")).toBeInTheDocument());

    choose("cloud");
    await waitFor(() => expect(screen.queryByTestId("settings-error")).toBeNull());
    expect(screen.getByTestId("mode-select")).toHaveValue("cloud");
  });

  it("t3_2_shows_the_mode_the_backend_reports_as_persisted", async () => {
    await renderLoaded(vi.fn().mockResolvedValue(saved("auto")));
    choose("local");

    await waitFor(() => expect(screen.getByTestId("mode-select")).toHaveValue("auto"));
  });
});
