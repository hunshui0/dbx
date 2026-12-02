// @vitest-environment happy-dom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { DATA_COMPARE_WINDOW_LABEL, dataCompareWindowPrefill, dataCompareWindowUrl, isDataCompareWindow, resetWindowContextCacheForTests } from "@/lib/app/windowContext";
import { DATA_COMPARE_PREFILL_EVENT, openDataCompareWindow } from "@/lib/app/dataCompareWindow";

const mocks = vi.hoisted(() => ({
  isTauri: true,
  getByLabel: vi.fn(),
  emitTo: vi.fn(),
  createdInstances: [] as Array<{ label: string; options: Record<string, unknown>; handlers: Record<string, (event?: { payload?: unknown }) => void>; show: ReturnType<typeof vi.fn>; setFocus: ReturnType<typeof vi.fn>; destroy: ReturnType<typeof vi.fn> }>,
}));

vi.mock("@/lib/backend/tauriRuntime", () => ({
  isTauriRuntime: () => mocks.isTauri,
}));

vi.mock("@tauri-apps/api/event", () => ({
  emitTo: mocks.emitTo,
}));

vi.mock("@tauri-apps/api/webviewWindow", () => {
  class MockWebviewWindow {
    static getByLabel = mocks.getByLabel;
    handlers: Record<string, (event?: { payload?: unknown }) => void> = {};
    show = vi.fn().mockResolvedValue(undefined);
    setFocus = vi.fn().mockResolvedValue(undefined);
    destroy = vi.fn().mockResolvedValue(undefined);

    constructor(
      public label: string,
      public options: Record<string, unknown>,
    ) {
      mocks.createdInstances.push(this);
    }

    once(event: string, handler: (payload?: { payload?: unknown }) => void) {
      this.handlers[event] = handler;
      if (event === "tauri://created") {
        queueMicrotask(() => handler());
      }
      return Promise.resolve(() => {});
    }
  }
  return { WebviewWindow: MockWebviewWindow };
});

describe("dataCompareWindow & windowContext", () => {
  beforeEach(() => {
    mocks.isTauri = true;
    mocks.getByLabel.mockReset();
    mocks.emitTo.mockReset().mockResolvedValue(undefined);
    mocks.createdInstances.length = 0;
    resetWindowContextCacheForTests();
    window.history.replaceState({}, "", "/");
  });

  afterEach(() => {
    resetWindowContextCacheForTests();
  });

  it("encodes and resolves data-compare window URL prefill parameters", () => {
    const url = dataCompareWindowUrl({
      connectionId: "conn-1",
      database: "easyplats",
      schema: "easymis",
      table: "crd_ht_jkht",
    });

    window.history.replaceState({}, "", url);
    resetWindowContextCacheForTests();

    expect(isDataCompareWindow()).toBe(true);
    expect(dataCompareWindowPrefill()).toEqual({
      connectionId: "conn-1",
      database: "easyplats",
      schema: "easymis",
      table: "crd_ht_jkht",
    });
  });

  it("focuses the existing standalone Data Compare window and emits prefill instead of creating a duplicate", async () => {
    const existing = {
      unminimize: vi.fn().mockResolvedValue(undefined),
      show: vi.fn().mockResolvedValue(undefined),
      setFocus: vi.fn().mockResolvedValue(undefined),
    };
    mocks.getByLabel.mockResolvedValue(existing);

    const prefill = { connectionId: "conn-2", database: "db2", schema: "public", table: "orders" };
    const result = await openDataCompareWindow(prefill, "DBX - 比较数据");

    expect(result).toEqual({ opened: true });
    expect(mocks.getByLabel).toHaveBeenCalledWith(DATA_COMPARE_WINDOW_LABEL);
    expect(existing.unminimize).toHaveBeenCalledTimes(1);
    expect(existing.show).toHaveBeenCalledTimes(1);
    expect(existing.setFocus).toHaveBeenCalledTimes(1);
    expect(mocks.emitTo).toHaveBeenCalledWith(DATA_COMPARE_WINDOW_LABEL, DATA_COMPARE_PREFILL_EVENT, prefill);
    expect(mocks.createdInstances).toHaveLength(0);
  });

  it("creates a new standalone OS window with native decorations when none is open", async () => {
    mocks.getByLabel.mockResolvedValue(null);

    const result = await openDataCompareWindow({ connectionId: "conn-1", table: "users" }, "DBX - 比较数据");

    expect(result).toEqual({ opened: true });
    expect(mocks.createdInstances).toHaveLength(1);
    expect(mocks.createdInstances[0]?.label).toBe(DATA_COMPARE_WINDOW_LABEL);
    expect(mocks.createdInstances[0]?.options).toMatchObject({
      title: "DBX - 比较数据",
      decorations: true,
      resizable: true,
    });
    expect(String(mocks.createdInstances[0]?.options.url)).toContain("dbxDataCompare=1");
    expect(String(mocks.createdInstances[0]?.options.url)).toContain("dbxDataCompareConn=conn-1");
    expect(mocks.createdInstances[0]?.show).toHaveBeenCalledTimes(1);
    expect(mocks.createdInstances[0]?.setFocus).toHaveBeenCalledTimes(1);
  });

  it("returns opened=false outside Tauri runtime so the caller falls back to dialog mode", async () => {
    mocks.isTauri = false;
    const result = await openDataCompareWindow();
    expect(result.opened).toBe(false);
    expect(mocks.getByLabel).not.toHaveBeenCalled();
  });
});
