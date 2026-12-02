import { DATA_COMPARE_WINDOW_LABEL, dataCompareWindowUrl, type DataCompareWindowPrefill } from "@/lib/app/windowContext";
import { isTauriRuntime } from "@/lib/backend/tauriRuntime";

export const DATA_COMPARE_PREFILL_EVENT = "dbx:data-compare-prefill";

export interface DataCompareWindowOpenResult {
  opened: boolean;
  error?: string;
}

function errorMessage(error: unknown): string {
  if (typeof error === "string") return error;
  if (error && typeof error === "object" && "message" in error && typeof error.message === "string") return error.message;
  return String(error || "Unknown window creation error");
}

function hasPrefill(prefill?: DataCompareWindowPrefill): prefill is DataCompareWindowPrefill {
  return Boolean(prefill && (prefill.connectionId || prefill.database || prefill.schema || prefill.table));
}

export async function openDataCompareWindow(prefill?: DataCompareWindowPrefill, title = "DBX - Compare Data"): Promise<DataCompareWindowOpenResult> {
  if (!isTauriRuntime()) {
    return { opened: false, error: "Standalone Data Compare window is only available in the desktop app." };
  }

  try {
    const { WebviewWindow } = await import("@tauri-apps/api/webviewWindow");
    const existing = await WebviewWindow.getByLabel(DATA_COMPARE_WINDOW_LABEL);
    if (existing) {
      await existing.unminimize().catch(() => {});
      await existing.show();
      await existing.setFocus();
      if (hasPrefill(prefill)) {
        const { emitTo } = await import("@tauri-apps/api/event");
        await emitTo(DATA_COMPARE_WINDOW_LABEL, DATA_COMPARE_PREFILL_EVENT, prefill).catch(() => {});
      }
      return { opened: true };
    }

    const child = new WebviewWindow(DATA_COMPARE_WINDOW_LABEL, {
      url: dataCompareWindowUrl(prefill),
      title,
      width: 1220,
      height: 840,
      minWidth: 880,
      minHeight: 620,
      resizable: true,
      decorations: true,
      center: true,
      visible: false,
    });

    return await new Promise<DataCompareWindowOpenResult>((resolve) => {
      let settled = false;
      let timedOut = false;
      let timeout: ReturnType<typeof setTimeout> | undefined;

      const finish = (result: DataCompareWindowOpenResult) => {
        if (settled) return;
        settled = true;
        clearTimeout(timeout);
        resolve(result);
      };

      void child.once("tauri://created", async () => {
        if (timedOut) {
          await child.destroy().catch(() => {});
          return;
        }
        try {
          await child.show();
          await child.setFocus();
          finish({ opened: true });
        } catch (error) {
          finish({ opened: false, error: errorMessage(error) });
        }
      });

      void child.once("tauri://error", (event) => {
        const error = errorMessage(event?.payload);
        console.error("[DBX][data-compare-window:create:error]", error);
        finish({ opened: false, error });
      });

      timeout = setTimeout(() => {
        timedOut = true;
        finish({ opened: false, error: "Timed out while creating the Data Compare window." });
      }, 10_000);
    });
  } catch (error) {
    const message = errorMessage(error);
    console.error("[DBX][data-compare-window:open:error]", error);
    return { opened: false, error: message };
  }
}
