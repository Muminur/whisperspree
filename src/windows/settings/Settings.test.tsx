// T3.2 — Settings mode selection (FR-1.1 dual-engine modes).
// T3.19 — local engine, language and the models panel: see the contract block
// above the T3.19 suites further down.
const updateSettings = vi.hoisted(() => vi.fn().mockResolvedValue({}));
const storedDefaults = vi.hoisted(() => () => ({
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
}));
const getSettings = vi.hoisted(() => vi.fn().mockResolvedValue(storedDefaults()));
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (cmd: string, args?: unknown) =>
    cmd === "update_settings" ? updateSettings(args) : Promise.resolve({}),
}));
// The model commands and the event transport are the mocked boundaries; both
// forward to per-test fakes created in `beforeEach`.
vi.mock("@tauri-apps/api/event", () => ({
  listen: (name: string, handler: never) => bus.listen(name, handler),
}));
vi.mock("../../lib/ipc", async (orig) => ({
  ...(await orig()),
  getSettings,
  updateSettings: (patch: Partial<import("../../lib/ipc").Settings>) => updateSettings(patch),
  listModels: () => backend.list(),
  downloadModel: (id: string) => backend.download(id),
  cancelDownload: (id: string) => backend.cancel(id),
  deleteModel: (id: string) => backend.remove(id),
}));

import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Settings as SettingsValue } from "../../lib/ipc";
import {
  apiError,
  downloading,
  fakeEventBus,
  fakeModelBackend,
  installed,
  PACK,
  PACK_DE_FR,
  WHISPER_SMALL,
  type FakeEventBus,
  type FakeModelBackend,
} from "../../test-support/modelBackend";
import { Settings } from "./Settings";

let backend: FakeModelBackend;
let bus: FakeEventBus;

beforeEach(() => {
  getSettings.mockReset().mockResolvedValue(storedDefaults());
  updateSettings.mockReset().mockResolvedValue({});
  backend = fakeModelBackend([PACK, PACK_DE_FR, WHISPER_SMALL]);
  bus = fakeEventBus();
});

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

// ---------------------------------------------------------------------------
// T3.19 — local speech engine, language and the models panel.
//
// CONTRACT FOR THE IMPLEMENTER (Settings.tsx; props stay `get` / `save`)
// ---------------------------------------------------------------------------
// ipc.ts: `Settings["asr"]` gains `localEngine: "tinyasr" | "whisper"`, and
// `updateSettings` must accept a nested partial patch such as
// `{ asr: { localEngine: "whisper" } }` (the backend deep-merges it).
//
//   select labelled "Local engine"   options "TinyASR" (value tinyasr) and
//                                    "Whisper" (value whisper), in that order;
//                                    shows `settings.asr.localEngine`, or
//                                    tinyasr when the field or `asr` is absent
//   select labelled "Language"       option "Auto" (value auto) followed by the
//                                    languages of every listed model, first
//                                    seen first, named in English ("Spanish"),
//                                    value = the code; the stored value is
//                                    always an option, even with no pack
//   Both save through the same serialized `save` path as the mode selector,
//   with exactly `{ asr: { localEngine } }` / `{ asr: { language } }`; after a
//   save they show what the backend returned, falling back to the choice when
//   the answer has no such field; a failed save restores the stored value and
//   shows `settings-error` naming the control ("Local engine …" / "Language …").
//   note "Language pack" (role="note", aria-label="Language pack"), shown only
//   while the local engine is TinyASR and no INSTALLED tinyasr model lists the
//   language in use ("auto" means "en"):
//     Either way it says what dictation does meanwhile: it "falls back to
//     the configured Whisper model if that is installed, and otherwise does
//     not start" (asr/engines.rs `installed_local_files`).
//     - a listed pack has it: text "<Language> … must be downloaded" and a
//       button "Download <pack label>" (first tinyasr model listing it) that
//       starts that download in the Models panel; no button while it runs;
//     - no listed pack has it: text containing "no TinyASR language pack".
//   Settings renders the `Models` panel (region "Speech models"), which here
//   runs on its defaults: ipc.listModels / downloadModel / cancelDownload /
//   deleteModel and `listen` from @tauri-apps/api/event.
// ---------------------------------------------------------------------------

const settingsWith = (asr: Record<string, unknown> = {}, mode = "auto") =>
  ({
    version: 1,
    mode,
    asr: {
      localModel: "small",
      effectiveLocalModel: null,
      cloudProvider: "deepgram",
      language: "auto",
      localEngine: "tinyasr",
      ...asr,
    },
  }) as unknown as SettingsValue;

/** Let every pending promise chain and its state updates finish. */
const settle = () => act(() => new Promise<void>((resolve) => setTimeout(resolve, 0)));

const engineSelect = () => screen.getByLabelText("Local engine");
const languageSelect = () => screen.getByLabelText("Language");
const optionsOf = (select: HTMLElement) =>
  within(select)
    .getAllByRole("option")
    .map((option) => [(option as HTMLOptionElement).value, option.textContent]);
const packNote = () => screen.queryByRole("note", { name: "Language pack" });
/** What dictation does while the pack for the language is missing. */
const FALLBACK =
  /falls back to the configured Whisper model if that is installed, and otherwise does not start/;
const choose = (select: HTMLElement, value: string) =>
  fireEvent.change(select, { target: { value } });

/** Render with stored settings and wait for settings and models to load. */
async function renderSettings(stored: SettingsValue = settingsWith()) {
  getSettings.mockResolvedValue(stored);
  const utils = render(<Settings />);
  await settle();
  return utils;
}

describe("Settings local engine (T3.19)", () => {
  it("t3_19_local_engine_offers_tinyasr_and_whisper_and_reflects_the_setting", async () => {
    const { unmount } = await renderSettings(settingsWith({ localEngine: "tinyasr" }));
    expect(engineSelect()).toHaveValue("tinyasr");
    expect(optionsOf(engineSelect())).toEqual([
      ["tinyasr", "TinyASR"],
      ["whisper", "Whisper"],
    ]);
    unmount();

    await renderSettings(settingsWith({ localEngine: "whisper" }));
    expect(engineSelect()).toHaveValue("whisper");
  });

  it("t3_19_local_engine_defaults_to_tinyasr_when_settings_omit_the_field", async () => {
    // An older settings answer: `asr` without the field.
    const { unmount } = await renderSettings({
      mode: "auto",
      asr: { cloudProvider: "deepgram", language: "auto" },
    } as unknown as SettingsValue);
    expect(engineSelect()).toHaveValue("tinyasr");
    unmount();

    // No `asr` section at all must not read as a load failure.
    await renderSettings({ mode: "local" } as unknown as SettingsValue);
    expect(engineSelect()).toHaveValue("tinyasr");
    expect(languageSelect()).toHaveValue("auto");
    expect(screen.getByTestId("mode-select")).toHaveValue("local");
    expect(screen.queryByTestId("settings-error")).toBeNull();
  });

  it("t3_19_choosing_whisper_saves_the_nested_local_engine_patch", async () => {
    await renderSettings();
    choose(engineSelect(), "whisper");
    await waitFor(() => expect(updateSettings).toHaveBeenCalledTimes(1));
    expect(updateSettings).toHaveBeenCalledWith({ asr: { localEngine: "whisper" } });
    await settle();
    // The default answer carries no settings: the choice stays shown.
    expect(engineSelect()).toHaveValue("whisper");
    expect(screen.queryByTestId("settings-error")).toBeNull();
  });

  it("t3_19_local_engine_shows_what_the_backend_reports_as_persisted", async () => {
    await renderSettings();
    updateSettings.mockResolvedValueOnce(settingsWith({ localEngine: "tinyasr" }));
    choose(engineSelect(), "whisper");
    await waitFor(() => expect(updateSettings).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(engineSelect()).toHaveValue("tinyasr"));
  });

  it("t3_19_a_failed_local_engine_save_restores_the_stored_engine_and_says_so", async () => {
    await renderSettings(settingsWith({ localEngine: "whisper" }));
    updateSettings.mockRejectedValueOnce(new Error("io"));
    choose(engineSelect(), "tinyasr");

    await waitFor(() =>
      expect(screen.getByTestId("settings-error")).toHaveTextContent(/Local engine .*could not be saved/),
    );
    expect(screen.getByTestId("settings-error")).toHaveAttribute("role", "alert");
    expect(engineSelect()).toHaveValue("whisper");
  });

  it("t3_19_a_successful_save_clears_the_local_engine_error", async () => {
    await renderSettings();
    updateSettings.mockRejectedValueOnce(new Error("io"));
    choose(engineSelect(), "whisper");
    await waitFor(() => expect(screen.getByTestId("settings-error")).toBeInTheDocument());

    choose(engineSelect(), "whisper");
    await waitFor(() => expect(screen.queryByTestId("settings-error")).toBeNull());
    expect(engineSelect()).toHaveValue("whisper");
  });

  it("t3_19_a_mode_save_keeps_the_chosen_local_engine_and_language", async () => {
    await renderSettings();
    choose(engineSelect(), "whisper");
    choose(languageSelect(), "es");
    await waitFor(() => expect(updateSettings).toHaveBeenCalledTimes(2));

    // An answer that only carries the mode, as the T3.2 tests use.
    updateSettings.mockResolvedValueOnce({ mode: "cloud" });
    choose(screen.getByTestId("mode-select"), "cloud");
    await waitFor(() => expect(updateSettings).toHaveBeenCalledTimes(3));
    await settle();

    expect(updateSettings).toHaveBeenLastCalledWith({ mode: "cloud" });
    expect(screen.getByTestId("mode-select")).toHaveValue("cloud");
    expect(engineSelect()).toHaveValue("whisper");
    expect(languageSelect()).toHaveValue("es");
  });

  it("t3_19_engine_and_language_saves_run_one_at_a_time_in_the_order_chosen", async () => {
    await renderSettings();
    const release: Array<() => void> = [];
    updateSettings.mockImplementation(
      () =>
        new Promise((resolve) => {
          release.push(() => resolve({}));
        }),
    );

    choose(engineSelect(), "whisper");
    choose(languageSelect(), "es");
    await settle();
    expect(updateSettings).toHaveBeenCalledTimes(1);
    expect(updateSettings).toHaveBeenLastCalledWith({ asr: { localEngine: "whisper" } });

    await act(async () => release[0]!());
    expect(updateSettings).toHaveBeenCalledTimes(2);
    expect(updateSettings).toHaveBeenLastCalledWith({ asr: { language: "es" } });
    await act(async () => release[1]!());
    expect(engineSelect()).toHaveValue("whisper");
    expect(languageSelect()).toHaveValue("es");
  });
});

describe("Settings language (T3.19)", () => {
  it("t3_19_language_offers_auto_plus_the_languages_of_every_listed_pack", async () => {
    backend = fakeModelBackend([WHISPER_SMALL, installed(PACK), PACK_DE_FR]);
    await renderSettings(settingsWith({ language: "es" }));
    expect(optionsOf(languageSelect())).toEqual([
      ["auto", "Auto"],
      ["en", "English"],
      ["es", "Spanish"],
      ["it", "Italian"],
      ["pt", "Portuguese"],
      ["de", "German"],
      ["fr", "French"],
    ]);
    expect(languageSelect()).toHaveValue("es");
  });

  it("t3_19_a_language_shared_by_two_packs_is_offered_once", async () => {
    backend = fakeModelBackend([PACK, { ...PACK_DE_FR, languages: ["de", "en", "fr"] }]);
    await renderSettings();
    expect(optionsOf(languageSelect()).map(([value]) => value)).toEqual([
      "auto",
      "en",
      "es",
      "it",
      "pt",
      "de",
      "fr",
    ]);
  });

  it("t3_19_choosing_a_language_saves_the_nested_language_patch", async () => {
    backend = fakeModelBackend([installed(PACK)]);
    await renderSettings();
    expect(languageSelect()).toHaveValue("auto");

    choose(languageSelect(), "pt");
    await waitFor(() => expect(updateSettings).toHaveBeenCalledTimes(1));
    expect(updateSettings).toHaveBeenCalledWith({ asr: { language: "pt" } });
    await settle();
    expect(languageSelect()).toHaveValue("pt");
  });

  it("t3_19_language_shows_what_the_backend_reports_as_persisted", async () => {
    backend = fakeModelBackend([installed(PACK)]);
    await renderSettings();
    updateSettings.mockResolvedValueOnce(settingsWith({ language: "en" }));
    choose(languageSelect(), "it");
    await waitFor(() => expect(languageSelect()).toHaveValue("en"));
  });

  it("t3_19_a_failed_language_save_restores_the_stored_language_and_says_so", async () => {
    backend = fakeModelBackend([installed(PACK)]);
    await renderSettings(settingsWith({ language: "es" }));
    updateSettings.mockRejectedValueOnce(new Error("io"));
    choose(languageSelect(), "it");

    await waitFor(() =>
      expect(screen.getByTestId("settings-error")).toHaveTextContent(/Language .*could not be saved/),
    );
    expect(languageSelect()).toHaveValue("es");
  });

  it("t3_19_language_offers_auto_alone_when_models_cannot_be_listed", async () => {
    backend.list.mockRejectedValue(apiError("ASR-LOAD", "manifest unreadable"));
    await renderSettings();
    expect(optionsOf(languageSelect())).toEqual([["auto", "Auto"]]);
    expect(engineSelect()).toHaveValue("tinyasr");
    // The settings themselves loaded; only the panel reports its own failure.
    expect(screen.queryByTestId("settings-error")).toBeNull();
    expect(packNote()).toBeNull();
  });

  it("t3_19_a_stored_language_that_no_pack_has_stays_selected_and_is_explained", async () => {
    backend = fakeModelBackend([installed(PACK), WHISPER_SMALL]);
    await renderSettings(settingsWith({ language: "ja" }));
    expect(languageSelect()).toHaveValue("ja");
    expect(optionsOf(languageSelect()).map(([value]) => value)).toEqual([
      "auto",
      "en",
      "es",
      "it",
      "pt",
      "ja",
    ]);

    const note = packNote()!;
    expect(note).toHaveTextContent(/no TinyASR language pack/i);
    expect(note).toHaveTextContent(FALLBACK);
    expect(within(note).queryByRole("button")).toBeNull();
  });

  it("t3_19_no_pack_note_while_the_pack_for_the_language_is_installed", async () => {
    backend = fakeModelBackend([installed(PACK), PACK_DE_FR]);
    const { unmount } = await renderSettings(settingsWith({ language: "auto" }));
    expect(languageSelect()).toHaveValue("auto");
    expect(packNote()).toBeNull();
    unmount();

    await renderSettings(settingsWith({ language: "it" }));
    expect(languageSelect()).toHaveValue("it");
    expect(packNote()).toBeNull();
  });

  it("t3_19_auto_means_english_and_asks_for_the_english_pack_when_it_is_missing", async () => {
    backend = fakeModelBackend([installed(PACK_DE_FR), PACK]);
    await renderSettings(settingsWith({ language: "auto" }));
    const note = packNote()!;
    expect(note).toHaveTextContent(/English.*must be downloaded/);
    // It does not claim that dictation fails: Whisper may take over.
    expect(note).toHaveTextContent(FALLBACK);
    expect(note).not.toHaveTextContent(/dictation (fails|will fail)/i);
    expect(within(note).getByRole("button", { name: `Download ${PACK.label}` })).toBeEnabled();
    expect(backend.download).not.toHaveBeenCalled();
  });

  it("t3_19_choosing_a_language_without_an_installed_pack_offers_and_runs_its_download", async () => {
    backend = fakeModelBackend([installed(PACK), PACK_DE_FR]);
    await renderSettings();
    expect(packNote()).toBeNull();

    choose(languageSelect(), "de");
    await waitFor(() =>
      expect(updateSettings).toHaveBeenCalledWith({ asr: { language: "de" } }),
    );
    const note = packNote()!;
    expect(note).toHaveTextContent(/German.*must be downloaded/);
    expect(backend.download).not.toHaveBeenCalled();

    fireEvent.click(within(note).getByRole("button", { name: `Download ${PACK_DE_FR.label}` }));
    await settle();
    expect(backend.download).toHaveBeenCalledExactlyOnceWith(PACK_DE_FR.id);
    // One download, shown by the panel row; the note offers no second start.
    expect(within(packNote()!).queryByRole("button")).toBeNull();
    const panel = screen.getByRole("region", { name: "Speech models" });
    expect(
      within(panel).getByRole("progressbar", { name: `Download progress for ${PACK_DE_FR.label}` }),
    ).toHaveAttribute("aria-valuenow", "0");

    await act(async () =>
      bus.emit("model:download:progress", { id: PACK_DE_FR.id, received: 500, total: 1000 }),
    );
    expect(within(panel).getByRole("progressbar")).toHaveAttribute("aria-valuenow", "50");

    backend.setInstalled(PACK_DE_FR.id, true);
    await act(async () =>
      bus.emit("model:download:progress", { id: PACK_DE_FR.id, received: 1000, total: 1000 }),
    );
    await waitFor(() => expect(packNote()).toBeNull());
    expect(backend.download).toHaveBeenCalledTimes(1);
    expect(languageSelect()).toHaveValue("de");
  });

  it("t3_19_a_failed_pack_download_brings_the_offer_back", async () => {
    backend = fakeModelBackend([PACK]);
    await renderSettings();
    fireEvent.click(within(packNote()!).getByRole("button", { name: `Download ${PACK.label}` }));
    await settle();
    expect(within(packNote()!).queryByRole("button")).toBeNull();

    // The backend lets go of the download, then reports why.
    backend.setDownloading(PACK.id, false);
    await act(async () =>
      bus.emit("app:error", { code: "ASR-LOAD", message: "checksum mismatch", recoverable: true }),
    );
    expect(
      await within(packNote()!).findByRole("button", { name: `Download ${PACK.label}` }),
    ).toBeEnabled();
  });

  it("t3_19_the_whisper_engine_needs_no_language_pack", async () => {
    backend = fakeModelBackend([PACK, PACK_DE_FR, WHISPER_SMALL]);
    await renderSettings(settingsWith({ localEngine: "whisper", language: "de" }));
    expect(packNote()).toBeNull();

    // Switching back to TinyASR brings the requirement back.
    choose(engineSelect(), "tinyasr");
    await waitFor(() => expect(packNote()).not.toBeNull());
    expect(packNote()).toHaveTextContent(/German.*must be downloaded/);
  });
});

describe("Settings and a download another window started (T3.19)", () => {
  it("t3_19_a_running_pack_download_is_shown_and_the_note_offers_no_second_start", async () => {
    backend = fakeModelBackend([downloading(PACK), WHISPER_SMALL]);
    await renderSettings();

    const panel = screen.getByRole("region", { name: "Speech models" });
    const bar = within(panel).getByRole("progressbar", {
      name: `Download progress for ${PACK.label}`,
    });
    expect(bar).not.toHaveAttribute("aria-valuenow");
    expect(panel).toHaveTextContent("Downloading…");
    // The note still explains the missing pack, without a Download button.
    expect(packNote()).toHaveTextContent(/English.*must be downloaded/);
    expect(within(packNote()!).queryByRole("button")).toBeNull();
    expect(backend.download).not.toHaveBeenCalled();

    backend.setInstalled(PACK.id, true);
    await waitFor(() => expect(packNote()).toBeNull(), { timeout: 3_000 });
    expect(within(panel).queryByRole("progressbar")).toBeNull();
  });
});

describe("Settings models panel (T3.19)", () => {
  it("t3_19_settings_hosts_the_speech_models_panel_on_the_real_model_commands", async () => {
    backend = fakeModelBackend([PACK, installed(WHISPER_SMALL)]);
    await renderSettings();
    const panel = screen.getByRole("region", { name: "Speech models" });
    const pack = within(panel).getByRole("listitem", { name: PACK.label });
    expect(within(pack).getByText("Recommended")).toBeInTheDocument();
    expect(backend.list).toHaveBeenCalled();

    const small = within(panel).getByRole("listitem", { name: WHISPER_SMALL.label });
    fireEvent.click(within(small).getByRole("button", { name: `Delete ${WHISPER_SMALL.label}` }));
    fireEvent.click(within(small).getByRole("button", { name: "Confirm delete" }));
    await waitFor(() => expect(within(small).getByText("Not installed")).toBeInTheDocument());
    expect(backend.remove).toHaveBeenCalledExactlyOnceWith(WHISPER_SMALL.id);

    fireEvent.click(within(pack).getByRole("button", { name: `Download ${PACK.label}` }));
    await settle();
    fireEvent.click(within(pack).getByRole("button", { name: `Cancel download of ${PACK.label}` }));
    await settle();
    expect(backend.download).toHaveBeenCalledExactlyOnceWith(PACK.id);
    expect(backend.cancel).toHaveBeenCalledExactlyOnceWith(PACK.id);
  });

  it("t3_19_unmounting_settings_releases_its_event_subscriptions", async () => {
    const { unmount } = await renderSettings();
    expect(bus.listenerCount("model:download:progress")).toBeGreaterThan(0);
    unmount();
    expect(bus.listenerCount("model:download:progress")).toBe(0);
    expect(bus.listenerCount("app:error")).toBe(0);
  });
});
