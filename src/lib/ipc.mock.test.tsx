// E2E-2 — the mock IPC adapter must behave like the real event plugin, or specs
// run against subscriptions that no real window would hold.

import { StrictMode } from "react";
import { listen } from "@tauri-apps/api/event";
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { HudEventWindow } from "../windows/hud";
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
