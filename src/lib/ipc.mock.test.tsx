// E2E-2 — the mock IPC adapter must behave like the real event plugin, or specs
// run against subscriptions that no real window would hold.

import { StrictMode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { HudEventWindow } from "../windows/hud";
import type { AppErrorPayload, ModelDownloadProgressPayload, ModelInfo, Settings } from "./ipc";
import { installIpcMock } from "./ipc.mock";

const settle = () => act(() => new Promise<void>((resolve) => setTimeout(resolve, 0)));

describe("IPC mock event plugin (E2E-2)", () => {
  beforeEach(() => {
    Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
    Reflect.deleteProperty(window, "__TAURI_MOCK__");
  });
  afterEach(cleanup);

  it("e2e_2_unlisten_removes_only_that_subscription_and_resolves", async () => {
    const mock = installIpcMock();
    const dropped = vi.fn();
    const kept = vi.fn();
    const unlisten = await listen("session:state", dropped);
    await listen("session:state", kept);

    await expect(Promise.resolve(unlisten())).resolves.toBeUndefined();
    mock.emit("session:state", { state: "idle" });

    expect(dropped).not.toHaveBeenCalled();
    expect(kept).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ event: "session:state", payload: { state: "idle" } }),
    );
    expect(mock.listenerCount("session:state")).toBe(1);
  });

  it("e2e_2_strict_mode_remounts_leave_one_hud_subscription_per_event", async () => {
    const mock = installIpcMock();
    const { unmount } = render(<StrictMode><HudEventWindow /></StrictMode>);
    await settle();

    for (const event of ["session:state", "audio:level", "inject:done", "app:error"]) {
      expect(mock.listenerCount(event), event).toBe(1);
    }

    unmount();
    await settle();
    expect(mock.listenerCount("session:state")).toBe(0);
  });
});

// ---------------------------------------------------------------------------
// T3.19 — the mock answers the model and settings commands, so the Playwright
// specs can walk the onboarding model step and the Settings models panel.
//
// CONTRACT FOR THE IMPLEMENTER (src/lib/ipc.mock.ts)
//   list_models      -> ModelInfo[] (T3.19 shape). At least one tinyasr pack,
//                       not installed, languages en/es/it/pt, sizeBytes that
//                       rounds to 34 MB, and at least one whisper model. No
//                       other engines. State is per page load.
//   download_model   -> resolves null at once; then, on window timers
//                       (setTimeout/setInterval), emits `model:download:progress`
//                       { id, received, total } at least three times with
//                       growing `received`, the last with received === total,
//                       and only AFTER that reports the model installed. The
//                       whole download takes between 300 ms and 1.5 s.
//                       An unknown id rejects with { code: "ASR-LOAD", message }.
//   cancel_download  -> resolves null; no further events, never installed.
//   delete_model     -> resolves null; the model is no longer installed.
//   get_settings     -> a full Settings object: mode "auto", asr.localEngine
//                       "tinyasr", asr.language "auto", translation.enabled false.
//   update_settings  -> deep-merges { patch } into that state and resolves the
//                       merged settings.
//   IpcMock.failNextDownload(): the next download_model emits progress (at
//                       least one event, all below total), then
//                       `app:error` { code: "ASR-LOAD", message, recoverable: true },
//                       and installs nothing; the download after it succeeds.
// ---------------------------------------------------------------------------

describe("IPC mock model and settings commands (E2E-2 / T3.19)", () => {
  beforeEach(() => {
    Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
    Reflect.deleteProperty(window, "__TAURI_MOCK__");
    window.sessionStorage.clear();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval"] });
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  const listModels = () => invoke<ModelInfo[]>("list_models");
  const pack = async () => (await listModels()).find((model) => model.engine === "tinyasr")!;
  const isInstalled = async (id: string) =>
    (await listModels()).find((model) => model.id === id)!.installed;
  const isDownloading = async (id: string) =>
    (await listModels()).find((model) => model.id === id)!.downloading;
  /** What a page reload does to the adapter: a new one over the same tab. */
  const reloadPage = () => {
    // The old page's timers die with it.
    vi.clearAllTimers();
    Reflect.deleteProperty(window, "__TAURI_INTERNALS__");
    Reflect.deleteProperty(window, "__TAURI_MOCK__");
    return installIpcMock();
  };

  /** Subscribe to progress and failures before a download starts. */
  async function recordEvents() {
    const progress: ModelDownloadProgressPayload[] = [];
    const errors: AppErrorPayload[] = [];
    await listen<ModelDownloadProgressPayload>("model:download:progress", (event) => {
      progress.push(event.payload);
    });
    await listen<AppErrorPayload>("app:error", (event) => {
      errors.push(event.payload);
    });
    return { progress, errors };
  }

  it("e2e_2_list_models_offers_an_uninstalled_tinyasr_pack_and_whisper_models", async () => {
    installIpcMock();
    const models = await listModels();

    const tiny = models.find((model) => model.engine === "tinyasr");
    expect(tiny).toMatchObject({ installed: false, languages: ["en", "es", "it", "pt"] });
    expect(tiny!.label.length).toBeGreaterThan(0);
    expect(Math.round(tiny!.sizeBytes / 1_000_000)).toBe(34);
    expect(models.some((model) => model.engine === "whisper")).toBe(true);
    expect(models.every((model) => model.engine === "tinyasr" || model.engine === "whisper")).toBe(
      true,
    );
    expect(new Set(models.map((model) => model.id)).size).toBe(models.length);
  });

  it("e2e_2_download_model_reports_growing_progress_then_installs_within_1_5_seconds", async () => {
    installIpcMock();
    const { progress, errors } = await recordEvents();
    const { id } = await pack();

    await expect(invoke("download_model", { id })).resolves.toBeNull();
    // Nothing is instant: a spec must be able to see the progress bar.
    await vi.advanceTimersByTimeAsync(299);
    expect(await isInstalled(id)).toBe(false);

    await vi.advanceTimersByTimeAsync(1201);
    expect(await isInstalled(id)).toBe(true);
    expect(errors).toEqual([]);
    expect(progress.length).toBeGreaterThanOrEqual(3);
    expect(progress.every((event) => event.id === id)).toBe(true);
    const received = progress.map((event) => event.received);
    expect(received).toEqual([...received].sort((a, b) => a - b));
    expect(new Set(received).size).toBe(received.length);
    const last = progress[progress.length - 1]!;
    expect(last.received).toBe(last.total);
    expect(progress[0]!.received).toBeLessThan(progress[0]!.total);

    // Finished downloads send nothing more.
    const count = progress.length;
    await vi.advanceTimersByTimeAsync(5_000);
    expect(progress).toHaveLength(count);
  });

  it("e2e_2_the_model_is_not_reported_installed_before_the_last_progress_event", async () => {
    const mock = installIpcMock();
    const { id } = await pack();
    const installedAtEvent: boolean[] = [];
    await listen<ModelDownloadProgressPayload>("model:download:progress", () => {
      void isInstalled(id).then((value) => installedAtEvent.push(value));
    });

    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(1_500);
    expect(installedAtEvent.length).toBeGreaterThanOrEqual(3);
    expect(installedAtEvent.slice(0, -1)).not.toContain(true);
    expect(mock.invoked.filter(({ cmd }) => cmd === "download_model")).toHaveLength(1);
  });

  it("e2e_2_cancel_download_stops_the_events_and_installs_nothing", async () => {
    installIpcMock();
    const { progress } = await recordEvents();
    const { id } = await pack();

    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(299);
    await expect(invoke("cancel_download", { id })).resolves.toBeNull();
    const count = progress.length;

    await vi.advanceTimersByTimeAsync(5_000);
    expect(progress).toHaveLength(count);
    expect(await isInstalled(id)).toBe(false);
  });

  it("e2e_2_a_cancelled_model_can_be_downloaded_again", async () => {
    installIpcMock();
    const { id } = await pack();
    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(100);
    await invoke("cancel_download", { id });

    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(1_500);
    expect(await isInstalled(id)).toBe(true);
  });

  it("e2e_2_delete_model_uninstalls_only_that_model", async () => {
    installIpcMock();
    const models = await listModels();
    const tiny = models.find((model) => model.engine === "tinyasr")!;
    const whisper = models.find((model) => model.engine === "whisper")!;
    for (const { id } of [tiny, whisper]) {
      await invoke("download_model", { id });
      await vi.advanceTimersByTimeAsync(1_500);
    }
    expect(await isInstalled(tiny.id)).toBe(true);
    expect(await isInstalled(whisper.id)).toBe(true);

    await expect(invoke("delete_model", { id: tiny.id })).resolves.toBeNull();
    expect(await isInstalled(tiny.id)).toBe(false);
    expect(await isInstalled(whisper.id)).toBe(true);
  });

  it("e2e_2_download_of_an_unknown_model_rejects_with_the_model_error_code", async () => {
    installIpcMock();
    await expect(invoke("download_model", { id: "no-such-model" })).rejects.toMatchObject({
      code: "ASR-LOAD",
      message: expect.any(String),
    });
  });

  it("e2e_2_fail_next_download_emits_the_model_error_once_and_installs_nothing", async () => {
    const mock = installIpcMock() as ReturnType<typeof installIpcMock> & {
      failNextDownload: () => void;
    };
    const { progress, errors } = await recordEvents();
    const { id } = await pack();

    mock.failNextDownload();
    await expect(invoke("download_model", { id })).resolves.toBeNull();
    await vi.advanceTimersByTimeAsync(1_500);
    expect(errors).toEqual([
      { code: "ASR-LOAD", message: expect.any(String), recoverable: true },
    ]);
    expect(progress.length).toBeGreaterThanOrEqual(1);
    expect(progress.every((event) => event.received < event.total)).toBe(true);
    expect(await isInstalled(id)).toBe(false);

    // Only the next one fails: a retry goes through.
    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(1_500);
    expect(errors).toHaveLength(1);
    expect(await isInstalled(id)).toBe(true);
  });

  it("e2e_2_list_models_reports_downloading_only_while_the_download_runs", async () => {
    const mock = installIpcMock();
    const models = await listModels();
    expect(models.every((model) => model.downloading === false)).toBe(true);
    const { id } = await pack();

    await invoke("download_model", { id });
    expect(await isDownloading(id)).toBe(true);
    expect((await listModels()).filter((model) => model.downloading)).toHaveLength(1);
    await vi.advanceTimersByTimeAsync(1_500);
    expect(await isInstalled(id)).toBe(true);
    expect(await isDownloading(id)).toBe(false);

    const whisper = models.find((model) => model.engine === "whisper")!;
    await invoke("download_model", { id: whisper.id });
    await invoke("cancel_download", { id: whisper.id });
    expect(await isDownloading(whisper.id)).toBe(false);

    mock.failNextDownload();
    await invoke("download_model", { id: whisper.id });
    expect(await isDownloading(whisper.id)).toBe(true);
    await vi.advanceTimersByTimeAsync(1_500);
    expect(await isDownloading(whisper.id)).toBe(false);
    expect(await isInstalled(whisper.id)).toBe(false);
  });

  it("e2e_2_a_second_download_of_a_running_model_is_refused_like_the_backend_does", async () => {
    installIpcMock();
    const { progress } = await recordEvents();
    const { id } = await pack();
    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(299);

    await expect(invoke("download_model", { id })).rejects.toMatchObject({
      code: "ASR-LOAD",
      message: expect.stringContaining("already active"),
    });
    // The first one runs on, from where it was.
    await vi.advanceTimersByTimeAsync(1_201);
    expect(await isInstalled(id)).toBe(true);
    const received = progress.map((event) => event.received);
    expect(new Set(received).size).toBe(received.length);
  });

  it("e2e_2_a_running_download_survives_a_page_reload_and_then_installs", async () => {
    installIpcMock();
    const { id } = await pack();
    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(299);

    reloadPage();
    const { progress, errors } = await recordEvents();
    // Away from the page nothing happens: the reopened window finds it running.
    await vi.advanceTimersByTimeAsync(5_000);
    expect(progress).toEqual([]);
    expect(await isDownloading(id)).toBe(true);
    expect(await isInstalled(id)).toBe(false);

    // It goes on from the first listing, with the progress it had.
    await vi.advanceTimersByTimeAsync(1_500);
    expect(await isInstalled(id)).toBe(true);
    expect(await isDownloading(id)).toBe(false);
    expect(errors).toEqual([]);
    expect(progress.length).toBeGreaterThanOrEqual(1);
    expect(progress[0]!.received).toBeGreaterThan(0);
    const last = progress[progress.length - 1]!;
    expect(last.received).toBe(last.total);

    // Finished: the next reload has nothing to resume.
    reloadPage();
    expect(await isDownloading(id)).toBe(false);
  });

  it("e2e_2_a_reloaded_download_can_be_cancelled", async () => {
    installIpcMock();
    const { id } = await pack();
    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(200);

    reloadPage();
    expect(await isDownloading(id)).toBe(true);
    await invoke("cancel_download", { id });
    expect(await isDownloading(id)).toBe(false);
    await vi.advanceTimersByTimeAsync(5_000);
    expect(await isInstalled(id)).toBe(false);
    reloadPage();
    expect(await isDownloading(id)).toBe(false);
  });

  it("e2e_2_paused_downloads_send_nothing_until_the_page_is_reloaded", async () => {
    const mock = installIpcMock();
    const { progress } = await recordEvents();
    const models = await listModels();
    const { id } = models.find((model) => model.engine === "tinyasr")!;
    const whisper = models.find((model) => model.engine === "whisper")!;
    // One that is running already, one that starts afterwards.
    await invoke("download_model", { id: whisper.id });
    await vi.advanceTimersByTimeAsync(299);
    const sent = progress.length;
    expect(sent).toBeGreaterThanOrEqual(1);
    mock.pauseDownloads();

    await invoke("download_model", { id });
    await vi.advanceTimersByTimeAsync(5_000);
    expect(progress).toHaveLength(sent);
    for (const model of [id, whisper.id]) {
      expect(await isDownloading(model)).toBe(true);
      expect(await isInstalled(model)).toBe(false);
    }

    reloadPage();
    expect(await isDownloading(id)).toBe(true);
    await vi.advanceTimersByTimeAsync(1_500);
    expect(await isInstalled(id)).toBe(true);
    expect(await isInstalled(whisper.id)).toBe(true);
  });

  it("e2e_2_unreadable_saved_downloads_are_ignored", async () => {
    for (const saved of ["not json", "null"]) {
      window.sessionStorage.setItem("ipc.mock.downloads", saved);
      reloadPage();
      expect((await listModels()).some((model) => model.downloading)).toBe(false);
    }

    window.sessionStorage.setItem(
      "ipc.mock.downloads",
      JSON.stringify({ "no-such-model": { tick: 1, fails: false } }),
    );
    reloadPage();
    expect((await listModels()).some((model) => model.downloading)).toBe(false);
  });

  it("e2e_2_get_settings_answers_with_the_tinyasr_defaults", async () => {
    installIpcMock();
    const settings = await invoke<Settings>("get_settings");
    expect(settings.mode).toBe("auto");
    expect(settings.asr).toMatchObject({ localEngine: "tinyasr", language: "auto" });
    expect(settings.translation.enabled).toBe(false);
  });

  it("e2e_2_update_settings_deep_merges_the_patch_and_keeps_it", async () => {
    installIpcMock();
    const merged = await invoke<Settings>("update_settings", {
      patch: { asr: { localEngine: "whisper" } },
    });
    expect(merged.asr).toMatchObject({ localEngine: "whisper", language: "auto" });
    expect(merged.mode).toBe("auto");

    await invoke("update_settings", { patch: { asr: { language: "es" } } });
    await invoke("update_settings", { patch: { mode: "local" } });
    const stored = await invoke<Settings>("get_settings");
    expect(stored.mode).toBe("local");
    expect(stored.asr).toMatchObject({ localEngine: "whisper", language: "es" });
    expect(stored.translation.enabled).toBe(false);
  });
});
