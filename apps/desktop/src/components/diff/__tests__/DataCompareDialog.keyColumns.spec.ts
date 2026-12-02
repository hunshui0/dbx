// @vitest-environment happy-dom

import { createApp, defineComponent, h, nextTick, type App } from "vue";
import { afterEach, describe, expect, it, vi } from "vitest";
import i18n from "@/i18n";
import DataCompareDialog from "@/components/diff/DataCompareDialog.vue";
import type { DataCompareSession } from "@/composables/useDataCompareSession";
import { createDataCompareSelection } from "@/lib/dataGrid/dataCompareSelection";

const SOURCE_CONNECTION_ID = "oracle-11g";
const TARGET_CONNECTION_ID = "oracle-jdbc-11g";

interface MockColumn {
  name: string;
  data_type: string;
  is_primary_key: boolean;
}

function column(name: string, isPrimaryKey = false): MockColumn {
  return { name, data_type: "NUMBER", is_primary_key: isPrimaryKey };
}

const TABLES: Record<string, { source: MockColumn[]; target: MockColumn[] }> = {
  USERS: {
    source: [column("USER_ID", true), column("EMAIL"), column("NAME")],
    target: [column("USER_ID", true), column("EMAIL"), column("NAME")],
  },
  ORDERS: {
    source: [column("TENANT_ID", true), column("ORDER_ID", true), column("ORDER_NO"), column("AMOUNT")],
    target: [column("TENANT_ID", true), column("ORDER_ID", true), column("ORDER_NO"), column("AMOUNT")],
  },
  PAYMENTS: {
    source: [column("TENANT_ID"), column("PAYMENT_NO")],
    target: [column("TENANT_ID"), column("PAYMENT_NO")],
  },
  CASES: {
    source: [column("snid", true), column("username")],
    target: [column("SNID", true), column("USERNAME")],
  },
};

const TABLE_NAMES = Object.keys(TABLES);

const mocks = vi.hoisted(() => ({
  ensureConnected: vi.fn().mockResolvedValue(undefined),
  listDatabases: vi.fn().mockResolvedValue([]),
  listSchemas: vi.fn(),
  listTables: vi.fn(),
  getColumns: vi.fn(),
  buildDataCompareSyncPlan: vi.fn(),
  executeBatch: vi.fn(),
  prepareDataCompareFromTables: vi.fn(),
  prepareDataCompareMissingTarget: vi.fn(),
  exportQueryResultsXlsx: vi.fn(),
}));

const sessionMocks = vi.hoisted(() => ({
  session: null as DataCompareSession | null,
}));

vi.mock("@/composables/useDataCompareSession", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/composables/useDataCompareSession")>();
  return {
    ...actual,
    getDataCompareSession: (id: string | null | undefined) => (id && sessionMocks.session?.id === id ? sessionMocks.session : undefined),
  };
});

vi.mock("@/stores/connectionStore", () => {
  const connections = [
    { id: "oracle-11g", name: "Oracle XE 11g", db_type: "oracle", driver_profile: "oracle", database: "XE" },
    {
      id: "oracle-jdbc-11g",
      name: "Oracle JDBC 11g",
      db_type: "jdbc",
      driver_profile: "oracle",
      connection_string: "jdbc:oracle:thin:@//localhost:1521/XE",
      jdbc_driver_class: "oracle.jdbc.OracleDriver",
    },
  ];
  return {
    useConnectionStore: () => ({
      connections,
      sidebarLayout: {
        groups: [{ id: "oracle", name: "Oracle", collapsed: false }],
        order: [{ type: "group", id: "oracle", children: connections.map((connection) => ({ type: "connection", id: connection.id })) }],
      },
      getConfig: (id: string) => connections.find((connection) => connection.id === id),
      ensureConnected: mocks.ensureConnected,
    }),
  };
});

vi.mock("@/lib/backend/api", () => ({
  listDatabases: mocks.listDatabases,
  listSchemas: mocks.listSchemas,
  listTables: mocks.listTables,
  getColumns: mocks.getColumns,
  buildDataCompareSyncPlan: mocks.buildDataCompareSyncPlan,
  executeBatch: mocks.executeBatch,
  prepareDataCompareFromTables: mocks.prepareDataCompareFromTables,
  prepareDataCompareMissingTarget: mocks.prepareDataCompareMissingTarget,
  exportQueryResultsXlsx: mocks.exportQueryResultsXlsx,
}));

const mountedApps: App[] = [];

async function flushAsyncSetup() {
  for (let index = 0; index < 12; index += 1) {
    await nextTick();
    await new Promise((resolve) => setTimeout(resolve, 0));
  }
}

afterEach(() => {
  for (const app of mountedApps.splice(0)) app.unmount();
  document.body.textContent = "";
  sessionMocks.session = null;
  vi.clearAllMocks();
});

function mountDialog(props: Record<string, unknown>): App {
  const container = document.createElement("div");
  document.body.append(container);
  const app = createApp(
    defineComponent({
      setup: () => () => h(DataCompareDialog, { open: true, ...props }),
    }),
  );
  mountedApps.push(app);
  app.use(i18n);
  app.mount(container);
  return app;
}

/** The dialog prefills only the source side; the target must be selected for a task to match. */
async function selectMatchedTarget(): Promise<void> {
  const targetConnectionTrigger = document.querySelectorAll<HTMLButtonElement>("button.dbx-diff-connection-trigger")[1];
  targetConnectionTrigger?.click();
  await flushAsyncSetup();
  document.querySelector<HTMLButtonElement>(`[data-picker-connection="${TARGET_CONNECTION_ID}"]`)?.click();
  await flushAsyncSetup();

  const targetDatabaseTrigger = document.querySelectorAll<HTMLButtonElement>("button.dbx-searchable-select-trigger")[2];
  targetDatabaseTrigger?.click();
  await flushAsyncSetup();
  const reporting = [...document.querySelectorAll<HTMLButtonElement>(".dbx-searchable-select-list button")].find((button) => button.textContent?.trim() === "REPORTING");
  reporting?.click();
  await flushAsyncSetup();
}

async function openWithPrefilledSource(table: string, options: { matchedTarget?: boolean } = {}) {
  mountDialog({ prefillConnectionId: SOURCE_CONNECTION_ID, prefillDatabase: "DBX_TEST", prefillSchema: "DBX_TEST", prefillTable: table });
  await flushAsyncSetup();
  if (options.matchedTarget !== false) await selectMatchedTarget();
}

function keyColumnTrigger(): HTMLButtonElement | undefined {
  return document.querySelector<HTMLButtonElement>("button.dbx-compare-key-columns-trigger") ?? undefined;
}

function keyColumnHint(): string {
  return document.querySelector<HTMLElement>("[data-key-column-hint]")?.textContent?.trim() ?? "";
}

function keyColumnRow(table: string): HTMLButtonElement | undefined {
  return document.querySelector<HTMLButtonElement>(`button.dbx-compare-key-table-row[data-key-column-table="${table}"]`) ?? undefined;
}

function tableSelectionRow(table: string): HTMLButtonElement | undefined {
  return document.querySelector<HTMLButtonElement>(`[data-table-name="${table}"]`) ?? undefined;
}

function buttonWithText(text: string): HTMLButtonElement | undefined {
  return [...document.querySelectorAll<HTMLButtonElement>("button")].find((button) => button.textContent?.includes(text)) ?? undefined;
}

function compareButton(): HTMLButtonElement | undefined {
  return buttonWithText(i18n.global.t("dataCompare.compare"));
}

async function togglePickerColumn(columnName: string): Promise<void> {
  // The popover stays open between toggles, so only open it when it is closed.
  if (!document.querySelector(".dbx-compare-key-columns-list")) {
    keyColumnTrigger()?.click();
    await flushAsyncSetup();
  }
  const option = document.querySelector<HTMLButtonElement>(`.dbx-compare-key-columns-list button[data-column-name="${columnName}"]`);
  expect(option).toBeDefined();
  option?.click();
  await flushAsyncSetup();
}

function comparedKeyColumns(): { table: string; keys: string[] }[] {
  return mocks.prepareDataCompareFromTables.mock.calls.map((call) => ({
    table: (call[0] as { targetTable: string }).targetTable,
    keys: (call[0] as { keyColumns: string[] }).keyColumns,
  }));
}

function preparationFor(table: string) {
  return {
    result: { added: [{ key: "1", keyValues: { USER_ID: 1 }, values: { USER_ID: 1, EMAIL: "a@b.c" } }], removed: [], modified: [] },
    syncStatements: [`INSERT INTO ${table} (USER_ID) VALUES (1)`],
    syncSql: `INSERT INTO ${table} (USER_ID) VALUES (1)`,
    preSyncStatements: [],
    sourceRowCount: 1,
    targetRowCount: 0,
    sourceTruncated: false,
    targetTruncated: false,
    rowBudget: 100_000,
    syncEligible: true,
  };
}

function configuredSession(): DataCompareSession {
  return {
    id: "compare-session",
    version: 1,
    status: "completed",
    config: {
      sourceConnectionId: SOURCE_CONNECTION_ID,
      sourceDatabase: "DBX_TEST",
      sourceSchema: "DBX_TEST",
      sourceDatabases: ["DBX_TEST"],
      sourceSchemas: ["DBX_TEST"],
      sourceTables: TABLE_NAMES,
      selectedSourceTables: ["USERS", "ORDERS"],
      targetConnectionId: TARGET_CONNECTION_ID,
      targetDatabase: "REPORTING",
      targetSchema: "DBX_TEST",
      targetDatabases: ["REPORTING"],
      targetSchemas: ["DBX_TEST"],
      targetTables: TABLE_NAMES,
      targetTable: "",
      keyColumnsByTable: { ORDERS: ["ORDER_NO"] },
      label: "Oracle source → Oracle target",
    },
    progress: null,
    batchResults: [],
    syncPlan: { insertCount: 0, updateCount: 0, deleteCount: 0, statementCount: 0, syncStatements: [], syncSql: "" },
    error: null,
    startedAt: 1,
    finishedAt: 2,
  };
}

function setupMocks() {
  mocks.listSchemas.mockResolvedValue(["DBX_TEST", "REPORTING", "SYS"]);
  mocks.listTables.mockResolvedValue(TABLE_NAMES.map((name) => ({ name, table_type: "TABLE" })));
  mocks.getColumns.mockImplementation((connectionId: string, _database: string, _schema: string, table: string) => {
    const entry = TABLES[table];
    if (!entry) return Promise.resolve([]);
    return Promise.resolve(connectionId === SOURCE_CONNECTION_ID ? entry.source : entry.target);
  });
  mocks.prepareDataCompareFromTables.mockImplementation((options: { targetTable: string }) => Promise.resolve(preparationFor(options.targetTable)));
  mocks.prepareDataCompareMissingTarget.mockImplementation((options: { sourceTable: string }) => Promise.resolve(preparationFor(options.sourceTable)));
  mocks.buildDataCompareSyncPlan.mockResolvedValue({ insertCount: 1, updateCount: 0, deleteCount: 0, statementCount: 1, syncStatements: ["INSERT"], syncSql: "INSERT" });
}

describe("DataCompareDialog match columns", () => {
  it("defaults NULL-empty matching off and passes the checkbox choice", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");
    const checkbox = document.querySelector<HTMLInputElement>("#data-compare-null-empty")!;
    expect(checkbox.checked).toBe(false);
    checkbox.click();
    await flushAsyncSetup();
    compareButton()?.click();
    await flushAsyncSetup();
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0].nullEqualsEmpty).toBe(true);
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0].amountToleranceEnabled).toBe(false);
  });

  it("restores and exports NULL-empty matches with an explicit rule and visible NULL distinction", async () => {
    setupMocks();
    mocks.exportQueryResultsXlsx.mockResolvedValue(undefined);
    const session = configuredSession();
    session.config.nullEqualsEmpty = true;
    session.batchResults = [
      {
        sourceTable: "USERS",
        targetTable: "USERS",
        keyColumns: ["USER_ID"],
        columns: ["USER_ID", "NAME"],
        columnInfo: [],
        nullEqualsEmpty: true,
        status: "same",
        added: 0,
        removed: 0,
        modified: 0,
        sourceRowCount: 1,
        targetRowCount: 1,
        sourceTruncated: false,
        targetTruncated: false,
        rowBudget: 10000,
        syncEligible: true,
        diff: { added: [], removed: [], modified: [], nullEmptyMatches: [{ key: "1", keyValues: { USER_ID: 1 }, changes: [{ column: "NAME", source: null, target: "" }] }] },
        selection: { added: createDataCompareSelection(true), removed: createDataCompareSelection(true), modified: createDataCompareSelection(true) },
        expanded: false,
        showAll: { added: false, removed: false, modified: false },
      },
    ];
    sessionMocks.session = session;
    mountDialog({ sessionId: session.id });
    await flushAsyncSetup();
    expect(document.querySelector<HTMLInputElement>("#data-compare-null-empty")!.checked).toBe(true);
    expect(document.body.textContent).toContain(i18n.global.t("dataCompare.statusSameWithTolerance"));
    expect(document.querySelector('[data-testid="data-compare-null-empty-details"]')!.textContent).toContain('""');
    buttonWithText(i18n.global.t("dataCompare.exportDetailsWithTolerance"))!.click();
    await flushAsyncSetup();
    expect(mocks.exportQueryResultsXlsx.mock.calls[0]![1][0].rows[0]).toEqual([1, "NAME", "NULL", '""', i18n.global.t("dataCompare.nullEmptyRule")]);
  });
  it("starts with tolerance disabled and sends the checked choice", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");
    const checkbox = document.querySelector<HTMLInputElement>("#data-compare-amount-tolerance")!;
    expect(checkbox.checked).toBe(false);
    checkbox.click();
    await flushAsyncSetup();
    compareButton()?.click();
    await flushAsyncSetup();
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0].amountToleranceEnabled).toBe(true);
  });

  it("shows and exports tolerance-only matches without requiring real modified rows", async () => {
    setupMocks();
    mocks.exportQueryResultsXlsx.mockResolvedValue(undefined);
    const session = configuredSession();
    session.config.amountToleranceEnabled = true;
    session.batchResults = [
      {
        sourceTable: "USERS",
        targetTable: "USERS",
        keyColumns: ["USER_ID"],
        columns: ["USER_ID", "AMOUNT"],
        columnInfo: [],
        amountToleranceEnabled: true,
        status: "same",
        added: 0,
        removed: 0,
        modified: 0,
        sourceRowCount: 1,
        targetRowCount: 1,
        sourceTruncated: false,
        targetTruncated: false,
        rowBudget: 10000,
        syncEligible: true,
        diff: { added: [], removed: [], modified: [], toleranceMatches: [{ key: "1", keyValues: { USER_ID: 1 }, sourceValues: { AMOUNT: "100" }, targetValues: { AMOUNT: "100.01" }, changes: [{ column: "AMOUNT", source: "100", target: "100.01", absoluteDifference: "0.01" }] }] },
        selection: { added: createDataCompareSelection(true), removed: createDataCompareSelection(true), modified: createDataCompareSelection(true) },
        expanded: false,
        showAll: { added: false, removed: false, modified: false },
      },
    ];
    sessionMocks.session = session;
    mountDialog({ sessionId: session.id });
    await flushAsyncSetup();
    expect(document.querySelector<HTMLInputElement>("#data-compare-amount-tolerance")!.checked).toBe(true);
    expect(document.body.textContent).toContain(i18n.global.t("dataCompare.statusSameWithTolerance"));
    const details = document.querySelector('[data-testid="data-compare-tolerance-details"]')!;
    expect(details.textContent).toContain("USER_ID=1");
    expect(details.textContent).toContain("100.01");
    buttonWithText(i18n.global.t("dataCompare.exportDetailsWithTolerance"))!.click();
    await flushAsyncSetup();
    expect(mocks.exportQueryResultsXlsx).toHaveBeenCalledOnce();
    const worksheets = mocks.exportQueryResultsXlsx.mock.calls[0]![1];
    expect(worksheets).toHaveLength(1);
    expect(worksheets[0].rows).toEqual([[1, "AMOUNT", "100", "100.01", "0.01", "0.01"]]);
  });

  it.each([
    { partial: true, inconclusive: false },
    { partial: false, inconclusive: false },
    { partial: true, inconclusive: true },
  ])("reports row totals and completion honestly for %j", async ({ partial, inconclusive }) => {
    setupMocks();
    const session = configuredSession();
    session.batchResults = [
      {
        sourceTable: "USERS",
        targetTable: "USERS",
        keyColumns: ["USER_ID"],
        columns: ["USER_ID"],
        columnInfo: [],
        status: inconclusive ? "inconclusive" : "different",
        added: 0,
        removed: 0,
        modified: 0,
        sourceRowCount: inconclusive ? 178193 : 0,
        targetRowCount: 178193,
        sourceTruncated: false,
        targetTruncated: partial,
        rowBudget: 10000,
        syncEligible: !partial,
        whereCondition: "trn_date = '20261015'",
        diff: { added: [], removed: [], modified: [] },
        selection: { added: createDataCompareSelection(!partial), removed: createDataCompareSelection(!partial), modified: createDataCompareSelection(!partial) },
        expanded: false,
        showAll: { added: false, removed: false, modified: false },
      },
    ];
    sessionMocks.session = session;
    mountDialog({ sessionId: session.id });
    await flushAsyncSetup();
    const text = document.body.textContent!;
    expect(text).toContain(i18n.global.t("dataCompare.rowCountsOnly", { source: inconclusive ? 178193 : 0, target: 178193 }));
    expect(text.includes(i18n.global.t("dataCompare.rowCountMismatch"))).toBe(!inconclusive);
    expect(text.includes(i18n.global.t("dataCompare.inconclusiveHint"))).toBe(inconclusive);
    if (inconclusive) expect(text).toContain(i18n.global.t("dataCompare.statusInconclusive"));
    expect(text).toContain("WHERE trn_date = '20261015'");
    expect(text.includes(i18n.global.t("dataCompare.fullCompareCompleted"))).toBe(!partial);
    expect(text.includes(i18n.global.t("dataCompare.truncatedBadge", { budget: 10000 }))).toBe(partial);
    expect(text).not.toContain("已完成全量比较");
    expect(text).not.toContain("full compare completed");
  });

  it("accepts the expression after WHERE and passes it to this table's comparison", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");
    const input = document.querySelector<HTMLTextAreaElement>('[data-where-condition-table="USERS"] textarea')!;
    expect(input).not.toBeNull();
    expect(input.labels?.[0]?.textContent).toBe(i18n.global.t("dataCompare.whereCondition"));
    input.value = "USER_ID >= 10 AND NAME IS NOT NULL";
    input.dispatchEvent(new Event("input", { bubbles: true }));
    await flushAsyncSetup();
    compareButton()?.click();
    await flushAsyncSetup();
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0].whereCondition).toBe("USER_ID >= 10 AND NAME IS NOT NULL");
  });

  it("configures excluded values for a match column before comparing", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");
    const rule = document.querySelector('[data-key-exclusion-column="USER_ID"]')!;
    const nullCheckbox = rule.querySelector<HTMLInputElement>("[data-exclude-null]")!;
    nullCheckbox.checked = true;
    nullCheckbox.dispatchEvent(new Event("change", { bubbles: true }));
    await flushAsyncSetup();
    const values = rule.querySelector<HTMLTextAreaElement>("[data-excluded-values]")!;
    values.value = "0\n-1";
    values.dispatchEvent(new Event("change", { bubbles: true }));
    await flushAsyncSetup();
    expect(rule.querySelector<HTMLInputElement>("[data-exclude-empty]")?.disabled).toBe(true);
    compareButton()?.click();
    await flushAsyncSetup();
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0].keyExclusions).toEqual([{ column: "USER_ID", excludeNull: true, excludeEmptyString: false, values: ["0", "-1"] }]);
  });

  it("removes exclusions when their match column is deselected", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");
    const input = document.querySelector<HTMLTextAreaElement>('[data-key-exclusion-column="USER_ID"] textarea')!;
    input.value = "0";
    input.dispatchEvent(new Event("change", { bubbles: true }));
    await flushAsyncSetup();
    await togglePickerColumn("EMAIL");
    await togglePickerColumn("USER_ID");
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    await flushAsyncSetup();
    expect(document.querySelector('[data-key-exclusion-column="USER_ID"]')).toBeNull();
    compareButton()?.click();
    await flushAsyncSetup();
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0]).toMatchObject({ keyColumns: ["EMAIL"], keyExclusions: [] });
  });

  it("selects ignored fields from this table and hides match keys from the choices", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");
    const ignored = document.querySelector('[data-ignored-columns-table="USERS"]');
    ignored?.querySelector<HTMLButtonElement>("button.dbx-compare-key-columns-trigger")?.click();
    await flushAsyncSetup();
    expect(document.querySelector('[data-column-name="USER_ID"]')).toBeNull();
    document.querySelector<HTMLButtonElement>('[data-column-name="EMAIL"]')?.click();
    await flushAsyncSetup();
    document.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    await flushAsyncSetup();
    expect(ignored?.textContent).toContain("EMAIL");
    compareButton()?.click();
    await flushAsyncSetup();
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0]).toMatchObject({
      columns: ["USER_ID", "NAME"],
      sourceColumns: ["USER_ID", "NAME"],
      ignoredColumns: ["EMAIL"],
    });
  });

  it("auto-selects the single primary key of a single-table compare and labels it", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");

    expect(keyColumnTrigger()?.textContent?.trim()).toBe("USER_ID");
    expect(keyColumnHint()).toBe(i18n.global.t("dataCompare.keyColumnsAutoSummary", { columns: "USER_ID" }));
    expect(document.body.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusAuto"));
    expect(compareButton()?.disabled).toBe(false);
  });

  it("keeps the declared order of a composite primary key", async () => {
    setupMocks();
    await openWithPrefilledSource("ORDERS");

    expect(keyColumnTrigger()?.textContent?.trim()).toBe("TENANT_ID, ORDER_ID");
    expect(keyColumnHint()).toBe(i18n.global.t("dataCompare.keyColumnsAutoSummary", { columns: "TENANT_ID, ORDER_ID" }));
  });

  it("offers the real database columns with a primary-key badge", async () => {
    setupMocks();
    await openWithPrefilledSource("ORDERS");

    keyColumnTrigger()?.click();
    await flushAsyncSetup();

    const options = [...document.querySelectorAll<HTMLButtonElement>(".dbx-compare-key-columns-list button")];
    expect(options.map((option) => option.dataset.columnName)).toEqual(["TENANT_ID", "ORDER_ID", "ORDER_NO", "AMOUNT"]);
    expect(options.map((option) => option.dataset.primaryKey)).toEqual(["true", "true", "false", "false"]);
    expect(document.body.textContent).toContain(i18n.global.t("dataCompare.keyColumnsSelectedCount", { selected: 2, total: 4 }));
  });

  it("requires an explicit selection when the table has no primary key", async () => {
    setupMocks();
    await openWithPrefilledSource("PAYMENTS");

    expect(keyColumnTrigger()?.textContent?.trim()).toBe(i18n.global.t("dataCompare.keyColumnsSelectPlaceholder"));
    expect(keyColumnHint()).toBe(i18n.global.t("dataCompare.keyColumnsNoPrimaryKey"));
    expect(compareButton()?.disabled).toBe(true);

    await togglePickerColumn("TENANT_ID");

    expect(keyColumnTrigger()?.textContent?.trim()).toBe("TENANT_ID");
    expect(compareButton()?.disabled).toBe(false);
    expect(document.body.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusManual"));
  });

  it("lets the user override the inferred primary key and reset back to it", async () => {
    setupMocks();
    await openWithPrefilledSource("ORDERS");

    await togglePickerColumn("TENANT_ID");
    await togglePickerColumn("ORDER_ID");
    await togglePickerColumn("ORDER_NO");

    expect(keyColumnTrigger()?.textContent?.trim()).toBe("ORDER_NO");
    expect(keyColumnHint()).toBe(i18n.global.t("dataCompare.keyColumnsManualHint", { columns: "ORDER_NO" }));

    buttonWithText(i18n.global.t("dataCompare.keyColumnsResetAuto"))?.click();
    await flushAsyncSetup();

    expect(keyColumnTrigger()?.textContent?.trim()).toBe("TENANT_ID, ORDER_ID");
  });

  it("keeps independent search conditions when switching between single and batch table settings", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");
    const users = document.querySelector<HTMLTextAreaElement>('[data-where-condition-table="USERS"] textarea')!;
    users.value = "USER_ID > 10";
    users.dispatchEvent(new Event("input", { bubbles: true }));
    await flushAsyncSetup();
    tableSelectionRow("ORDERS")?.click();
    await flushAsyncSetup();
    keyColumnRow("ORDERS")?.click();
    await flushAsyncSetup();
    const orders = document.querySelector<HTMLTextAreaElement>('[data-where-condition-table="ORDERS"] textarea')!;
    orders.value = "AMOUNT >= 100";
    orders.dispatchEvent(new Event("input", { bubbles: true }));
    await flushAsyncSetup();
    expect(keyColumnRow("ORDERS")?.textContent).toContain(i18n.global.t("dataCompare.whereConditionActive"));
    keyColumnRow("USERS")?.click();
    await flushAsyncSetup();
    expect(document.querySelector<HTMLTextAreaElement>('[data-where-condition-table="USERS"] textarea')?.value).toBe("USER_ID > 10");
    compareButton()?.click();
    await flushAsyncSetup();
    expect(mocks.prepareDataCompareFromTables.mock.calls.map(([options]) => [options.sourceTable, options.whereCondition])).toEqual([
      ["USERS", "USER_ID > 10"],
      ["ORDERS", "AMOUNT >= 100"],
    ]);
  });

  it("configures match columns per table in a batch compare", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");

    tableSelectionRow("ORDERS")?.click();
    await flushAsyncSetup();

    expect(keyColumnRow("USERS")?.textContent).toContain("USER_ID");
    expect(keyColumnRow("ORDERS")?.textContent).toContain("TENANT_ID, ORDER_ID");
    expect(keyColumnRow("USERS")?.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusAuto"));
    expect(keyColumnRow("ORDERS")?.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusAuto"));

    keyColumnRow("ORDERS")?.click();
    await flushAsyncSetup();
    await togglePickerColumn("TENANT_ID");
    await togglePickerColumn("ORDER_ID");
    await togglePickerColumn("ORDER_NO");

    expect(keyColumnRow("ORDERS")?.textContent).toContain("ORDER_NO");
    expect(keyColumnRow("ORDERS")?.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusManual"));
    // The other table must keep its own primary key.
    expect(keyColumnRow("USERS")?.textContent).toContain("USER_ID");
    expect(keyColumnRow("USERS")?.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusAuto"));

    compareButton()?.click();
    await flushAsyncSetup();

    expect(comparedKeyColumns()).toEqual([
      { table: "USERS", keys: ["USER_ID"] },
      { table: "ORDERS", keys: ["ORDER_NO"] },
    ]);
  });

  it("restores per-table match columns when a session is reopened", async () => {
    setupMocks();
    sessionMocks.session = configuredSession();
    mountDialog({ sessionId: "compare-session" });
    await flushAsyncSetup();

    expect(keyColumnRow("USERS")?.textContent).toContain("USER_ID");
    expect(keyColumnRow("USERS")?.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusAuto"));
    expect(keyColumnRow("ORDERS")?.textContent).toContain("ORDER_NO");
    expect(keyColumnRow("ORDERS")?.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusManual"));
  });

  it("drops a stale manual selection after switching to another source table", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");

    await togglePickerColumn("EMAIL");
    expect(keyColumnTrigger()?.textContent?.trim()).toBe("USER_ID, EMAIL");
    expect(document.body.textContent).toContain(i18n.global.t("dataCompare.keyColumnsStatusManual"));

    tableSelectionRow("USERS")?.click();
    await flushAsyncSetup();
    tableSelectionRow("ORDERS")?.click();
    await flushAsyncSetup();

    expect(keyColumnTrigger()?.textContent?.trim()).toBe("TENANT_ID, ORDER_ID");
    expect(keyColumnHint()).toBe(i18n.global.t("dataCompare.keyColumnsAutoSummary", { columns: "TENANT_ID, ORDER_ID" }));
  });

  it("sends the source spelling of a match column whose target column differs in case", async () => {
    setupMocks();
    await openWithPrefilledSource("CASES");

    expect(keyColumnTrigger()?.textContent?.trim()).toBe("snid");
    expect(compareButton()?.disabled).toBe(false);

    compareButton()?.click();
    await flushAsyncSetup();

    const options = mocks.prepareDataCompareFromTables.mock.calls[0]?.[0] as { keyColumns: string[]; columns: string[]; sourceColumns: string[]; sourceTable: string };
    expect(options.sourceTable).toBe("CASES");
    expect(options.keyColumns).toEqual(["SNID"]);
    expect(options.columns).toEqual(["SNID", "USERNAME"]);
    expect(options.sourceColumns).toEqual(["snid", "username"]);
    expect(document.body.textContent).not.toContain(i18n.global.t("dataCompare.missingKeyColumns", { columns: "snid" }));
  });

  it("lets each table opt into trimming string whitespace independently", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");

    const singleCheckbox = document.querySelector<HTMLInputElement>('[data-trim-strings-checkbox="USERS"]');
    expect(singleCheckbox?.checked).toBe(false);
    singleCheckbox!.checked = true;
    singleCheckbox!.dispatchEvent(new Event("change", { bubbles: true }));
    await flushAsyncSetup();

    tableSelectionRow("ORDERS")?.click();
    await flushAsyncSetup();

    expect(keyColumnRow("USERS")?.textContent).toContain(i18n.global.t("dataCompare.trimStringsActive"));
    expect(keyColumnRow("ORDERS")?.textContent).not.toContain(i18n.global.t("dataCompare.trimStringsActive"));

    compareButton()?.click();
    await flushAsyncSetup();

    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0]).toMatchObject({ sourceTable: "USERS", trimStrings: true });
    expect(mocks.prepareDataCompareFromTables.mock.calls[1]?.[0]).toMatchObject({ sourceTable: "ORDERS", trimStrings: false });
  });

  it("compares a single configured table without altering the multi-table selection", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");

    const singleCheckbox = document.querySelector<HTMLInputElement>('[data-trim-strings-checkbox="USERS"]');
    singleCheckbox!.checked = true;
    singleCheckbox!.dispatchEvent(new Event("change", { bubbles: true }));
    await flushAsyncSetup();

    tableSelectionRow("ORDERS")?.click();
    await flushAsyncSetup();

    const singleCompareBtn = document.querySelector<HTMLButtonElement>('[data-compare-single-table="ORDERS"]');
    expect(singleCompareBtn).not.toBeNull();
    expect(singleCompareBtn?.disabled).toBe(false);
    singleCompareBtn!.click();
    await flushAsyncSetup();

    expect(mocks.prepareDataCompareFromTables).toHaveBeenCalledTimes(1);
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0]).toMatchObject({
      sourceTable: "ORDERS",
      targetTable: "ORDERS",
      trimStrings: false,
    });
    // Both configured tables stay selected so the multi-table config is preserved.
    expect(keyColumnRow("USERS")).not.toBeNull();
    expect(keyColumnRow("ORDERS")).not.toBeNull();
  });

  it("supports inline and bulk trim toggles in the unified table config matrix and switches to results view on compare", async () => {
    setupMocks();
    await openWithPrefilledSource("USERS");

    tableSelectionRow("ORDERS")?.click();
    await flushAsyncSetup();

    const bulkTrimCheckbox = document.querySelector<HTMLInputElement>("[data-trim-strings-all]");
    expect(bulkTrimCheckbox).not.toBeNull();
    expect(bulkTrimCheckbox?.checked).toBe(false);

    bulkTrimCheckbox!.checked = true;
    bulkTrimCheckbox!.dispatchEvent(new Event("change", { bubbles: true }));
    await flushAsyncSetup();

    const usersTrim = document.querySelector<HTMLInputElement>('[data-trim-strings-checkbox="USERS"]');
    const ordersTrim = document.querySelector<HTMLInputElement>('[data-trim-strings-checkbox="ORDERS"]');
    expect(usersTrim?.checked).toBe(true);
    expect(ordersTrim?.checked).toBe(true);

    // Uncheck ORDERS inline without expanding the row.
    ordersTrim!.checked = false;
    ordersTrim!.dispatchEvent(new Event("change", { bubbles: true }));
    await flushAsyncSetup();

    const singleUsersBtn = document.querySelector<HTMLButtonElement>('[data-compare-single-table="USERS"]');
    expect(singleUsersBtn).not.toBeNull();
    expect(singleUsersBtn?.disabled).toBe(false);
    singleUsersBtn!.click();
    await flushAsyncSetup();

    expect(mocks.prepareDataCompareFromTables).toHaveBeenCalledTimes(1);
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0]).toMatchObject({
      sourceTable: "USERS",
      targetTable: "USERS",
      trimStrings: true,
    });

    // Running a comparison switches to the Results tab automatically.
    const resultsTab = document.querySelector<HTMLButtonElement>('[data-testid="data-compare-view-results"]');
    const configTab = document.querySelector<HTMLButtonElement>('[data-testid="data-compare-view-config"]');
    expect(resultsTab?.getAttribute("aria-selected")).toBe("true");
    expect(configTab?.getAttribute("aria-selected")).toBe("false");

    // Switching back to Config preserves the multi-table selection.
    configTab!.click();
    await flushAsyncSetup();
    expect(configTab?.getAttribute("aria-selected")).toBe("true");
    expect(keyColumnRow("USERS")).not.toBeNull();
    expect(keyColumnRow("ORDERS")).not.toBeNull();
  });

  it("renders directly without a modal backdrop in standalone window mode", async () => {
    setupMocks();
    mountDialog({ open: true, standalone: true, prefillConnectionId: "src", prefillDatabase: "app", prefillSchema: "public", prefillTable: "USERS" });
    await flushAsyncSetup();

    expect(document.querySelector('[data-testid="data-compare-standalone-root"]')).not.toBeNull();
    expect(document.querySelector('[data-testid="data-compare-wide-toggle"]')).toBeNull();
    expect(document.querySelector('[data-testid="data-compare-view-config"]')).not.toBeNull();
    expect(document.querySelector('[data-testid="data-compare-view-results"]')).not.toBeNull();
  });

  it("offers per-table single recompare buttons in batch comparison results", async () => {
    setupMocks();
    const session = configuredSession();
    session.batchResults = [
      {
        sourceTable: "USERS",
        targetTable: "USERS",
        status: "same",
        added: 0,
        removed: 0,
        modified: 0,
        ignoredOnlyCount: 0,
        sourceRowCount: 5,
        targetRowCount: 5,
        sourceTruncated: false,
        targetTruncated: false,
        rowBudget: 10000,
        syncEligible: true,
        columns: ["USER_ID", "EMAIL", "NAME"],
        keyColumns: ["USER_ID"],
        columnInfo: [],
        diff: { added: [], removed: [], modified: [], ignoredOnlyCount: 0, toleranceMatches: [], nullEmptyMatches: [] },
        selection: { added: createDataCompareSelection(0), removed: createDataCompareSelection(0), modified: createDataCompareSelection(0) },
        expanded: false,
        showAll: { added: false, removed: false, modified: false },
        preSyncStatements: [],
      },
    ];
    sessionMocks.session = session;
    mountDialog({ sessionId: "compare-session" });
    await flushAsyncSetup();

    const recompareSingleBtn = document.querySelector<HTMLButtonElement>('[data-recompare-single-table="USERS"]');
    expect(recompareSingleBtn).not.toBeNull();
    recompareSingleBtn!.click();
    await flushAsyncSetup();

    expect(mocks.prepareDataCompareFromTables).toHaveBeenCalledTimes(1);
    expect(mocks.prepareDataCompareFromTables.mock.calls[0]?.[0]).toMatchObject({ sourceTable: "USERS" });
  });
});
