import { expect, test, type Page } from "@playwright/test";

// T3.19 — the model step runs against the mock's model commands
// (src/lib/ipc.mock.ts; its contract is pinned in src/lib/ipc.mock.test.tsx):
// `list_models` offers an uninstalled TinyASR pack of about 34 MB,
// `download_model` sends progress for 0.3–1.5 s and then reports it installed,
// and `__TAURI_MOCK__.failNextDownload()` makes the next download fail with
// an `app:error` of code ASR-LOAD.
type MockedWindow = {
  __TAURI_MOCK__?: {
    invoked: Array<{ cmd: string; args: unknown }>;
    failNextDownload: () => void;
  };
};

const downloadsStarted = (page: Page) =>
  page.evaluate(
    () =>
      (window as unknown as MockedWindow).__TAURI_MOCK__!.invoked.filter(
        ({ cmd }) => cmd === "download_model",
      ).length,
  );

/** Open onboarding and wait until the model step has read the model list. */
const openModelStep = async (page: Page) => {
  await page.goto("/?e2e=1&window=onboarding");
  const step = page.getByRole("region", { name: "Speech model" });
  await expect(step.getByRole("button", { name: "Download speech model" })).toBeVisible();
  return step;
};

// A slow mock chunk: the first check must still reach the adapter.
test.beforeEach(async ({ page }) => {
  await page.route(/\/src\/lib\/ipc\.mock\.ts/, async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 500));
    await route.continue();
  });
});

// FR-5.4 onboarding flow over the mock IPC adapter.
test("fr_5_4_onboarding_lists_permissions_and_recheck_round_trips", async ({ page }) => {
  await page.goto("/?e2e=1&window=onboarding");

  for (const key of ["microphone", "inputMonitoring", "accessibility"]) {
    await expect(page.getByTestId(`permission-${key}`)).toBeVisible();
  }
  // Values only a completed permission check can produce.
  await expect(page.getByTestId("state-microphone")).toHaveText("granted");
  await expect(page.getByTestId("state-inputMonitoring")).toHaveText("denied");
  await expect(page.getByTestId("state-accessibility")).toHaveText("undetermined");

  // The mock grants on "Open Settings"; only a recheck round-trip shows it.
  await page.getByTestId("permission-accessibility").getByRole("button", { name: "Open Settings" }).click();
  await page.getByRole("button", { name: "Recheck permissions" }).click();
  await expect(page.getByTestId("state-accessibility")).toHaveText("granted");
  await expect(page.getByTestId("onboarding-content")).not.toContainText("could not be checked");
});

// FR-5.4 / T3.19: the speech model is fetched only on request.
test("fr_5_4_onboarding_downloads_the_speech_model_only_when_asked_then_allows_finishing", async ({ page }) => {
  const step = await openModelStep(page);
  const finish = page.getByRole("button", { name: "Finish setup" });

  // The permission steps come first and are still there.
  await expect(page.getByTestId("state-microphone")).toHaveText("granted");
  await expect(step.getByRole("heading", { name: "Download speech model" })).toBeVisible();
  await expect(step).toContainText("about 34 MB");
  await expect(step).toContainText(/on-device/i);
  await expect(step).toContainText(/nothing is downloaded until/i);
  await expect(finish).toBeDisabled();
  expect(await downloadsStarted(page)).toBe(0);

  await step.getByRole("button", { name: "Download speech model" }).click();
  await expect(step.getByRole("progressbar", { name: "Speech model download progress" })).toBeAttached();
  await expect(finish).toBeDisabled();

  await expect(step).toContainText("Speech model installed", { timeout: 5_000 });
  await expect(step.getByRole("progressbar")).toHaveCount(0);
  await expect(step.getByRole("button", { name: "Download speech model" })).toHaveCount(0);
  await expect(finish).toBeEnabled();
  expect(await downloadsStarted(page)).toBe(1);
});

test("fr_5_4_onboarding_model_download_failure_shows_the_code_and_retry_succeeds", async ({ page }) => {
  const step = await openModelStep(page);
  const finish = page.getByRole("button", { name: "Finish setup" });
  await page.evaluate(() => (window as unknown as MockedWindow).__TAURI_MOCK__!.failNextDownload());

  await step.getByRole("button", { name: "Download speech model" }).click();
  await expect(step.getByRole("alert")).toContainText("Download failed (ASR-LOAD)", { timeout: 5_000 });
  await expect(finish).toBeDisabled();
  await expect(step.getByRole("button", { name: "Skip for now" })).toBeVisible();

  await step.getByRole("button", { name: "Retry download" }).click();
  await expect(step).toContainText("Speech model installed", { timeout: 5_000 });
  await expect(step.getByRole("alert")).toHaveCount(0);
  await expect(finish).toBeEnabled();
  expect(await downloadsStarted(page)).toBe(2);
});

test("fr_5_4_onboarding_model_step_can_be_skipped_without_downloading", async ({ page }) => {
  const step = await openModelStep(page);
  const finish = page.getByRole("button", { name: "Finish setup" });
  await expect(finish).toBeDisabled();

  await step.getByRole("button", { name: "Skip for now" }).click();
  await expect(step).toContainText(/dictation will report the missing speech model/i);
  await expect(finish).toBeEnabled();
  expect(await downloadsStarted(page)).toBe(0);
});
