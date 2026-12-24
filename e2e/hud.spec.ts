import { expect, test, type Page } from "@playwright/test";

// FR-5.2 HUD state rendering driven by simulated §9.2 events (CLAUDE.md §5).
// Emission must run inside the page context: Playwright serializes return
// values across the bridge and would strip the mock's functions.
type MockedWindow = {
  __TAURI_MOCK__?: {
    emit: (event: string, payload: unknown) => void;
    listenerCount: (event: string) => number;
  };
};

const emit = (page: Page, payload: unknown) =>
  page.evaluate(
    (p) => (window as unknown as MockedWindow).__TAURI_MOCK__!.emit("session:state", p),
    payload,
  );

/** Open the HUD and wait until it is actually subscribed to §9.2 events. */
const openHud = async (page: Page) => {
  await page.goto("/?e2e=1&window=hud");
  await page.waitForFunction(
    () => ((window as unknown as MockedWindow).__TAURI_MOCK__?.listenerCount("session:state") ?? 0) > 0,
  );
};

// A slow mock chunk: the app must wait for it rather than win a race with it.
test.beforeEach(async ({ page }) => {
  await page.route(/\/src\/lib\/ipc\.mock\.ts/, async (route) => {
    await new Promise((resolve) => setTimeout(resolve, 500));
    await route.continue();
  });
});

test("fr_5_2_hud_renders_listening_from_session_state_event_and_auto_hides_when_idle", async ({ page }) => {
  await openHud(page);
  // Created hidden, and an idle HUD stays hidden (checked without retrying).
  expect(await page.getByTestId("hud-window").isVisible()).toBe(false);

  await emit(page, { sessionId: "session-1", state: "listening", partial: "" });
  await expect(page.getByTestId("hud-window")).toBeVisible();
  await expect(page.getByRole("status", { name: "Listening" })).toBeVisible();

  await emit(page, { sessionId: "session-1", state: "idle" });
  await expect(page.getByTestId("hud-window")).not.toBeVisible({ timeout: 3_000 });
});

test("fr_5_2_hud_notice_state_shows_the_notice_message", async ({ page }) => {
  await openHud(page);

  await emit(page, { sessionId: "session-2", state: "listening", notice: "Didn't catch anything" });
  await expect(page.getByTestId("hud-window")).toBeVisible();
  await expect(page.getByTestId("hud-window")).toContainText("Didn't catch anything");
});
