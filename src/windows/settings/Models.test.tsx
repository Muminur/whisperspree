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
//            recheckLimitMs?: number;                    // default 120000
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
//   - `list()` says `downloading: true` for a model whose download runs,
//     whichever window started it, and there is no other way to ask. A panel
//     that opens meanwhile adopts that download: bar without a value and the
//     text "Downloading…" until the next progress event, a working Cancel.
//     While a download runs the list is re-read every `recheckMs`: installed
//     ends it; neither installed nor downloading on two rechecks in a row
//     means its task ended without a word ("Download failed", no code); so do
//     `recheckLimitMs` of rechecks that were not answered. A `list()` that
//     never settles counts as not answered: none that decides about a download
//     is waited on longer than that, and what it says later is ignored.
//   - `download()` is refused while that model is downloading already (another
//     window): the list then says `downloading`, and the download is adopted.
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
  downloading,
  fakeEventBus,
  fakeModelBackend,
  type FakeModelBackend,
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

/** How often the panel under test rechecks a running download. */
const RECHECK_MS = 5;

function renderModels(
  models: readonly ModelInfo[] = ALL,
  options: { recheckLimitMs?: number } = {},
) {
  const backend = fakeModelBackend(models);
  const bus = fakeEventBus();
  const utils = render(
    <Models
      list={backend.list}
      download={backend.download}
      cancel={backend.cancel}
      remove={backend.remove}
      eventListener={bus.listen}
      recheckMs={RECHECK_MS}
      {...options}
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
    const { backend, emit, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 300, 1000);

    // The backend lets go of the download, then reports why.
    backend.setDownloading(PACK.id, false);
    await emit("app:error", {
      code: "ASR-LOAD",
      message:
        "checksum mismatch for /Users/someone/models/en-es-it-pt.tzf.part",
      recoverable: true,
    });
    const alert = await within(pack).findByRole("alert");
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
    const { backend, emit, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 1000, 1000);
    expect(pack).toHaveTextContent("Finishing…");

    backend.setDownloading(PACK.id, false);
    await emit("app:error", {
      code: "ASR-LOAD",
      message: "checksum mismatch",
      recoverable: true,
    });
    expect(await within(pack).findByRole("alert")).toHaveTextContent(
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

  it("fr_1_2_a_model_load_error_from_a_dictation_leaves_a_running_download_alone", async () => {
    const { backend, emit, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 300, 1000);

    // A dictation could not load its model. The download is still running,
    // and the list says so.
    await emit("app:error", {
      code: "ASR-LOAD",
      message: "bad model",
      recoverable: true,
    });
    await rechecksRan(backend);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "30");
    expect(button(pack, `Cancel download of ${PACK.label}`)).toBeEnabled();

    // It goes on to finish as if nothing had happened.
    await progress(PACK.id, 1000, 1000);
    backend.setInstalled(PACK.id, true);
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("fr_1_2_a_dictation_error_does_not_lend_its_code_to_a_later_silent_end", async () => {
    const { backend, emit } = renderModels();
    const pack = await startDownload(PACK);
    await emit("app:error", {
      code: "ASR-LOAD",
      message: "bad model",
      recoverable: true,
    });
    await rechecksRan(backend);

    // Later the task ends without a word: that failure has no code.
    backend.setDownloading(PACK.id, false);
    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed");
    expect(alert).not.toHaveTextContent("(");
  });

  it("fr_1_2_a_failure_whose_listing_cannot_be_read_still_fails_with_its_code", async () => {
    const { backend, emit } = renderModels();
    const pack = await startDownload(PACK);
    backend.setDownloading(PACK.id, false);
    // Whichever reading this hits, the error itself or a recheck.
    backend.list.mockRejectedValueOnce(apiError("DB-IO", "busy"));
    await emit("app:error", {
      code: "ASR-LOAD",
      message: "checksum mismatch",
      recoverable: true,
    });
    expect(await within(pack).findByRole("alert")).toHaveTextContent(
      "Download failed (ASR-LOAD)",
    );
  });
});

/**
 * Waits until the list was read `count` more times: that many rechecks of a
 * running download have really happened, however slow the machine is.
 */
const rechecksRan = async (backend: FakeModelBackend, count = 3) => {
  const before = backend.list.mock.calls.length;
  await waitFor(() =>
    expect(backend.list.mock.calls.length).toBeGreaterThanOrEqual(
      before + count,
    ),
  );
  await settle();
};

/**
 * For "no recheck happens any more", where there is no call to wait for:
 * lets the time of `count` rechecks pass, measured by timers of the recheck
 * period that are chained like the rechecks themselves. A recheck that was
 * due is an older timer of the same delay and so has fired, and its listing
 * was answered, before a period of this chain ends. A wall-clock wait could
 * end on a starved runner before any recheck had its turn.
 */
const timeOfRechecks = (count = 6) =>
  act(async () => {
    for (let period = 0; period < count; period += 1) {
      await new Promise<void>((resolve) => setTimeout(resolve, RECHECK_MS));
    }
  });

describe("Models panel and a download it did not start (FR-1.2 / T3.19)", () => {
  it("fr_1_2_a_download_that_is_already_running_is_shown_when_the_panel_opens", async () => {
    const { backend, progress } = renderModels([
      downloading(PACK),
      PACK_DE_FR,
      WHISPER_SMALL,
    ]);
    const pack = await row(PACK);

    // No progress event yet: the bar has no value to show.
    const adopted = bar(pack, PACK);
    expect(adopted).not.toHaveAttribute("aria-valuenow");
    expect(adopted).not.toHaveAttribute("value");
    expect(pack).toHaveTextContent("Downloading…");
    expect(pack).not.toHaveTextContent("%");
    expect(within(pack).getByText("Not installed")).toBeInTheDocument();
    expect(button(pack, `Cancel download of ${PACK.label}`)).toBeEnabled();
    expect(
      within(pack).queryByRole("button", { name: `Download ${PACK.label}` }),
    ).toBeNull();
    // One download at a time holds for a download from elsewhere too.
    expect(
      button(await row(WHISPER_SMALL), `Download ${WHISPER_SMALL.label}`),
    ).toBeDisabled();
    expect(backend.download).not.toHaveBeenCalled();

    await progress(PACK.id, 400, 1000);
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "40");
    expect(pack).toHaveTextContent("40%");
    expect(pack).not.toHaveTextContent("Downloading…");
  });

  it("fr_1_2_an_adopted_download_is_seen_to_finish_without_any_progress_event", async () => {
    const { backend } = renderModels([downloading(PACK), WHISPER_SMALL]);
    const pack = await row(PACK);
    expect(bar(pack, PACK)).toBeInTheDocument();

    // It was being verified when the panel opened: no event will come.
    backend.setInstalled(PACK.id, true);
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(
      button(await row(WHISPER_SMALL), `Download ${WHISPER_SMALL.label}`),
    ).toBeEnabled();
  });

  it("fr_1_2_an_adopted_download_can_be_cancelled", async () => {
    const { backend } = renderModels([downloading(PACK), WHISPER_SMALL]);
    const pack = await row(PACK);

    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await settle();
    expect(backend.cancel).toHaveBeenCalledExactlyOnceWith(PACK.id);
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(button(pack, `Download ${PACK.label}`)).toBeEnabled();
    await timeOfRechecks();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("fr_1_2_an_installed_model_is_never_adopted_as_a_download", async () => {
    // The download task has promoted the file and is about to end.
    renderModels([downloading(installed(PACK)), WHISPER_SMALL]);
    const pack = await row(PACK);
    expect(within(pack).getByText("Installed")).toBeInTheDocument();
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(
      button(await row(WHISPER_SMALL), `Download ${WHISPER_SMALL.label}`),
    ).toBeEnabled();
  });

  it("fr_1_2_a_refused_download_that_is_already_running_is_adopted_not_failed", async () => {
    const { backend, progress } = renderModels();
    const pack = await row(PACK);
    // Another window started it after this panel read the list.
    backend.setDownloading(PACK.id, true);
    backend.download.mockRejectedValueOnce(
      apiError(
        "ASR-LOAD",
        "model download already active: tinyasr-en-es-it-pt",
      ),
    );

    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await settle();
    // The adopted download is rechecked, and still nothing is reported.
    await rechecksRan(backend);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(bar(pack, PACK)).not.toHaveAttribute("aria-valuenow");
    expect(pack).toHaveTextContent("Downloading…");
    expect(button(pack, `Cancel download of ${PACK.label}`)).toBeEnabled();
    expect(backend.download).toHaveBeenCalledTimes(1);

    await progress(PACK.id, 900, 1000);
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "90");
    backend.setInstalled(PACK.id, true);
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
  });

  it("fr_1_2_a_refused_download_of_a_model_that_got_installed_is_not_a_failure", async () => {
    const { backend } = renderModels();
    const pack = await row(PACK);
    backend.setInstalled(PACK.id, true);
    backend.download.mockRejectedValueOnce(apiError("ASR-LOAD", "refused"));

    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
    expect(screen.queryByRole("alert")).toBeNull();
    expect(within(pack).queryByRole("progressbar")).toBeNull();
  });

  it("fr_1_2_a_failed_download_that_another_window_restarted_is_adopted_on_the_next_listing", async () => {
    const { backend, emit } = renderModels([PACK, installed(WHISPER_SMALL)]);
    const pack = await startDownload(PACK);
    backend.setDownloading(PACK.id, false);
    await emit("app:error", {
      code: "ASR-LOAD",
      message: "checksum mismatch",
      recoverable: true,
    });
    expect(await within(pack).findByRole("alert")).toBeInTheDocument();

    // Another window retries it; this panel lists again after a delete.
    backend.setDownloading(PACK.id, true);
    const small = await row(WHISPER_SMALL);
    fireEvent.click(button(small, `Delete ${WHISPER_SMALL.label}`));
    fireEvent.click(button(small, "Confirm delete"));

    await waitFor(() => expect(bar(pack, PACK)).toBeInTheDocument());
    expect(within(pack).queryByRole("alert")).toBeNull();
    expect(pack).toHaveTextContent("Downloading…");
  });

  it("fr_1_2_a_refused_download_still_fails_when_the_list_cannot_be_read", async () => {
    const { backend } = renderModels();
    const pack = await row(PACK);
    backend.download.mockRejectedValueOnce(apiError("ASR-LOAD", "refused"));
    backend.list.mockRejectedValueOnce(apiError("DB-IO", "busy"));

    fireEvent.click(button(pack, `Download ${PACK.label}`));
    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed (ASR-LOAD)");
    expect(button(pack, `Retry download of ${PACK.label}`)).toBeEnabled();
  });
});

describe("Models panel cancel and install race (FR-1.2 / T3.19)", () => {
  it("fr_1_2_a_cancel_that_lost_to_the_install_shows_the_model_installed", async () => {
    const { backend, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 1000, 1000);
    // The rename won: the cancel found nothing left to stop.
    backend.cancel.mockImplementationOnce(async (id: string) =>
      backend.setInstalled(id, true),
    );

    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
    expect(within(pack).queryByText("Not installed")).toBeNull();
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(button(pack, `Delete ${PACK.label}`)).toBeEnabled();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("fr_1_2_a_failed_cancel_of_a_download_that_finished_shows_the_model_installed", async () => {
    const { backend } = renderModels();
    const pack = await startDownload(PACK);
    backend.cancel.mockImplementationOnce(async (id: string) => {
      backend.setInstalled(id, true);
      throw apiError("ASR-LOAD", "cannot remove /Users/someone/models/x.part");
    });

    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await waitFor(() =>
      expect(within(pack).getByText("Installed")).toBeInTheDocument(),
    );
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(
      within(pack).queryByRole("button", {
        name: `Cancel download of ${PACK.label}`,
      }),
    ).toBeNull();
  });

  it("fr_1_2_rechecks_stop_once_a_download_is_cancelled", async () => {
    const { backend } = renderModels();
    const pack = await startDownload(PACK);
    backend.cancel.mockRejectedValueOnce(apiError("DB-IO", "lock failed"));
    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await within(pack).findByRole("alert");

    // Stop the rechecks of the running download from counting.
    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await settle();
    await timeOfRechecks();
    const listed = backend.list.mock.calls.length;
    await timeOfRechecks();
    expect(backend.list).toHaveBeenCalledTimes(listed);
    expect(backend.cancel).toHaveBeenCalledTimes(2);
    expect(button(pack, `Download ${PACK.label}`)).toBeEnabled();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("fr_1_2_a_cancel_in_flight_is_not_mistaken_for_a_download_that_died", async () => {
    const { backend } = renderModels();
    const pack = await startDownload(PACK);
    let finishCancel = () => {};
    backend.cancel.mockImplementationOnce(async (id: string) => {
      // The backend stops reporting the download while it cleans up.
      backend.setDownloading(id, false);
      await new Promise<void>((resolve) => {
        finishCancel = resolve;
      });
    });

    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await timeOfRechecks();
    expect(screen.queryByRole("alert")).toBeNull();

    await act(async () => finishCancel());
    await settle();
    expect(screen.queryByRole("alert")).toBeNull();
    expect(button(pack, `Download ${PACK.label}`)).toBeEnabled();
  });
});

describe("Models panel and a download that ends without a word (FR-1.2 / T3.19)", () => {
  it("fr_1_2_a_download_the_backend_no_longer_has_fails_without_a_code", async () => {
    const { backend, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 1000, 1000);
    expect(pack).toHaveTextContent("Finishing…");

    // Its task ended without installing the model and without `app:error`.
    backend.setDownloading(PACK.id, false);
    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed");
    expect(alert).not.toHaveTextContent("(");
    expect(pack).not.toHaveTextContent("Finishing…");
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(within(pack).getByText("Not installed")).toBeInTheDocument();
    expect(button(pack, `Retry download of ${PACK.label}`)).toBeEnabled();
    expect(
      button(await row(WHISPER_SMALL), `Download ${WHISPER_SMALL.label}`),
    ).toBeEnabled();

    // The rechecks have stopped.
    const listed = backend.list.mock.calls.length;
    await timeOfRechecks();
    expect(backend.list).toHaveBeenCalledTimes(listed);
  });

  it("fr_1_2_a_download_that_died_before_all_bytes_arrived_fails_too", async () => {
    const { backend, progress } = renderModels();
    const pack = await startDownload(PACK);
    await progress(PACK.id, 300, 1000);

    backend.setDownloading(PACK.id, false);
    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed");
    expect(alert).not.toHaveTextContent("(");
  });

  it("fr_1_2_the_failure_event_that_follows_the_end_of_the_task_still_names_its_code", async () => {
    vi.useFakeTimers();
    const oneRecheck = () =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(5);
      });
    const { backend, emit, progress } = renderModels();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const pack = screen.getByRole("listitem", { name: PACK.label });
    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await oneRecheck();
    await progress(PACK.id, 1000, 1000);

    // The backend releases the download just before it reports the failure:
    // one recheck that misses it is not yet the end.
    backend.setDownloading(PACK.id, false);
    await oneRecheck();
    expect(within(pack).queryByRole("alert")).toBeNull();
    expect(pack).toHaveTextContent("Finishing…");

    await emit("app:error", {
      code: "ASR-LOAD",
      message: "checksum mismatch",
      recoverable: true,
    });
    await oneRecheck();
    await oneRecheck();
    expect(within(pack).getByRole("alert")).toHaveTextContent(
      "Download failed (ASR-LOAD)",
    );
  });

  it("fr_1_2_two_rechecks_in_a_row_without_the_download_end_it", async () => {
    vi.useFakeTimers();
    const oneRecheck = () =>
      act(async () => {
        await vi.advanceTimersByTimeAsync(5);
      });
    const { backend } = renderModels();
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
    const pack = screen.getByRole("listitem", { name: PACK.label });
    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await oneRecheck();

    // Missing once, then back: the count starts again.
    backend.setDownloading(PACK.id, false);
    await oneRecheck();
    backend.setDownloading(PACK.id, true);
    await oneRecheck();
    backend.setDownloading(PACK.id, false);
    await oneRecheck();
    expect(within(pack).queryByRole("alert")).toBeNull();

    await oneRecheck();
    expect(within(pack).getByRole("alert")).toHaveTextContent(/^Download failed$/);
  });

  it("fr_1_2_a_model_that_left_the_list_ends_its_download", async () => {
    const { backend } = renderModels();
    const pack = await startDownload(PACK);
    const small = await row(WHISPER_SMALL);
    expect(button(small, `Download ${WHISPER_SMALL.label}`)).toBeDisabled();

    backend.list.mockResolvedValue([WHISPER_SMALL]);
    await waitFor(() =>
      expect(button(small, `Download ${WHISPER_SMALL.label}`)).toBeEnabled(),
    );
    expect(pack).not.toBeInTheDocument();
  });

  it("fr_1_2_rechecks_that_are_never_answered_give_up_after_the_limit", async () => {
    const { backend, progress } = renderModels(ALL, { recheckLimitMs: 40 });
    const pack = await startDownload(PACK);
    await progress(PACK.id, 1000, 1000);
    backend.list.mockRejectedValue(apiError("DB-IO", "models directory busy"));
    const listed = backend.list.mock.calls.length;

    const alert = await within(pack).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed");
    expect(alert).not.toHaveTextContent("(");
    expect(pack).not.toHaveTextContent("Finishing…");
    expect(button(pack, `Retry download of ${PACK.label}`)).toBeEnabled();
    // 40 ms of rechecks every 5 ms, not one more.
    const rechecks = backend.list.mock.calls.length - listed;
    expect(rechecks).toBeGreaterThanOrEqual(8);
    expect(rechecks).toBeLessThanOrEqual(9);
    await timeOfRechecks();
    expect(backend.list.mock.calls.length - listed).toBe(rechecks);
  });

  it("fr_1_2_an_answered_recheck_starts_the_limit_again", async () => {
    const { backend, progress } = renderModels(ALL, { recheckLimitMs: 40 });
    const pack = await startDownload(PACK);
    await progress(PACK.id, 1000, 1000);
    // Fewer unanswered rechecks in a row than the limit allows, many times.
    let call = 0;
    const answer = backend.list.getMockImplementation()!;
    backend.list.mockImplementation(async () => {
      call += 1;
      if (call % 4 !== 0) throw apiError("DB-IO", "models directory busy");
      return answer();
    });
    await waitFor(() => expect(call).toBeGreaterThan(40), { timeout: 5_000 });
    expect(screen.queryByRole("alert")).toBeNull();
    expect(pack).toHaveTextContent("Finishing…");
  });
});

describe("Models panel and a list that never answers (FR-1.2 / T3.19)", () => {
  /** The default `recheckLimitMs`. */
  const LIMIT_MS = 120_000;

  const loadError = {
    code: "ASR-LOAD",
    message: "checksum mismatch",
    recoverable: true,
  };

  /** A listing that neither resolves nor rejects. */
  const never = () => new Promise<ModelInfo[]>(() => {});

  /** Let fake time pass, with everything it sets off. */
  const pass = (ms: number) =>
    act(async () => {
      await vi.advanceTimersByTimeAsync(ms);
    });

  /** The panel on fake time, once its first listing is in. */
  async function renderListed(options: { recheckLimitMs?: number } = {}) {
    vi.useFakeTimers();
    const rendered = renderModels(ALL, options);
    await pass(0);
    const pack = screen.getByRole("listitem", { name: PACK.label });
    return { ...rendered, pack };
  }

  it("fr_1_2_a_download_whose_list_never_answers_fails_after_the_limit", async () => {
    vi.useFakeTimers();
    const { backend } = renderModels([downloading(PACK), WHISPER_SMALL]);
    // The first listing is on its way already; no later one is ever answered.
    backend.list.mockImplementation(never);
    await pass(0);
    const pack = screen.getByRole("listitem", { name: PACK.label });
    expect(pack).toHaveTextContent("Downloading…");

    await pass(LIMIT_MS - 1);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(pack).toHaveTextContent("Downloading…");

    await pass(1);
    expect(within(pack).getByRole("alert")).toHaveTextContent(/^Download failed$/);
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(button(pack, `Retry download of ${PACK.label}`)).toBeEnabled();
    const small = screen.getByRole("listitem", { name: WHISPER_SMALL.label });
    expect(button(small, `Download ${WHISPER_SMALL.label}`)).toBeEnabled();
  });

  it("fr_1_2_a_load_error_that_no_listing_confirms_still_fails_with_its_code", async () => {
    const { backend, emit, progress, pack } = await renderListed();
    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await pass(0);
    await progress(PACK.id, 300, 1000);

    const answer = backend.list.getMockImplementation()!;
    backend.list.mockImplementation(never);
    backend.setDownloading(PACK.id, false);
    await emit("app:error", loadError);

    // The next recheck, and the whole of the wait for its answer.
    await pass(RECHECK_MS + LIMIT_MS);
    expect(within(pack).getByRole("alert")).toHaveTextContent(
      "Download failed (ASR-LOAD)",
    );
    expect(within(pack).queryByRole("progressbar")).toBeNull();

    // The list answers again, and the retry runs like any download.
    backend.list.mockImplementation(answer);
    fireEvent.click(button(pack, `Retry download of ${PACK.label}`));
    await pass(2 * RECHECK_MS);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "0");
  });

  it("fr_1_2_a_refused_download_whose_list_never_answers_fails_with_the_refusal", async () => {
    const { backend, pack } = await renderListed();
    backend.download.mockRejectedValueOnce(apiError("DB-IO", "lock failed"));
    backend.list.mockImplementation(never);

    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await pass(LIMIT_MS);
    expect(within(pack).getByRole("alert")).toHaveTextContent(
      "Download failed (DB-IO)",
    );
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(button(pack, `Retry download of ${PACK.label}`)).toBeEnabled();
  });

  it("fr_1_2_a_listing_answered_after_the_limit_changes_nothing", async () => {
    const { backend, emit, pack } = await renderListed();
    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await pass(0);

    const late: Array<(models: ModelInfo[]) => void> = [];
    backend.list.mockImplementation(
      () => new Promise<ModelInfo[]>((resolve) => late.push(resolve)),
    );
    await emit("app:error", loadError);
    await pass(RECHECK_MS + LIMIT_MS);
    expect(within(pack).getByRole("alert")).toBeInTheDocument();

    // The recheck and the confirmation of the error both answer after all,
    // and both still show the download.
    expect(late).toHaveLength(2);
    await act(async () =>
      late.forEach((answer) => answer([downloading(PACK), WHISPER_SMALL])),
    );
    expect(within(pack).getByRole("alert")).toHaveTextContent(
      "Download failed (ASR-LOAD)",
    );
    expect(within(pack).queryByRole("progressbar")).toBeNull();
    expect(button(pack, `Retry download of ${PACK.label}`)).toBeEnabled();
  });

  it("fr_1_2_giving_up_on_a_refused_download_leaves_the_next_attempt_alone", async () => {
    const { backend, pack } = await renderListed({ recheckLimitMs: 1_000 });
    backend.download.mockRejectedValueOnce(apiError("DB-IO", "lock failed"));
    backend.list.mockImplementationOnce(never);
    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await pass(500);

    // The user does not wait: cancel, and start over while the list answers.
    fireEvent.click(button(pack, `Cancel download of ${PACK.label}`));
    await pass(0);
    fireEvent.click(button(pack, `Download ${PACK.label}`));

    // Past the deadline of the first attempt's listing.
    await pass(1_000);
    expect(screen.queryByRole("alert")).toBeNull();
    expect(bar(pack, PACK)).toHaveAttribute("aria-valuenow", "0");
  });

  it("fr_1_2_a_listing_keeps_no_timer_once_answered_or_unmounted", async () => {
    const { backend, pack, unmount } = await renderListed();
    fireEvent.click(button(pack, `Download ${PACK.label}`));
    await pass(20 * RECHECK_MS);
    // Only the next recheck waits: an answered listing has no deadline left.
    expect(vi.getTimerCount()).toBe(1);

    backend.list.mockImplementation(never);
    await pass(RECHECK_MS);
    // Only the deadline of the listing that is not answered.
    expect(vi.getTimerCount()).toBe(1);
    unmount();
    expect(vi.getTimerCount()).toBe(0);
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

describe("Models panel delete keeps keyboard focus (FR-1.2 / T3.19)", () => {
  /** Press a button the way a keyboard does: it has the focus. */
  const press = (target: HTMLElement) => {
    target.focus();
    fireEvent.click(target);
  };

  it("fr_1_2_asking_to_delete_moves_focus_to_confirm_delete", async () => {
    renderModels([installed(PACK), WHISPER_SMALL]);
    const pack = await row(PACK);

    press(button(pack, `Delete ${PACK.label}`));
    expect(button(pack, "Confirm delete")).toHaveFocus();
  });

  it("fr_1_2_keep_model_returns_focus_to_the_delete_button", async () => {
    renderModels([installed(PACK), WHISPER_SMALL]);
    const pack = await row(PACK);
    press(button(pack, `Delete ${PACK.label}`));

    press(button(pack, "Keep model"));
    expect(button(pack, `Delete ${PACK.label}`)).toHaveFocus();
  });

  it("fr_1_2_a_confirmed_delete_leaves_focus_on_the_download_button", async () => {
    renderModels([installed(PACK), WHISPER_SMALL]);
    const pack = await row(PACK);
    press(button(pack, `Delete ${PACK.label}`));

    press(button(pack, "Confirm delete"));
    await waitFor(() =>
      expect(within(pack).getByText("Not installed")).toBeInTheDocument(),
    );
    expect(button(pack, `Download ${PACK.label}`)).toHaveFocus();
  });

  it("fr_1_2_a_failed_delete_leaves_focus_on_the_delete_button", async () => {
    const { backend } = renderModels([installed(PACK)]);
    backend.remove.mockRejectedValueOnce(apiError("ASR-LOAD", "refused"));
    const pack = await row(PACK);
    press(button(pack, `Delete ${PACK.label}`));

    press(button(pack, "Confirm delete"));
    await within(pack).findByRole("alert");
    expect(button(pack, `Delete ${PACK.label}`)).toHaveFocus();
  });

  it("fr_1_2_focus_that_moved_on_during_a_delete_is_left_where_it_is", async () => {
    const { backend } = renderModels([installed(PACK), installed(WHISPER_SMALL)]);
    let finishRemove = () => {};
    backend.remove.mockImplementationOnce(async (id: string) => {
      await new Promise<void>((resolve) => {
        finishRemove = resolve;
      });
      backend.setInstalled(id, false);
    });
    const pack = await row(PACK);
    press(button(pack, `Delete ${PACK.label}`));
    press(button(pack, "Confirm delete"));

    const elsewhere = button(
      await row(WHISPER_SMALL),
      `Delete ${WHISPER_SMALL.label}`,
    );
    elsewhere.focus();
    await act(async () => finishRemove());
    await waitFor(() =>
      expect(within(pack).getByText("Not installed")).toBeInTheDocument(),
    );
    expect(elsewhere).toHaveFocus();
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
