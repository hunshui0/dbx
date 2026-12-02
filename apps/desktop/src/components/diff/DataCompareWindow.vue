<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import "vue-virtual-scroller/dist/vue-virtual-scroller.css";
import { useI18n } from "vue-i18n";
import { Loader2 } from "@lucide/vue";
import DataCompareDialog from "@/components/diff/DataCompareDialog.vue";
import ToastHost from "@/components/common/ToastHost.vue";
import DangerConfirmDialog from "@/components/editor/DangerConfirmDialog.vue";
import { useTheme } from "@/composables/useTheme";
import { DATA_COMPARE_PREFILL_EVENT } from "@/lib/app/dataCompareWindow";
import { dataCompareWindowPrefill, type DataCompareWindowPrefill } from "@/lib/app/windowContext";
import { isTauriRuntime } from "@/lib/backend/tauriRuntime";
import { useConnectionStore } from "@/stores/connectionStore";
import { useProductionSafetyStore } from "@/stores/productionSafetyStore";
import { useReadOnlyUnlockStore, WRITE_UNLOCK_FIVE_MINUTES_SECS, WRITE_UNLOCK_ONE_MINUTE_SECS, type WriteUnlockDurationSecs } from "@/stores/readOnlyUnlockStore";
import { useSettingsStore } from "@/stores/settingsStore";

const props = defineProps<{ localeReady?: Promise<void> }>();

const { t } = useI18n();
const { applyTheme } = useTheme();
const connectionStore = useConnectionStore();
const settingsStore = useSettingsStore();
const productionSafetyStore = useProductionSafetyStore();
const readOnlyUnlockStore = useReadOnlyUnlockStore();

const ready = ref(false);
const unlockDuration = ref<WriteUnlockDurationSecs>(WRITE_UNLOCK_ONE_MINUTE_SECS);
const prefill = ref<DataCompareWindowPrefill>(dataCompareWindowPrefill() ?? {});
const prefillNonce = ref(0);

let unlistenPrefill: (() => void) | undefined;
let refreshingConnections = false;

const productionConfirmationDetails = computed(() => {
  const request = productionSafetyStore.pending;
  if (!request) return "";
  return t("production.confirmDetails", {
    connection: request.connectionName || "-",
    database: request.productionDatabases?.join(", ") || request.database || "-",
    source: request.source || "-",
  });
});

const readOnlyUnlockDetails = computed(() => {
  const request = readOnlyUnlockStore.pending;
  if (!request) return "";
  return t("readOnlyUnlock.confirmDetails", {
    connection: request.connectionName || "-",
    source: request.source || "-",
  });
});

watch(
  () => readOnlyUnlockStore.pending,
  (pending) => {
    if (pending) unlockDuration.value = WRITE_UNLOCK_ONE_MINUTE_SECS;
  },
);

async function refreshConnectionsFromDisk() {
  if (refreshingConnections) return;
  refreshingConnections = true;
  try {
    await connectionStore.initFromDisk();
  } catch (error) {
    console.warn("[DBX][data-compare-window:refresh-connections]", error);
  } finally {
    refreshingConnections = false;
  }
}

function handleWindowFocus() {
  void refreshConnectionsFromDisk();
}

function handleStorageSync() {
  applyTheme();
}

async function handleDialogOpenChange(value: boolean) {
  if (value) return;
  if (isTauriRuntime()) {
    try {
      const { getCurrentWebviewWindow } = await import("@tauri-apps/api/webviewWindow");
      await getCurrentWebviewWindow().close();
    } catch (error) {
      console.warn("[DBX][data-compare-window:close]", error);
    }
  } else {
    window.close();
  }
}

onMounted(async () => {
  applyTheme();
  window.addEventListener("focus", handleWindowFocus);
  window.addEventListener("storage", handleStorageSync);

  if (isTauriRuntime()) {
    try {
      const { listen } = await import("@tauri-apps/api/event");
      unlistenPrefill = await listen<DataCompareWindowPrefill>(DATA_COMPARE_PREFILL_EVENT, (event) => {
        if (!event.payload) return;
        prefill.value = { ...event.payload };
        prefillNonce.value += 1;
      });
    } catch (error) {
      console.warn("[DBX][data-compare-window:listen-prefill]", error);
    }
  }

  try {
    await Promise.all([props.localeReady?.catch(() => {}), settingsStore.initDesktopSettings().catch(() => {}), connectionStore.initFromDisk().catch(() => {})]);
  } finally {
    ready.value = true;
  }

  if (isTauriRuntime()) {
    try {
      const { getCurrentWebviewWindow } = await import("@tauri-apps/api/webviewWindow");
      await getCurrentWebviewWindow().setTitle(t("dataCompare.windowTitle"));
    } catch {
      // Ignore title update errors on platforms that disallow runtime title changes.
    }
  }
});

onBeforeUnmount(() => {
  window.removeEventListener("focus", handleWindowFocus);
  window.removeEventListener("storage", handleStorageSync);
  unlistenPrefill?.();
});
</script>

<template>
  <div class="h-screen w-screen overflow-hidden bg-background text-foreground">
    <div v-if="!ready" class="flex h-full w-full items-center justify-center gap-2 text-sm text-muted-foreground">
      <Loader2 class="h-4 w-4 animate-spin text-primary" />
      <span>{{ t("common.loading") }}</span>
    </div>

    <DataCompareDialog v-else :open="true" :standalone="true" :prefill-connection-id="prefill.connectionId" :prefill-database="prefill.database" :prefill-schema="prefill.schema" :prefill-table="prefill.table" :prefill-version="prefillNonce" @update:open="handleDialogOpenChange" />

    <DangerConfirmDialog
      v-if="productionSafetyStore.pending"
      :open="true"
      :title="t('production.confirmTitle')"
      :message="t('production.confirmMessage')"
      :details-text="productionConfirmationDetails"
      :sql="productionSafetyStore.pending.sql"
      :confirm-label="t('production.confirmAction')"
      :close-on-confirm="false"
      @update:open="(open) => !open && productionSafetyStore.cancel()"
      @confirm="productionSafetyStore.confirm()"
    />

    <DangerConfirmDialog
      v-if="readOnlyUnlockStore.pending"
      :open="true"
      :title="t('readOnlyUnlock.confirmTitle')"
      :message="t('readOnlyUnlock.confirmMessage')"
      :details-text="readOnlyUnlockDetails"
      :sql="readOnlyUnlockStore.pending.sql"
      :confirm-label="t('readOnlyUnlock.confirmAction')"
      :close-on-confirm="false"
      @update:open="(open) => !open && readOnlyUnlockStore.cancel()"
      @confirm="readOnlyUnlockStore.confirm(unlockDuration)"
    >
      <template #options>
        <fieldset class="mb-3 space-y-2 rounded-md border bg-muted/20 px-3 py-2">
          <legend class="text-xs font-medium text-foreground">{{ t("readOnlyUnlock.durationLabel") }}</legend>
          <label class="flex items-center gap-2 text-sm">
            <input v-model="unlockDuration" type="radio" class="accent-primary" :value="WRITE_UNLOCK_ONE_MINUTE_SECS" />
            {{ t("readOnlyUnlock.durationOneMinute") }}
          </label>
          <label class="flex items-center gap-2 text-sm">
            <input v-model="unlockDuration" type="radio" class="accent-primary" :value="WRITE_UNLOCK_FIVE_MINUTES_SECS" />
            {{ t("readOnlyUnlock.durationFiveMinutes") }}
          </label>
        </fieldset>
      </template>
    </DangerConfirmDialog>

    <ToastHost />
  </div>
</template>
