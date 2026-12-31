// T3.19 — speech-model management panel (FR-1.2 downloads, tinyasr default).
//
// RED until `src/windows/settings/Models.tsx` exists.
//
// CONTRACT FOR THE IMPLEMENTER
// ----------------------------
// Export:  export function Models(props: {
//            list?: () => Promise<ModelInfo[]>;          // default ipc.listModels
//            download?: (id: string) => Promise<void>;   // default ipc.downloadModel
//            cancel?: (id: string) => Promise<void>;     // default ipc.cancelDownload
//            remove?: (id: string) => Promise<void>;     // default ipc.deleteModel
//            eventListener?: typeof listen;              // default @tauri-apps/api/event listen
//            recheckMs?: number;                         // default 500
//          })
//
// Backend facts the panel has to live with (src-tauri/src/ipc/commands.rs):
//   - `download_model` resolves at once; the work continues in the background.
//   - Progress arrives as `model:download:progress` { id, received, total }.
//   - There is NO completion event. `received >= total` only means the bytes
//     arrived; checksum, unpacking and required files follow. The model is
//     installed when `list()` says so, so after the last progress event the
//     panel re-reads the list, and keeps re-reading every `recheckMs` while it
//     is not installed yet ("Finishing…").
//   - A background failure arrives as `app:error` with code "ASR-LOAD" and no
//     model id. Only one download runs at a time here, so that code fails the
//     active download; every other code is somebody else's error.
//   - Backend messages can contain paths and URLs: show the code, never the
//     message (PRD §12 P-3).
//
// Roles, names and texts the tests rely on:
//   region  "Speech models"                    the panel root
//   group   "TinyASR" / "Whisper"              one per engine that has models
//   listitem named by the model `label`        one row per model, inside its group
//     text "Installed" | "Not installed"       exact
//     text "Recommended"                       only on the first tinyasr model
//                                              whose `languages` include "en"
//     size: decimal units, "34 MB" (rounded) below 1 GB, "1.6 GB" above
//     languages by English name, comma separated: "English, Spanish, …"
//     button "Download <label>"                not installed; disabled while
//                                              another model is downloading
//     progressbar "Download progress for <label>" aria-valuenow 0..100,
//       with the text "<n>%" beside it, or "Finishing…" once received >= total
//     button "Cancel download of <label>"
//     alert  "Download failed (<CODE>)" / "Download failed" (no code)
//     button "Retry download of <label>"
//     alert  "Could not cancel (<CODE>)"
//     button "Delete <label>"                  installed
//       -> text "Delete <label>?" with buttons "Confirm delete" and "Keep model"
//     alert  "Delete failed (<CODE>)"
//   alert "Models could not be listed (<CODE>)" + button "Try again"
//   Entries whose engine is neither "tinyasr" nor "whisper" (the voice
//   detector) are never rendered.

import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
  within,
} from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { ModelInfo } from "../../lib/ipc";
import {
  apiError,
  fakeEventBus,
  fakeModelBackend,
  installed,
  PACK,
  PACK_DE_FR,
  VAD,
  WHISPER_SMALL,
  WHISPER_TURBO,
} from "../../test-support/modelBackend";
import { Models } from "./Models";

afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

/** Let every pending promise chain and its state updates finish. */
const settle = () =>
  act(() => new Promise<void>((resolve) => setTimeout(resolve, 0)));

const ALL = [PACK, PACK_DE_FR, WHISPER_SMALL, WHISPER_TURBO];

function renderModels(models: readonly ModelInfo[] = ALL) {
  const backend = fakeModelBackend(models);
  const bus = fakeEventBus();
  const utils = render(
    <Models
      list={backend.list}
      download={backend.download}
      cancel={backend.cancel}
      remove={backend.remove}
      eventListener={bus.listen}
      recheckMs={5}
    />,
  );
  const emit = (name: string, payload: unknown) =>
    act(async () => bus.emit(name, payload));
  const progress = (id: string, received: number, total: number) =>
    emit("model:download:progress", { id, received, total });
  return { backend, bus, emit, progress, ...utils };
}

const row = (model: ModelInfo) =>
  screen.findByRole("listitem", { name: model.label });
const button = (scope: HTMLElement, name: string) =>
  within(scope).getByRole("button", { name });
const bar = (scope: HTMLElement, model: ModelInfo) =>
  within(scope).getByRole("progressbar", {
    name: `Download progress for ${model.label}`,
  });

async function startDownload(model: ModelInfo) {
  const item = await row(model);
  fireEvent.click(button(item, `Download ${model.label}`));
  await settle();
  return item;
}

describe("Models panel listing (FR-1.2 / T3.19)", () => {
  it("fr_1_2_lists_models_grouped_by_engine_with_languages_and_sizes", async () => {
    renderModels();
    const panel = await screen.findByRole("region", { name: "Speech models" });
    const tiny = await within(panel).findByRole("group", { name: "TinyASR" });
    const whisper = within(panel).getByRole("group", { name: "Whisper" });

    const names = (group: HTMLElement) =>
      within(group)
        .getAllByRole("listitem")
        .map((item) => item.getAttribute("aria-label"));
    expect(names(tiny)).toEqual([PACK.label, PACK_DE_FR.label]);
    expect(names(whisper)).toEqual([WHISPER_SMALL.label, WHISPER_TURBO.label]);

    const pack = within(tiny).getByRole("listitem", { name: PACK.label });
    expect(pack).toHaveTextContent("English, Spanish, Italian, Portuguese");
    expect(pack).toHaveTextContent("34 MB");
    expect(
      within(tiny).getByRole("listitem", { name: PACK_DE_FR.label }),
    ).toHaveTextContent("German, French");
    expect(
      within(whisper).getByRole("listitem", { name: WHISPER_SMALL.label }),
    ).toHaveTextContent("488 MB");
    expect(
      within(whisper).getByRole("listitem", { name: WHISPER_TURBO.label }),
    ).toHaveTextContent("1.6 GB");
  });

  it("fr_1_2_marks_installed_models_and_offers_only_the_matching_action", async () => {
    renderModels([installed(PACK), WHISPER_SMALL]);
    const pack = await row(PACK);
    expect(within(pack).getByText("Installed")).toBeInTheDocument();
    expect(within(pack).queryByText("Not installed")).toBeNull();
    expect(button(pack, `Delete ${PACK.label}`)).toBeEnabled();
    expect(
      within(pack).queryByRole("button", { name: `Download ${PACK.label}` }),
    ).toBeNull();

    const small = await row(WHISPER_SMALL);
    expect(within(small).getByText("Not installed")).toBeInTheDocument();
    expect(within(small).queryByText("Installed")).toBeNull();
    expect(button(small, `Download ${WHISPER_SMALL.label}`)).toBeEnabled();
    expect(
      within(small).queryByRole("button", {
        name: `Delete ${WHISPER_SMALL.label}`,
      }),
    ).toBeNull();
  });

  it("t3_19_marks_only_the_first_english_tinyasr_pack_as_recommended", async () => {
    // Not simply the first row, nor the first tinyasr row.
    renderModels([WHISPER_SMALL, PACK_DE_FR, PACK]);
    const pack = await row(PACK);
    expect(screen.getAllByText("Recommended")).toHaveLength(1);
    expect(within(pack).getByText("Recommended")).toBeInTheDocument();
  });

  it("t3_19_voice_detector_entries_never_appear", async () => {
    renderModels([PACK, VAD, WHISPER_SMALL]);
    await row(PACK);
    expect(screen.getAllByRole("listitem")).toHaveLength(2);
    expect(screen.queryByText(/Silero/)).toBeNull();
    expect(screen.getAllByRole("group")).toHaveLength(2);
  });

  it("fr_1_2_an_engine_without_models_gets_no_group_and_nothing_is_recommended", async () => {
    renderModels([WHISPER_SMALL]);
    await row(WHISPER_SMALL);
    expect(screen.queryByRole("group", { name: "TinyASR" })).toBeNull();
    expect(screen.getByRole("group", { name: "Whisper" })).toBeInTheDocument();
    expect(screen.queryByText("Recommended")).toBeNull();
  });

  it("fr_1_2_a_failed_listing_shows_the_code_only_and_can_be_retried", async () => {
    const backend = fakeModelBackend(ALL);
    backend.list.mockRejectedValueOnce(
      apiError("ASR-LOAD", "manifest /Users/someone/models unreadable"),
    );
    render(
      <Models list={backend.list} eventListener={fakeEventBus().listen} />,
    );

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Models could not be listed (ASR-LOAD)");
    expect(alert).not.toHaveTextContent("someone");
    expect(screen.queryByRole("listitem")).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    await row(PACK);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(backend.list).toHaveBeenCalledTimes(2);
  });

  it("fr_1_2_a_listing_failure_without_a_code_still_reads_cleanly", async () => {
    const backend = fakeModelBackend(ALL);
    backend.list.mockRejectedValueOnce(new Error("bridge offline"));
    render(
      <Models list={backend.list} eventListener={fakeEventBus().listen} />,
    );

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Models could not be listed");
    expect(alert).not.toHaveTextContent("(");
    expect(alert).not.toHaveTextContent("bridge offline");
  });
});

describe("Models panel download (FR-1.2 / T3.19)", () => {
  it("fr_1_2_nothing_is_downloaded_until_download_is_pressed", async () => {
    const { backend } = renderModels();
    const pack = await row(PACK);
    expect(backend.download).not.toHaveBeenCalled();
    expect(within(pack).queryByRole("progressbar")).toBeNull();

    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await settle();
    expect(backend.download).toHaveBeenCalledExactlyOnceWith(PACK.id);
    // Shown at once, before the first progress event.
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "0");
    expect(button(pack, `Cancel download of ${PACK.label}`)).toBeEnabled();
    expect(
      within(pack).queryByRole("button", { name: `Download ${PACK.label}` }),
    ).toBeNull();
  });

  it("fr_1_2_progress_events_update_only_the_downloading_row", async () => {
    const { progress } = renderModels();
    const pack = await startDownload(PACK);

    await progress(PACK.id, 250, 1000);
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "25");
    expect(pack).toHaveTextContent("25%");

    // Rows that are not downloading, and ids that have no row at all.
    await progress(WHISPER_SMALL.id, 900, 1000);
    await progress("silero-vad", 500, 1000);
    expect(
      within(await row(WHISPER_SMALL)).queryByRole("progressbar"),
    ).toBeNull();
    expect(screen.getAllByRole("progressbar")).toHaveLength(1);
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "25");

    await progress(PACK.id, 666, 1000);
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "67");
    expect(pack).toHaveTextContent("67%");
  });

  it("fr_1_2_a_progress_event_without_a_total_shows_zero_percent", async () => {
    const { progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 10, 0);
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "0");
    expect(pack).toHaveTextContent("0%");
    expect(pack).not.toHaveTextContent("Finishing");
  });

  it("fr_1_2_only_one_download_runs_at_a_time", async () => {
    const { backend } = renderModels();
    await startDownload(PACK);
    const small = await row(WHISPER_SMALL);
    const other = button(small, `Download ${WHISPER_SMALL.label}`);
    expect(other).toBeDisabled();
    expect(
      button(await row(PACK_DE_FR), `Download ${PACK_DE_FR.label}`),
    ).toBeDisabled();

    fireEvent.click(other);
    await settle();
    expect(backend.download).toHaveBeenCalledTimes(1);
  });

  it("fr_1_2_a_completed_download_marks_the_row_installed", async () => {
    const { backend, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 500, 1000);

    backend.setInstalled(PACK.id, true);
    await progress(PACK.id, 1000, 1000);

    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(button(pack, `Delete ${PACK.label}`)).toBeEnabled();
    expect(
      within(pack).queryByRole("button", { name: `Download ${PACK.label}` }),
    ).toBeNull();
    // The other rows are free again.
    expect(
      button(await row(WHISPER_SMALL), `Download ${WHISPER_SMALL.label}`),
    ).toBeEnabled();
  });

  it("fr_1_2_waits_for_the_backend_to_report_the_model_before_showing_installed", async () => {
    const { backend, progress } = renderModels();
    const pack = await startDownload(PACK);
    const listed = backend.list.mock.calls.length;

    // All bytes arrived; verification and unpacking are still running.
    await progress(PACK.id, 1000, 1000);
    expect(pack).toHaveTextContent("Finishing…");
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "100");
    expect(within(pack).queryByText("Installed")).toBeNull();
    await waitFor(() =>
      expect(backend.list.mock.calls.length).toBeGreaterThan(listed + 1),
    );
    expect(within(pack).queryByText("Installed")).toBeNull();
    expect(button(pack, `Cancel download of ${PACK.label}`)).toBeEnabled();

    backend.setInstalled(PACK.id, true);
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
    expect(within(pack).queryByRole("progressbar")).toBeNull();
  });

  it("fr_1_2_more_received_than_announced_still_counts_as_finishing", async () => {
    const { progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 1040, 1000);
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "100");
    expect(pack).toHaveTextContent("Finishing…");
  });

  it("fr_1_2_keeps_checking_when_a_recheck_fails", async () => {
    const { backend, progress } = renderModels();
    const pack = await startDownload(PACK);
    backend.list.mockRejectedValueOnce(
      apiError("ASR-LOAD", "models directory busy"),
    );
    await progress(PACK.id, 1000, 1000);
    expect(within(pack).queryByRole("alert")).toBeNull();

    backend.setInstalled(PACK.id, true);
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("fr_1_2_cancel_stops_the_download_and_returns_the_row_to_not_installed", async () => {
    const { backend, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 400, 1000);

    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await settle();
    expect(backend.cancel).toHaveBeenCalledExactlyOnceWith(PACK.id);
    expect(within(pack).getByText("Not installed")).toBeInTheDocument();
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(button(pack, `Download ${PACK.label}`)).toBeEnabled();
    expect(
      button(await row(WHISPER_SMALL), `Download ${WHISPER_SMALL.label}`),
    ).toBeEnabled();

    // An event already in flight when the download was cancelled.
    await progress(PACK.id, 450, 1000);
    expect(within(pack).queryByRole("progressbar")).toBeNull();
  });

  it("fr_1_2_cancel_also_ends_the_finishing_state", async () => {
    const { backend, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 1000, 1000);
    expect(pack).toHaveTextContent("Finishing…");

    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await settle();
    expect(backend.cancel).toHaveBeenCalledExactlyOnceWith(PACK.id);
    expect(pack).not.toHaveTextContent("Finishing…");
    expect(button(pack, `Download ${PACK.label}`)).toBeEnabled();
  });

  it("fr_1_2_a_failed_cancel_keeps_the_download_and_reports_the_code", async () => {
    const { backend } = renderModels();
    const pack = await startDownload(PACK);
    backend.cancel.mockRejectedValueOnce(
      apiError("DB-IO", "IPC model download lock failed"),
    );

    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Could not cancel (DB-IO)");
    expect(alert).not.toHaveTextContent("lock failed");
    expect(bar(pack, PACK)).toBeInTheDocument();
    expect(button(pack, `Cancel download of ${PACK.label}`)).toBeEnabled();
  });

  it("fr_1_2_a_rejected_download_shows_the_code_and_a_working_retry", async () => {
    const { backend, progress } = renderModels();
    backend.download.mockRejectedValueOnce(
      apiError(
        "ASR-LOAD",
        "model download already active: tinyasr-en-es-it-pt",
      ),
    );
    const pack = await startDownload(PACK);

    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed (ASR-LOAD)");
    expect(alert).not.toHaveTextContent("already active");
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(within(pack).getByText("Not installed")).toBeInTheDocument();
    // A failed download no longer blocks the other rows.
    expect(
      button(await row(WHISPER_SMALL), `Download ${WHISPER_SMALL.label}`),
    ).toBeEnabled();

    fireEvent.click(button(pack, `Retry download of ${PACK.label}`));
    await settle();
    expect(backend.download).toHaveBeenCalledTimes(2);
    expect(backend.download).toHaveBeenLastCalledWith(PACK.id);
    expect(within(pack).queryByRole("alert")).toBeNull();
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "0");

    backend.setInstalled(PACK.id, true);
    await progress(PACK.id, 1000, 1000);
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
  });

  it("fr_1_2_a_rejection_without_a_code_still_reads_as_a_failed_download", async () => {
    const { backend } = renderModels();
    backend.download.mockRejectedValueOnce(new Error("bridge offline"));
    const pack = await startDownload(PACK);

    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed");
    expect(alert).not.toHaveTextContent("(");
    expect(alert).not.toHaveTextContent("bridge offline");
    expect(button(pack, `Retry download of ${PACK.label}`)).toBeEnabled();
  });

  it("fr_1_2_a_background_failure_event_fails_the_active_download", async () => {
    const { emit, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 300, 1000);

    await emit("app:error", {
      code: "ASR-LOAD",
      message:
        "checksum mismatch for /Users/someone/models/en-es-it-pt.tzf.part",
      recoverable: true,
    });
    const alert = within(pack).getByRole("alert");
    expect(alert).toHaveTextContent("Download failed (ASR-LOAD)");
    expect(alert).not.toHaveTextContent("someone");
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(within(pack).getByText("Not installed")).toBeInTheDocument();
    expect(button(pack, `Retry download of ${PACK.label}`)).toBeEnabled();

    // Nothing the dead download still sends revives it.
    await progress(PACK.id, 350, 1000);
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(within(pack).getByRole("alert")).toBeInTheDocument();
  });

  it("fr_1_2_a_failure_during_verification_ends_the_finishing_state", async () => {
    const { emit, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 1000, 1000);
    expect(pack).toHaveTextContent("Finishing…");

    await emit("app:error", {
      code: "ASR-LOAD",
      message: "checksum mismatch",
      recoverable: true,
    });
    expect(within(pack).getByRole("alert")).toHaveTextContent(
      "Download failed (ASR-LOAD)",
    );
    expect(pack).not.toHaveTextContent("Finishing…");
    expect(within(pack).queryByText("Installed")).toBeNull();
  });

  it("fr_1_2_errors_that_are_not_download_failures_leave_downloads_alone", async () => {
    const { emit, progress } = renderModels();
    await row(PACK);
    // No download is running: a model-load error belongs to dictation.
    await emit("app:error", {
      code: "ASR-LOAD",
      message: "bad model",
      recoverable: true,
    });
    expect(screen.queryByRole("alert")).toBeNull();

    const pack = await startDownload(PACK);
    await progress(PACK.id, 300, 1000);
    await emit("app:error", {
      code: "MIC-DEV",
      message: "device lost",
      recoverable: true,
    });
    expect(screen.queryByRole("alert")).toBeNull();
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "30");
  });
});

describe("Models panel delete (FR-1.2 / T3.19)", () => {
  it("fr_1_2_delete_asks_for_confirmation_and_keep_changes_nothing", async () => {
    const { backend } = renderModels([installed(PACK), WHISPER_SMALL]);
    const pack = await row(PACK);

    fireEvent.click(button(pack, `Delete ${PACK.label}`));
    expect(within(pack).getByText(`Delete ${PACK.label}?`)).toBeInTheDocument();
    expect(button(pack, "Confirm delete")).toBeEnabled();
    expect(backend.remove).not.toHaveBeenCalled();

    fireEvent.click(button(pack, "Keep model"));
    await settle();
    expect(backend.remove).not.toHaveBeenCalled();
    expect(within(pack).queryByText(`Delete ${PACK.label}?`)).toBeNull();
    expect(within(pack).getByText("Installed")).toBeInTheDocument();
    expect(button(pack, `Delete ${PACK.label}`)).toBeEnabled();
  });

  it("fr_1_2_a_confirmed_delete_removes_the_model_and_returns_the_row_to_not_installed", async () => {
    const { backend } = renderModels([
      installed(PACK),
      installed(WHISPER_SMALL),
    ]);
    const pack = await row(PACK);

    fireEvent.click(button(pack, `Delete ${PACK.label}`));
    fireEvent.click(button(pack, "Confirm delete"));

    await waitFor(() =>
      expect(within(pack).getByText("Not installed")).toBeInTheDocument(),
    );
    expect(backend.remove).toHaveBeenCalledExactlyOnceWith(PACK.id);
    expect(button(pack, `Download ${PACK.label}`)).toBeEnabled();
    expect(
      within(pack).queryByRole("button", { name: `Delete ${PACK.label}` }),
    ).toBeNull();
    expect(within(pack).queryByText(`Delete ${PACK.label}?`)).toBeNull();
    // Only that model.
    expect(
      within(await row(WHISPER_SMALL)).getByText("Installed"),
    ).toBeInTheDocument();
  });

  it("fr_1_2_a_failed_delete_keeps_the_model_and_shows_the_code", async () => {
    const { backend } = renderModels([installed(PACK)]);
    backend.remove.mockRejectedValueOnce(
      apiError(
        "ASR-LOAD",
        "cannot remove /Users/someone/models/en-es-it-pt.tzf",
      ),
    );
    const pack = await row(PACK);

    fireEvent.click(button(pack, `Delete ${PACK.label}`));
    fireEvent.click(button(pack, "Confirm delete"));

    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Delete failed (ASR-LOAD)");
    expect(alert).not.toHaveTextContent("someone");
    expect(within(pack).getByText("Installed")).toBeInTheDocument();
    expect(button(pack, `Delete ${PACK.label}`)).toBeEnabled();
  });
});

describe("Models panel lifecycle (FR-1.2 / T3.19)", () => {
  it("fr_1_2_lists_models_even_without_an_event_transport", async () => {
    const backend = fakeModelBackend(ALL);
    const noTransport = (async () => {
      throw new Error("no Tauri runtime");
    }) as never;
    render(<Models list={backend.list} eventListener={noTransport} />);
    expect(await row(PACK)).toBeInTheDocument();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("fr_1_2_unmounting_unsubscribes_and_stops_rechecking", async () => {
    vi.useFakeTimers();
    const { backend, bus, progress, unmount } = renderModels();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(bus.listenerCount("model:download:progress")).toBe(1);
    expect(bus.listenerCount("app:error")).toBe(1);

    fireEvent.click(
      screen.getByRole("button", { name: `Download ${PACK.label}` }),
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    await progress(PACK.id, 1000, 1000);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(20);
    });
    const listed = backend.list.mock.calls.length;
    expect(listed).toBeGreaterThan(2);

    unmount();
    expect(bus.listenerCount("model:download:progress")).toBe(0);
    expect(bus.listenerCount("app:error")).toBe(0);
    await vi.advanceTimersByTimeAsync(200);
    expect(backend.list).toHaveBeenCalledTimes(listed);
  });

  it("fr_1_2_a_subscription_that_resolves_after_unmount_is_released", async () => {
    const backend = fakeModelBackend(ALL);
    const pending: Array<(dispose: () => void) => void> = [];
    const slowTransport = (() =>
      new Promise<() => void>((resolve) => {
        pending.push(resolve);
      })) as never;
    const { unmount } = render(
      <Models list={backend.list} eventListener={slowTransport} />,
    );
    await row(PACK);
    unmount();

    const dispose = vi.fn();
    await act(async () => pending.forEach((resolve) => resolve(dispose)));
    expect(pending.length).toBeGreaterThan(0);
    expect(dispose).toHaveBeenCalledTimes(pending.length);
  });
});
