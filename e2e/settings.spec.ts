import { expect, test, type Page } from "@playwright/test";

// T3.19 — Settings over the mock IPC adapter: local engine, language and the
// models panel. The mock's contract is pinned in src/lib/ipc.mock.test.tsx:
// `get_settings` answers with the TinyASR defaults, `update_settings`
// deep-merges, `list_models` offers an uninstalled TinyASR pack (en/es/it/pt)
// plus Whisper models, and `download_model` sends progress for 0.3–1.5 s and
// then reports the model installed. `list_models` says `downloading` while a
// download runs, and a running download survives a page reload: it goes on
// when the reopened window first lists the models.
type MockedWindow = {
  __TAURI_MOCK__?: {
    invoked: Array<{ cmd: string; args: unknown }>;
    pauseDownloads: () => void;
  };
};

const invocations = (page: Page, command: string) =>
  page.evaluate(
    (cmd) =>
      (window as unknown as MockedWindow)
        .__TAURI_MOCK__!.invoked.filter((call) => call.cmd === cmd)
        .map((call) => call.args),
    command,
  );

/** Open Settings and wait until the models panel has read the model list. */
const openSettings = async (page: Page, open = () => page.goto("/?e2e=1&window=settings")) => {
  await open();
  const panel = page.getByRole("region", { name: "Speech models" });
  const pack = panel
    .getByRole("group", { name: "TinyASR" })
    .getByRole("listitem")
    .filter({ hasText: "Recommended" });
  await expect(pack).toHaveCount(1);
  return {
    panel,
    pack,
    note: page.getByRole("note", { name: "Language pack" }),
  };
};

// A slow mock chunk: the first reads must still reach the adapter.
test.beforeEach(async ({ page }) => {
  await page.route(/\/src\/lib\/ipc\.mock\.ts/, async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 500));
    await route.continue();
  });
});

test("t3_19_settings_default_to_tinyasr_and_save_engine_and_language_choices", async ({
  page,
}) => {
  const { note } = await openSettings(page);
  const engine = page.getByLabel("Local engine", { exact: true });
  const language = page.getByLabel("Language", { exact: true });

  await expect(engine).toHaveValue("tinyasr");
  await expect(engine.getByRole("option")).toHaveText(["TinyASR", "Whisper"]);
  await expect(language).toHaveValue("auto");
  await expect(language.getByRole("option")).toHaveText([
    "Auto",
    "English",
    "Spanish",
    "Italian",
    "Portuguese",
  ]);
  // The pack is not installed yet, and "auto" means English.
  await expect(note).toContainText(/English.*must be downloaded/);

  await language.selectOption("es");
  await expect(language).toHaveValue("es");
  await expect(note).toContainText(/Spanish.*must be downloaded/);

  await engine.selectOption("whisper");
  await expect(engine).toHaveValue("whisper");
  await expect(note).toHaveCount(0);

  await expect
    .poll(() => invocations(page, "update_settings"))
    .toEqual([
      { patch: { asr: { language: "es" } } },
      { patch: { asr: { localEngine: "whisper" } } },
    ]);
  await expect(page.getByTestId("settings-error")).toHaveCount(0);
});

test("fr_1_2_settings_models_panel_downloads_then_deletes_the_recommended_pack", async ({
  page,
}) => {
  const { panel, pack, note } = await openSettings(page);
  await expect(
    panel.getByRole("group", { name: "Whisper" }).getByRole("listitem").first(),
  ).toBeVisible();
  await expect(pack).toContainText("34 MB");
  await expect(pack).toContainText("English, Spanish, Italian, Portuguese");
  await expect(pack.getByText("Not installed", { exact: true })).toBeVisible();
  await expect(note).toBeVisible();
  expect(await invocations(page, "download_model")).toEqual([]);

  await pack.getByRole("button", { name: /^Download / }).click();
  await expect(pack.getByRole("progressbar")).toBeAttached();
  await expect(pack.getByText("Installed", { exact: true })).toBeVisible({
    timeout: 5_000,
  });
  await expect(pack.getByRole("progressbar")).toHaveCount(0);
  await expect(note).toHaveCount(0);
  expect(await invocations(page, "download_model")).toHaveLength(1);

  await pack.getByRole("button", { name: /^Delete / }).click();
  expect(await invocations(page, "delete_model")).toEqual([]);
  await pack.getByRole("button", { name: "Confirm delete" }).click();
  await expect(pack.getByText("Not installed", { exact: true })).toBeVisible();
  await expect(note).toBeVisible();
  expect(await invocations(page, "delete_model")).toHaveLength(1);
});

test("fr_1_2_settings_models_panel_download_can_be_cancelled", async ({
  page,
}) => {
  const { pack } = await openSettings(page);

  await pack.getByRole("button", { name: /^Download / }).click();
  await pack.getByRole("button", { name: /^Cancel download of / }).click();
  await expect(pack.getByRole("progressbar")).toHaveCount(0);
  await expect(pack.getByText("Not installed", { exact: true })).toBeVisible();
  expect(await invocations(page, "cancel_download")).toHaveLength(1);

  // The row is back at the start, and a second download still completes.
  await pack.getByRole("button", { name: /^Download / }).click();
  await expect(pack.getByText("Installed", { exact: true })).toBeVisible({
    timeout: 5_000,
  });
  expect(await invocations(page, "download_model")).toHaveLength(2);
});

test("fr_1_2_settings_shows_a_download_that_was_running_when_the_window_opened", async ({
  page,
}) => {
  const first = await openSettings(page);
  // Hold the download at its start, so the reload is certain to interrupt it.
  await page.evaluate(() =>
    (window as unknown as MockedWindow).__TAURI_MOCK__!.pauseDownloads(),
  );
  await first.pack.getByRole("button", { name: /^Download / }).click();
  await expect(first.pack.getByRole("progressbar")).toBeAttached();
  expect(await invocations(page, "download_model")).toHaveLength(1);

  // Closing and reopening the window loses everything the page knew.
  const { pack, note } = await openSettings(page, () => page.reload());
  await expect(pack.getByRole("progressbar")).toBeAttached();
  await expect(
    pack.getByRole("button", { name: /^Cancel download of / }),
  ).toBeVisible();
  await expect(pack.getByRole("button", { name: /^Download / })).toHaveCount(0);
  await expect(pack.getByRole("alert")).toHaveCount(0);

  await expect(pack.getByText("Installed", { exact: true })).toBeVisible({
    timeout: 5_000,
  });
  await expect(pack.getByRole("progressbar")).toHaveCount(0);
  await expect(note).toHaveCount(0);
  // The reopened window adopted the download; it did not start another.
  expect(await invocations(page, "download_model")).toEqual([]);
});

test("t3_19_settings_language_pack_note_starts_the_pack_download", async ({
  page,
}) => {
  const { pack, note } = await openSettings(page);

  await note.getByRole("button", { name: /^Download / }).click();
  await expect(pack.getByText("Installed", { exact: true })).toBeVisible({
    timeout: 5_000,
  });
  await expect(note).toHaveCount(0);
  expect(await invocations(page, "download_model")).toHaveLength(1);
});
