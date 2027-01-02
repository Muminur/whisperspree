// FR-5.4 onboarding. T3.19 adds the "Download speech model" step.
//
// CONTRACT FOR THE IMPLEMENTER (T3.19)
// ------------------------------------
// `OnboardingWindow` keeps `check` / `open` and gains:
//   onFinish?: () => void   default: close this window with
//                           `getCurrentWindow().close()`; a refused or missing
//                           window API must be swallowed, never thrown
//   recheckMs?: number      default 500 (see below)
// The step itself is suggested as `src/windows/onboarding/steps/ModelStep.tsx`
// (exported from `./onboarding` like `PermissionStep`); these tests only go
// through `OnboardingWindow`, which runs the step on ipc.listModels /
// downloadModel / cancelDownload and `listen` from @tauri-apps/api/event.
//
// The model is the first listed tinyasr model whose `languages` include "en".
// Completion and failure follow the backend (see Models.test.tsx): progress is
// `model:download:progress`; there is no completion event, so once
// `received >= total` the list is re-read, and re-read every `recheckMs`, until
// the model is installed; a background failure is `app:error` code "ASR-LOAD".
// Show codes, never backend messages (PRD §12 P-3).
//
// Roles, names and texts the tests rely on:
//   region "Speech model", placed after the region "Required permissions"
//     heading (level 2) "Download speech model"
//     not installed: the model label, "about <n> MB" (decimal, rounded, from
//       `sizeBytes`), "on-device", and "Nothing is downloaded until …"
//     button "Download speech model"
//     progressbar "Speech model download progress" aria-valuenow 0..100,
//       text "Finishing…" once received >= total
//     button "Cancel download"
//     text "Speech model installed" when installed (also when it already was)
//     alert "Download failed (<CODE>)" / "Download failed", button "Retry download"
//     alert "Could not cancel (<CODE>)"
//     alert "Speech models could not be listed (<CODE>)", button "Try again"
//     text "No speech model is available to download" when no such model is listed
//     button "Skip for now" -> text "Dictation will report the missing speech
//       model …"; offered whenever the model is not installed and not downloading
//   button "Finish setup": disabled until the model is installed or the step
//     was skipped; calls `onFinish`

const { close, getCurrentWindow } = vi.hoisted(() => {
  const close = vi.fn().mockResolvedValue(undefined);
  return { close, getCurrentWindow: vi.fn(() => ({ close })) };
});
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow }));
// The model commands and the event transport are the mocked boundaries; both
// forward to per-test fakes created in `beforeEach`.
vi.mock("@tauri-apps/api/event", () => ({
  listen: (name: string, handler: never) => bus.listen(name, handler),
}));
vi.mock("../lib/ipc", async (orig) => ({
  ...(await orig<typeof import("../lib/ipc")>()),
  listModels: () => backend.list(),
  downloadModel: (id: string) => backend.download(id),
  cancelDownload: (id: string) => backend.cancel(id),
}));

import { act, cleanup, render, screen, fireEvent, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { ModelInfo, PermissionSnapshot } from "../lib/ipc";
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
} from "../test-support/modelBackend";
import { OnboardingWindow } from "./onboarding";

let backend: FakeModelBackend;
let bus: FakeEventBus;

beforeEach(() => {
  backend = fakeModelBackend([WHISPER_SMALL, PACK_DE_FR, PACK]);
  bus = fakeEventBus();
  close.mockReset().mockResolvedValue(undefined);
  getCurrentWindow.mockReset().mockImplementation(() => ({ close }));
});

describe("OnboardingWindow", () => {
  afterEach(() => cleanup());
  it("fr_5_4_lists_permission states and opens the matching pane", async () => {
    const open = vi.fn().mockResolvedValue(undefined);
    render(<OnboardingWindow check={async () => ({ microphone: "granted", inputMonitoring: "denied", accessibility: "undetermined" })} open={open} />);
    await waitFor(() => expect(screen.getByTestId("state-microphone")).toHaveTextContent("granted"));
    fireEvent.click(screen.getByTestId("permission-inputMonitoring").querySelector("button")!);
    expect(open).toHaveBeenCalledWith("inputMonitoring");
  });

  it("fr_5_4_rechecks after a permission-check failure", async () => {
    const check = vi.fn().mockRejectedValue(new Error("denied"));
    render(<OnboardingWindow check={check} open={vi.fn()} />);
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("could not be checked"));
    fireEvent.click(screen.getByRole("button", { name: "Recheck permissions" }));
    expect(check).toHaveBeenCalledTimes(2);
  });

  it("fr_5_4_surfaces a failed permission deep link", async () => {
    render(<OnboardingWindow check={async () => ({ microphone: "denied", inputMonitoring: "granted", accessibility: "granted" })} open={async () => { throw new Error("pane failed"); }} />);
    await waitFor(() => expect(screen.getByTestId("state-microphone")).toHaveTextContent("denied"));
    fireEvent.click(screen.getByTestId("permission-microphone").querySelector("button")!);
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("Could not open Microphone settings"));
  });
});

describe("Onboarding speech model step (FR-5.4 / T3.19)", () => {
  afterEach(() => cleanup());

  const granted: PermissionSnapshot = {
    microphone: "granted",
    inputMonitoring: "granted",
    accessibility: "granted",
  };
  /** Let every pending promise chain and its state updates finish. */
  const settle = () => act(() => new Promise<void>((resolve) => setTimeout(resolve, 0)));

  async function renderOnboarding(props: { onFinish?: () => void; recheckMs?: number } = {}) {
    const utils = render(
      <OnboardingWindow check={async () => granted} open={vi.fn()} recheckMs={5} {...props} />,
    );
    await settle();
    return utils;
  }

  const step = () => screen.getByRole("region", { name: "Speech model" });
  const stepButton = (name: string) => within(step()).getByRole("button", { name });
  const noStepButton = (name: string) =>
    expect(within(step()).queryByRole("button", { name })).toBeNull();
  const finish = () => screen.getByRole("button", { name: "Finish setup" });
  const bar = () => within(step()).getByRole("progressbar", { name: "Speech model download progress" });
  const emit = (name: string, payload: unknown) => act(async () => bus.emit(name, payload));
  const progress = (id: string, received: number, total: number) =>
    emit("model:download:progress", { id, received, total });
  const loadFailure = { code: "ASR-LOAD", message: "checksum mismatch", recoverable: true };

  async function pressDownload() {
    fireEvent.click(stepButton("Download speech model"));
    await settle();
  }

  it("fr_5_4_model_step_follows_the_permission_steps_and_explains_the_download", async () => {
    await renderOnboarding();
    const permissions = screen.getByRole("region", { name: "Required permissions" });
    expect(
      permissions.compareDocumentPosition(step()) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    expect(
      within(step()).getByRole("heading", { level: 2, name: "Download speech model" }),
    ).toBeInTheDocument();

    expect(step()).toHaveTextContent(PACK.label);
    expect(step()).toHaveTextContent("about 34 MB");
    expect(step()).toHaveTextContent(/on-device/i);
    expect(step()).toHaveTextContent(/nothing is downloaded until/i);
    // The permission steps are still there.
    for (const key of ["microphone", "inputMonitoring", "accessibility"]) {
      expect(screen.getByTestId(`permission-${key}`)).toBeInTheDocument();
    }
  });

  it("fr_5_4_model_step_states_the_size_the_backend_reports", async () => {
    backend = fakeModelBackend([{ ...PACK, sizeBytes: 52_400_000 }]);
    await renderOnboarding();
    expect(step()).toHaveTextContent("about 52 MB");
    expect(step()).not.toHaveTextContent("34 MB");
  });

  it("fr_5_4_nothing_is_downloaded_until_the_button_is_pressed", async () => {
    await renderOnboarding();
    expect(backend.download).not.toHaveBeenCalled();
    expect(within(step()).queryByRole("progressbar")).toBeNull();
    expect(finish()).toBeDisabled();

    await pressDownload();
    // The English pack, not the first tinyasr entry of the list.
    expect(backend.download).toHaveBeenCalledExactlyOnceWith(PACK.id);
    expect(bar()).toHaveAttribute("aria-valuenow", "0");
    noStepButton("Download speech model");
    noStepButton("Skip for now");
    expect(finish()).toBeDisabled();
  });

  it("fr_5_4_model_step_shows_progress_for_its_own_download_only", async () => {
    await renderOnboarding();
    await pressDownload();

    await progress(PACK.id, 400, 1000);
    expect(bar()).toHaveAttribute("aria-valuenow", "40");
    await progress(WHISPER_SMALL.id, 900, 1000);
    await progress(PACK.id, 0, 0);
    expect(bar()).toHaveAttribute("aria-valuenow", "0");
    await progress(PACK.id, 750, 1000);
    expect(bar()).toHaveAttribute("aria-valuenow", "75");
    expect(finish()).toBeDisabled();
  });

  it("fr_5_4_progress_before_download_is_pressed_is_ignored", async () => {
    await renderOnboarding();
    await progress(PACK.id, 400, 1000);
    expect(within(step()).queryByRole("progressbar")).toBeNull();
    expect(stepButton("Download speech model")).toBeEnabled();
  });

  it("fr_5_4_a_successful_download_marks_the_step_done_and_enables_finish", async () => {
    await renderOnboarding();
    await pressDownload();
    backend.setInstalled(PACK.id, true);
    await progress(PACK.id, 1000, 1000);

    await waitFor(() => expect(step()).toHaveTextContent("Speech model installed"));
    expect(within(step()).queryByRole("progressbar")).toBeNull();
    noStepButton("Download speech model");
    noStepButton("Skip for now");
    noStepButton("Cancel download");
    expect(finish()).toBeEnabled();
  });

  it("fr_5_4_finish_waits_until_the_backend_reports_the_model_installed", async () => {
    await renderOnboarding();
    await pressDownload();
    const listed = backend.list.mock.calls.length;

    await progress(PACK.id, 1000, 1000);
    expect(step()).toHaveTextContent("Finishing…");
    expect(bar()).toHaveAttribute("aria-valuenow", "100");
    await waitFor(() => expect(backend.list.mock.calls.length).toBeGreaterThan(listed + 1));
    expect(step()).not.toHaveTextContent("Speech model installed");
    expect(finish()).toBeDisabled();

    // A recheck that fails is simply tried again.
    backend.list.mockRejectedValueOnce(apiError("ASR-LOAD", "models directory busy"));
    backend.setInstalled(PACK.id, true);
    await waitFor(() => expect(step()).toHaveTextContent("Speech model installed"));
    expect(within(step()).queryByRole("alert")).toBeNull();
    expect(finish()).toBeEnabled();
  });

  it("fr_5_4_a_rejected_download_shows_the_code_and_a_working_retry", async () => {
    backend.download.mockRejectedValueOnce(
      apiError("ASR-LOAD", "cannot write /Users/someone/models/en-es-it-pt.tzf.part"),
    );
    await renderOnboarding();
    await pressDownload();

    const alert = within(step()).getByRole("alert");
    expect(alert).toHaveTextContent("Download failed (ASR-LOAD)");
    expect(alert).not.toHaveTextContent("someone");
    expect(within(step()).queryByRole("progressbar")).toBeNull();
    expect(finish()).toBeDisabled();
    expect(stepButton("Skip for now")).toBeEnabled();

    fireEvent.click(stepButton("Retry download"));
    await settle();
    expect(backend.download).toHaveBeenCalledTimes(2);
    expect(backend.download).toHaveBeenLastCalledWith(PACK.id);
    expect(within(step()).queryByRole("alert")).toBeNull();
    expect(bar()).toHaveAttribute("aria-valuenow", "0");

    backend.setInstalled(PACK.id, true);
    await progress(PACK.id, 1000, 1000);
    await waitFor(() => expect(finish()).toBeEnabled());
  });

  it("fr_5_4_a_download_rejection_without_a_code_still_reads_cleanly", async () => {
    backend.download.mockRejectedValueOnce(new Error("bridge offline"));
    await renderOnboarding();
    await pressDownload();

    const alert = within(step()).getByRole("alert");
    expect(alert).toHaveTextContent("Download failed");
    expect(alert).not.toHaveTextContent("(");
    expect(alert).not.toHaveTextContent("bridge offline");
    expect(stepButton("Retry download")).toBeEnabled();
  });

  it("fr_5_4_a_background_failure_event_fails_the_download_and_offers_retry", async () => {
    await renderOnboarding();
    await pressDownload();
    await progress(PACK.id, 300, 1000);

    // Another subsystem's error is not this download's.
    await emit("app:error", { code: "MIC-DEV", message: "device lost", recoverable: true });
    expect(within(step()).queryByRole("alert")).toBeNull();
    expect(bar()).toHaveAttribute("aria-valuenow", "30");

    // The backend lets go of the download, then reports why. While the list
    // still showed it running, the error would be somebody else's.
    backend.setDownloading(PACK.id, false);
    await emit("app:error", loadFailure);
    const alert = await within(step()).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed (ASR-LOAD)");
    expect(alert).not.toHaveTextContent("checksum");
    expect(within(step()).queryByRole("progressbar")).toBeNull();
    expect(stepButton("Retry download")).toBeEnabled();
    expect(finish()).toBeDisabled();

    // Nothing the dead download still sends revives it.
    await progress(PACK.id, 350, 1000);
    expect(within(step()).queryByRole("progressbar")).toBeNull();
  });

  it("fr_5_4_a_download_started_in_another_window_is_shown_and_can_be_cancelled", async () => {
    // Settings started it; onboarding opens while it runs.
    backend = fakeModelBackend([WHISPER_SMALL, downloading(PACK)]);
    await renderOnboarding();

    expect(bar()).not.toHaveAttribute("aria-valuenow");
    expect(step()).toHaveTextContent("Downloading…");
    noStepButton("Download speech model");
    noStepButton("Skip for now");
    expect(finish()).toBeDisabled();
    expect(backend.download).not.toHaveBeenCalled();

    await progress(PACK.id, 250, 1000);
    expect(bar()).toHaveAttribute("aria-valuenow", "25");
    expect(step()).toHaveTextContent("25%");

    fireEvent.click(stepButton("Cancel download"));
    await settle();
    expect(backend.cancel).toHaveBeenCalledExactlyOnceWith(PACK.id);
    expect(within(step()).queryByRole("progressbar")).toBeNull();
    expect(stepButton("Download speech model")).toBeEnabled();
  });

  it("fr_5_4_a_download_started_in_another_window_finishes_the_step", async () => {
    backend = fakeModelBackend([WHISPER_SMALL, downloading(PACK)]);
    await renderOnboarding();
    expect(bar()).toBeInTheDocument();

    // No progress event arrives any more: the list is what tells.
    backend.setInstalled(PACK.id, true);
    await waitFor(() => expect(step()).toHaveTextContent("Speech model installed"));
    expect(within(step()).queryByRole("alert")).toBeNull();
    expect(finish()).toBeEnabled();
  });

  it("fr_5_4_a_refused_download_that_another_window_is_running_is_adopted", async () => {
    await renderOnboarding();
    backend.setDownloading(PACK.id, true);
    backend.download.mockRejectedValueOnce(
      apiError("ASR-LOAD", "model download already active: tinyasr-en-es-it-pt"),
    );

    await pressDownload();
    await waitFor(() => expect(step()).toHaveTextContent("Downloading…"));
    expect(within(step()).queryByRole("alert")).toBeNull();
    expect(bar()).not.toHaveAttribute("aria-valuenow");
    expect(stepButton("Cancel download")).toBeEnabled();
  });

  it("fr_5_4_a_download_that_ends_without_a_word_fails_and_offers_retry", async () => {
    await renderOnboarding();
    await pressDownload();
    await progress(PACK.id, 1000, 1000);
    expect(step()).toHaveTextContent("Finishing…");

    // The task ended: nothing installed, nothing downloading, no `app:error`.
    backend.setDownloading(PACK.id, false);
    const alert = await within(step()).findByRole("alert");
    expect(alert).toHaveTextContent("Download failed");
    expect(alert).not.toHaveTextContent("(");
    expect(step()).not.toHaveTextContent("Finishing…");
    expect(finish()).toBeDisabled();

    fireEvent.click(stepButton("Retry download"));
    await settle();
    expect(backend.download).toHaveBeenCalledTimes(2);
    expect(within(step()).queryByRole("alert")).toBeNull();
  });

  it("fr_5_4_a_cancel_that_lost_to_the_install_marks_the_step_done", async () => {
    await renderOnboarding();
    await pressDownload();
    await progress(PACK.id, 1000, 1000);
    backend.cancel.mockImplementationOnce(async (id: string) => backend.setInstalled(id, true));

    fireEvent.click(stepButton("Cancel download"));
    await waitFor(() => expect(step()).toHaveTextContent("Speech model installed"));
    expect(finish()).toBeEnabled();
  });

  it("fr_5_4_a_model_load_error_with_no_download_running_is_not_shown_in_the_step", async () => {
    await renderOnboarding();
    await emit("app:error", loadFailure);
    expect(within(step()).queryByRole("alert")).toBeNull();
    expect(stepButton("Download speech model")).toBeEnabled();
  });

  it("fr_5_4_a_failure_during_verification_ends_the_finishing_state", async () => {
    await renderOnboarding();
    await pressDownload();
    await progress(PACK.id, 1000, 1000);
    expect(step()).toHaveTextContent("Finishing…");

    backend.setDownloading(PACK.id, false);
    await emit("app:error", loadFailure);
    expect(await within(step()).findByRole("alert")).toHaveTextContent("Download failed (ASR-LOAD)");
    expect(step()).not.toHaveTextContent("Finishing…");
    expect(finish()).toBeDisabled();
  });

  it("fr_5_4_the_download_can_be_cancelled_back_to_the_start", async () => {
    await renderOnboarding();
    await pressDownload();
    await progress(PACK.id, 300, 1000);

    fireEvent.click(stepButton("Cancel download"));
    await settle();
    expect(backend.cancel).toHaveBeenCalledExactlyOnceWith(PACK.id);
    expect(within(step()).queryByRole("progressbar")).toBeNull();
    expect(stepButton("Download speech model")).toBeEnabled();
    expect(stepButton("Skip for now")).toBeEnabled();
    expect(finish()).toBeDisabled();

    await progress(PACK.id, 350, 1000);
    expect(within(step()).queryByRole("progressbar")).toBeNull();
  });

  it("fr_5_4_a_failed_cancel_keeps_the_download_and_reports_the_code", async () => {
    await renderOnboarding();
    await pressDownload();
    backend.cancel.mockRejectedValueOnce(apiError("DB-IO", "IPC model download lock failed"));

    fireEvent.click(stepButton("Cancel download"));
    await settle();
    const alert = within(step()).getByRole("alert");
    expect(alert).toHaveTextContent("Could not cancel (DB-IO)");
    expect(alert).not.toHaveTextContent("lock failed");
    expect(bar()).toBeInTheDocument();
    expect(stepButton("Cancel download")).toBeEnabled();
  });

  it("fr_5_4_the_model_step_can_be_skipped_and_says_dictation_will_report_it", async () => {
    await renderOnboarding();
    fireEvent.click(stepButton("Skip for now"));

    expect(step()).toHaveTextContent(/dictation will report the missing speech model/i);
    expect(finish()).toBeEnabled();
    await settle();
    expect(backend.download).not.toHaveBeenCalled();
  });

  it("fr_5_4_an_already_installed_model_shows_the_step_as_done", async () => {
    backend = fakeModelBackend([installed(PACK), WHISPER_SMALL]);
    await renderOnboarding();

    expect(step()).toHaveTextContent("Speech model installed");
    noStepButton("Download speech model");
    noStepButton("Skip for now");
    expect(finish()).toBeEnabled();
    expect(backend.download).not.toHaveBeenCalled();
  });

  it("fr_5_4_a_failed_model_listing_can_be_retried_or_skipped", async () => {
    backend.list.mockRejectedValueOnce(
      apiError("ASR-LOAD", "manifest /Users/someone/models unreadable"),
    );
    await renderOnboarding();

    const alert = within(step()).getByRole("alert");
    expect(alert).toHaveTextContent("Speech models could not be listed (ASR-LOAD)");
    expect(alert).not.toHaveTextContent("someone");
    noStepButton("Download speech model");
    expect(stepButton("Skip for now")).toBeEnabled();
    expect(finish()).toBeDisabled();

    fireEvent.click(stepButton("Try again"));
    await settle();
    expect(within(step()).queryByRole("alert")).toBeNull();
    expect(stepButton("Download speech model")).toBeEnabled();
    expect(step()).toHaveTextContent("about 34 MB");
  });

  it("fr_5_4_a_model_listing_failure_without_a_code_still_reads_cleanly", async () => {
    backend.list.mockRejectedValueOnce(new Error("bridge offline"));
    await renderOnboarding();
    const alert = within(step()).getByRole("alert");
    expect(alert).toHaveTextContent("Speech models could not be listed");
    expect(alert).not.toHaveTextContent("(");
    expect(alert).not.toHaveTextContent("bridge offline");
  });

  it("fr_5_4_without_an_english_pack_the_step_only_offers_to_skip", async () => {
    const others: ModelInfo[] = [WHISPER_SMALL, PACK_DE_FR];
    backend = fakeModelBackend(others);
    await renderOnboarding();

    expect(step()).toHaveTextContent("No speech model is available to download");
    noStepButton("Download speech model");
    expect(finish()).toBeDisabled();
    fireEvent.click(stepButton("Skip for now"));
    expect(finish()).toBeEnabled();
  });

  it("fr_5_4_finish_setup_calls_the_finish_handler_once", async () => {
    const onFinish = vi.fn();
    backend = fakeModelBackend([installed(PACK)]);
    await renderOnboarding({ onFinish });
    expect(onFinish).not.toHaveBeenCalled();

    fireEvent.click(finish());
    expect(onFinish).toHaveBeenCalledTimes(1);
    expect(close).not.toHaveBeenCalled();
  });

  it("fr_5_4_finish_setup_closes_the_onboarding_window_by_default", async () => {
    backend = fakeModelBackend([installed(PACK)]);
    await renderOnboarding();
    fireEvent.click(finish());
    await settle();
    expect(close).toHaveBeenCalledTimes(1);
  });

  it("fr_5_4_a_refused_window_close_is_handled", async () => {
    // The ACL can refuse the call; someone has to take the rejection.
    // Made only when `close` is called, as the real refusal would be.
    const handlers: Array<{ mock: { calls: unknown[] } }> = [];
    close.mockImplementationOnce(() => {
      const rejection = Promise.reject(new Error("window call not allowed"));
      handlers.push(vi.spyOn(rejection, "catch"), vi.spyOn(rejection, "then"));
      return rejection;
    });
    backend = fakeModelBackend([installed(PACK)]);
    await renderOnboarding();

    fireEvent.click(finish());
    await settle();
    expect(close).toHaveBeenCalledTimes(1);
    expect(handlers.reduce((count, spy) => count + spy.mock.calls.length, 0)).toBeGreaterThan(0);
    expect(finish()).toBeInTheDocument();
  });

  it("fr_5_4_finish_setup_without_a_window_runtime_does_not_throw", async () => {
    getCurrentWindow.mockImplementation(() => {
      throw new Error("no Tauri runtime");
    });
    backend = fakeModelBackend([installed(PACK)]);
    await renderOnboarding();

    expect(() => fireEvent.click(finish())).not.toThrow();
    await settle();
    expect(getCurrentWindow).toHaveBeenCalled();
    expect(finish()).toBeInTheDocument();
  });

  it("fr_5_4_unmounting_releases_the_model_step_subscriptions", async () => {
    const { unmount } = await renderOnboarding();
    expect(bus.listenerCount("model:download:progress")).toBeGreaterThan(0);
    expect(bus.listenerCount("app:error")).toBeGreaterThan(0);
    unmount();
    expect(bus.listenerCount("model:download:progress")).toBe(0);
    expect(bus.listenerCount("app:error")).toBe(0);
  });
});
