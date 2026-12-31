import { expect, test } from "@playwright/test";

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
