use std::collections::{HashMap, HashSet};

use futures::TryFutureExt;
use num_bigint::BigInt;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::connection::AppState;
use crate::data_grid_sql::{format_grid_sql_literal as format_data_grid_sql_literal, DataGridColumnInfo};
use crate::models::connection::DatabaseType;
use crate::query::{execute_sql_statement_with_options, QueryExecutionOptions};
use crate::schema::get_columns_core;
use crate::sql_dialect::{
    build_count_table_sql, build_iris_table_select_sql, build_table_data_select_sql, firebird_rows_clause,
    pagination_strategy, qualified_table_name, quote_iris_identifier, quote_table_identifier,
    table_data_qualified_table_name, uses_single_row_insert_statements, PaginationContext, TableDataSelectSqlOptions,
    TablePaginationStrategy,
};
use crate::transfer::{
    generate_comment_ddl, generate_create_table_ddl, is_identity_column_extra,
    is_postgres_generated_always_identity_extra, postgres_sequence_sync_statement,
    wrap_dameng_identity_insert_sql_for_table,
};

use super::data_compare_filter::{combine_compare_filters, normalize_where_condition};
use super::sample_pairing::pair_sample_rows_by_key;

const DATA_SYNC_INSERT_BATCH_SIZE: usize = 500;
const DATA_SYNC_CONDITION_BATCH_SIZE: usize = 200;

/// 数据比对的查询选项：查询超时跟随连接配置（0 = 不限时），而不是
/// `QueryExecutionOptions` 默认的 30 秒。大表比较（行计数、批量读取、采样）
/// 常常超过 30 秒，用户调大连接的查询超时后即可完成（#13330）。
async fn compare_query_options(
    state: &AppState,
    connection_id: &str,
    max_rows: Option<usize>,
) -> QueryExecutionOptions {
    let timeout_secs = {
        let configs = state.configs.read().await;
        configs.get(connection_id).map(|config| config.effective_query_timeout_secs())
    };
    QueryExecutionOptions { max_rows, timeout_secs, ..Default::default() }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareKeyExclusion {
    pub column: String,
    #[serde(default)]
    pub exclude_null: bool,
    #[serde(default)]
    pub exclude_empty_string: bool,
    #[serde(default)]
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompareDataRowsOptions {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub null_equals_empty: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trim_strings: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub numeric_tolerance_columns: Vec<String>,
    pub columns: Vec<String>,
    pub key_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_columns: Vec<String>,
    #[serde(default)]
    pub source_rows: Vec<Vec<Value>>,
    #[serde(default)]
    pub target_rows: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataComparePreparationOptions {
    pub table_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub columns: Vec<String>,
    pub key_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_info: Vec<DataGridColumnInfo>,
    #[serde(default)]
    pub source_rows: Vec<Vec<Value>>,
    #[serde(default)]
    pub target_rows: Vec<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_type: Option<DatabaseType>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareFromTablesOptions {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub null_equals_empty: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trim_strings: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub amount_tolerance_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_condition: Option<String>,
    pub source_connection_id: String,
    pub source_database: String,
    pub source_schema: String,
    pub source_table: String,
    pub target_connection_id: String,
    pub target_database: String,
    pub target_schema: String,
    pub target_table: String,
    pub columns: Vec<String>,
    pub key_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_exclusions: Vec<DataCompareKeyExclusion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_columns: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_batch_size: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degradation_threshold: Option<DegradationThreshold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare_mode: Option<DataCompareMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_strategy: Option<SamplingStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_checksum: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareMissingTargetOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_condition: Option<String>,
    pub source_connection_id: String,
    pub source_database: String,
    pub source_schema: String,
    pub source_table: String,
    pub target_connection_id: String,
    pub target_database: String,
    pub target_schema: String,
    pub target_table: String,
    #[serde(default)]
    pub key_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_exclusions: Vec<DataCompareKeyExclusion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_batch_size: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degradation_threshold: Option<DegradationThreshold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare_mode: Option<DataCompareMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_strategy: Option<SamplingStrategy>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareChangedCell {
    pub column: String,
    pub source: Value,
    pub target: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareRow {
    pub key: String,
    pub key_values: HashMap<String, Value>,
    pub values: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareModifiedRow {
    pub key: String,
    pub key_values: HashMap<String, Value>,
    pub source_values: HashMap<String, Value>,
    pub target_values: HashMap<String, Value>,
    pub changes: Vec<DataCompareChangedCell>,
}

const ENCODING_ERROR_MESSAGE_CODE: &str = "DBX_ENCODING_ERROR";
const ENCODING_ERROR_OVERFLOW_MESSAGE_CODE: &str = "DBX_ENCODING_ERROR_OVERFLOW";
const INTERNAL_ENCODING_ERROR_SENTINEL_KEY: &str = "__dbx_internal_encoding_error__";
const MAX_REPORTED_ENCODING_ERRORS: usize = 500;
const REPLACEMENT_CHAR_ENCODING_MESSAGE: &str =
    "Decoded text contains replacement character (U+FFFD) from invalid character bytes";

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareEncodingError {
    pub side: String,
    pub row_index: usize,
    pub column: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_key_column: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub key_values: HashMap<String, Value>,
    #[serde(default)]
    pub keys_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_side_value: Option<Value>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareResult {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub null_empty_matches: Vec<DataCompareNullEmptyMatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tolerance_matches: Vec<DataCompareToleranceMatch>,
    pub added: Vec<DataCompareRow>,
    pub removed: Vec<DataCompareRow>,
    pub modified: Vec<DataCompareModifiedRow>,
    /// Rows matching on key columns whose value differences all fall in ignored
    /// columns. They count as identical for diff and sync purposes, but the count
    /// is surfaced so an ignore list cannot silently hide real divergence.
    #[serde(default)]
    pub ignored_only_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub encoding_errors: Vec<DataCompareEncodingError>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub encoding_error_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareToleratedCell {
    pub column: String,
    pub source: Value,
    pub target: Value,
    pub absolute_difference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareToleranceMatch {
    pub key: String,
    pub key_values: HashMap<String, Value>,
    pub source_values: HashMap<String, Value>,
    pub target_values: HashMap<String, Value>,
    pub changes: Vec<DataCompareToleratedCell>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareNullEmptyMatch {
    pub key: String,
    pub key_values: HashMap<String, Value>,
    pub changes: Vec<DataCompareChangedCell>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataComparePreparation {
    pub result: DataCompareResult,
    pub sync_statements: Vec<String>,
    pub sync_sql: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareSyncPlanTableOptions {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub where_condition: Option<String>,
    pub table_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub columns: Vec<String>,
    pub key_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub column_info: Vec<DataGridColumnInfo>,
    pub diff: DataCompareResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_type: Option<DatabaseType>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_sync_statements: Vec<String>,
    #[serde(default)]
    pub sync_eligible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareSyncPlanOptions {
    #[serde(default)]
    pub tables: Vec<DataCompareSyncPlanTableOptions>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareSyncPlan {
    pub insert_count: usize,
    pub update_count: usize,
    pub delete_count: usize,
    pub statement_count: usize,
    pub sync_statements: Vec<String>,
    pub sync_sql: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareFromTablesPreparation {
    pub result: DataCompareResult,
    pub sync_statements: Vec<String>,
    pub sync_sql: String,
    #[serde(default)]
    pub pre_sync_statements: Vec<String>,
    pub source_row_count: u64,
    pub target_row_count: u64,
    pub source_truncated: bool,
    pub target_truncated: bool,
    /// Rows per side this compare was allowed to read. When a side holds more rows than
    /// this, the diff covers only a bounded subset and the matching `*_truncated`
    /// flag is set. `sync_eligible` remains false so a partial result cannot become
    /// executable synchronization SQL.
    #[serde(default)]
    pub row_budget: usize,
    #[serde(default)]
    pub sync_eligible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degradation_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_rate: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_checksums: Option<HashMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_checksums: Option<HashMap<String, String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum DegradationLevel {
    Full,
    Sample,
    SkipWithRisk,
}

impl std::fmt::Display for DegradationLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DegradationLevel::Full => write!(f, "full"),
            DegradationLevel::Sample => write!(f, "sample"),
            DegradationLevel::SkipWithRisk => write!(f, "skip_with_risk"),
        }
    }
}

impl TryFrom<&str> for DegradationLevel {
    type Error = String;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "full" => Ok(DegradationLevel::Full),
            "sample" => Ok(DegradationLevel::Sample),
            "skip_with_risk" => Ok(DegradationLevel::SkipWithRisk),
            _ => Err(format!("Unknown degradation level: {s}")),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum SamplingStrategy {
    Random,
    ExtremeValues,
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum DataCompareMode {
    Full,
    Sample,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DegradationThreshold {
    pub full_compare_max_rows: u64,
    pub sample_max_rows: u64,
    pub sample_size: usize,
    pub extreme_sample_count: usize,
}

impl Default for DegradationThreshold {
    fn default() -> Self {
        Self {
            full_compare_max_rows: 100_000,
            sample_max_rows: 10_000_000,
            sample_size: 10_000,
            extreme_sample_count: 500,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyDataOptions {
    pub source_connection_id: String,
    pub source_database: String,
    pub source_schema: String,
    pub source_table: String,
    pub target_connection_id: String,
    pub target_database: String,
    pub target_schema: String,
    pub target_table: String,
    pub columns: Vec<String>,
    pub key_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_batch_size: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degradation_threshold: Option<DegradationThreshold>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_strategy: Option<SamplingStrategy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_checksum: Option<bool>,
}

/// Result of a full verification pass including statistical metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyDataResult {
    pub preparation: DataCompareFromTablesPreparation,
    pub degradation_level: DegradationLevel,
    pub sampling_rate: f64,
    pub confidence_score: f64,
    pub row_count_match: bool,
    pub checksums_match: Option<bool>,
    pub verification_method: String,
}

pub fn prepare_data_compare(options: DataComparePreparationOptions) -> Result<DataComparePreparation, String> {
    prepare_data_compare_where(options, "", Vec::new(), false, false)
}

fn prepare_data_compare_where(
    options: DataComparePreparationOptions,
    where_condition: &str,
    numeric_tolerance_columns: Vec<String>,
    null_equals_empty: bool,
    trim_strings: bool,
) -> Result<DataComparePreparation, String> {
    let DataComparePreparationOptions {
        table_name,
        schema,
        columns,
        key_columns,
        ignored_columns,
        column_info,
        source_rows,
        target_rows,
        database_type,
    } = options;
    let result = compare_data_rows(CompareDataRowsOptions {
        null_equals_empty,
        trim_strings,
        numeric_tolerance_columns,
        columns: columns.clone(),
        key_columns: key_columns.clone(),
        ignored_columns,
        source_rows,
        target_rows,
    })?;
    let sync_plan = build_data_compare_sync_plan_from_refs(&[DataCompareSyncPlanTableRef {
        table_name: &table_name,
        schema: schema.as_deref(),
        columns: &columns,
        key_columns: &key_columns,
        column_info: &column_info,
        diff: &result,
        database_type,
        pre_sync_statements: &[],
        where_condition,
    }]);
    Ok(DataComparePreparation { result, sync_statements: sync_plan.sync_statements, sync_sql: sync_plan.sync_sql })
}

pub async fn prepare_data_compare_from_tables(
    state: &AppState,
    options: DataCompareFromTablesOptions,
) -> Result<DataCompareFromTablesPreparation, String> {
    let where_condition = normalize_where_condition(options.where_condition.as_deref())?;
    let source_database_type = connection_database_type(state, &options.source_connection_id).await?;
    let target_database_type = connection_database_type(state, &options.target_connection_id).await?;
    ensure_data_compare_supported(source_database_type, "source")?;
    ensure_data_compare_supported(target_database_type, "target")?;
    let fetch_batch_size = options.fetch_batch_size.unwrap_or(DEFAULT_FETCH_BATCH_SIZE).max(1);
    let source_column_info = get_columns_core(
        state,
        &options.source_connection_id,
        &options.source_database,
        &options.source_schema,
        &options.source_table,
    )
    .await?;
    let target_column_info = get_columns_core(
        state,
        &options.target_connection_id,
        &options.target_database,
        &options.target_schema,
        &options.target_table,
    )
    .await?;

    let source_filter_keys = aligned_source_key_columns(
        &options.columns,
        &aligned_source_column_names(&options.columns, options.source_columns.as_ref()),
        &options.key_columns,
    );
    let source_filter = combine_compare_filters(
        &build_key_exclusion_filter(
            source_database_type,
            &options.key_columns,
            &source_filter_keys,
            &source_column_info.iter().cloned().map(data_grid_column_info).collect::<Vec<_>>(),
            &options.key_exclusions,
        )?,
        &where_condition,
    );
    let target_filter = combine_compare_filters(
        &build_key_exclusion_filter(
            target_database_type,
            &options.key_columns,
            &options.key_columns,
            &target_column_info.iter().cloned().map(data_grid_column_info).collect::<Vec<_>>(),
            &options.key_exclusions,
        )?,
        &where_condition,
    );
    let source_count_sql = build_filtered_compare_count_sql(
        source_database_type,
        &options.source_schema,
        &options.source_table,
        &source_filter,
    );
    let target_count_sql = build_filtered_compare_count_sql(
        target_database_type,
        &options.target_schema,
        &options.target_table,
        &target_filter,
    );

    let (source_count_result, target_count_result) = tokio::try_join!(
        execute_sql_statement_with_options(
            state,
            &options.source_connection_id,
            &options.source_database,
            &source_count_sql,
            Some(&options.source_schema),
            None,
            compare_query_options(state, &options.source_connection_id, Some(1)).await,
        ),
        execute_sql_statement_with_options(
            state,
            &options.target_connection_id,
            &options.target_database,
            &target_count_sql,
            Some(&options.target_schema),
            None,
            compare_query_options(state, &options.target_connection_id, Some(1)).await,
        )
    )?;
    let source_row_count = first_count(&source_count_result.rows)?;
    let target_row_count = first_count(&target_count_result.rows)?;

    let threshold = options.degradation_threshold.clone().unwrap_or_default();
    let degradation_level =
        selected_degradation_level(options.compare_mode.as_ref(), source_row_count, target_row_count, &threshold);
    let sampling_strategy = options.sampling_strategy.clone().unwrap_or(SamplingStrategy::Hybrid);
    let enable_checksum = options.enable_checksum.unwrap_or(true);

    // Cross-database comparison matches columns case-insensitively, so `columns` holds
    // target-side names while the source side needs its own names in the same order.
    let selected_columns = select_compare_columns(
        &options.columns,
        options.source_columns.as_ref(),
        &options.key_columns,
        &options.ignored_columns,
    )?;
    let mut columns = Vec::new();
    let mut source_column_names = Vec::new();
    let mut skipped_binary_columns = false;
    for (target_name, source_name) in selected_columns {
        let source_type = source_column_info
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(&source_name))
            .map(|column| column.data_type.as_str());
        let target_type = target_column_info
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(&target_name))
            .map(|column| column.data_type.as_str());
        if is_binary_compare_type(source_type) || is_binary_compare_type(target_type) {
            skipped_binary_columns = true;
            continue;
        }
        columns.push(target_name);
        source_column_names.push(source_name);
    }
    if columns.is_empty() {
        return Err("No comparable non-binary columns were found".to_string());
    }
    let source_key_columns = aligned_source_key_columns(&columns, &source_column_names, &options.key_columns);
    if source_key_columns.len() != options.key_columns.len() {
        return Err("Binary columns cannot be used as data comparison keys".to_string());
    }

    // Explicit full mode reads the entire table; calls without a selected mode retain the
    // configured budget so older API clients keep their bounded behavior.
    let row_budget = selected_rows_read_budget(options.compare_mode.as_ref(), &degradation_level, &threshold);
    let numeric_columns = columns
        .iter()
        .zip(&source_column_names)
        .filter_map(|(target_name, source_name)| {
            let source_type = source_column_info
                .iter()
                .find(|column| column.name.eq_ignore_ascii_case(source_name))
                .map(|column| column.data_type.as_str());
            let target_type = target_column_info
                .iter()
                .find(|column| column.name.eq_ignore_ascii_case(target_name))
                .map(|column| column.data_type.as_str());
            (is_numeric_compare_type(source_type) && is_numeric_compare_type(target_type))
                .then_some(target_name.as_str())
        })
        .collect::<HashSet<_>>();

    let (source_rows, target_rows, sampling_rate, verification_method, source_truncated, target_truncated) =
        match &degradation_level {
            DegradationLevel::Full => {
                let (src, tgt) = tokio::try_join!(
                    fetch_compare_rows(
                        state,
                        &options.source_connection_id,
                        &options.source_database,
                        &options.source_schema,
                        &options.source_table,
                        &source_column_names,
                        &source_key_columns,
                        source_database_type,
                        fetch_batch_size,
                        row_budget,
                        source_row_count,
                        &source_filter,
                    )
                    .map_err(|error| format!(
                        "Source {}.{}.{}: {error}",
                        options.source_database, options.source_schema, options.source_table
                    )),
                    fetch_compare_rows(
                        state,
                        &options.target_connection_id,
                        &options.target_database,
                        &options.target_schema,
                        &options.target_table,
                        &columns,
                        &options.key_columns,
                        target_database_type,
                        fetch_batch_size,
                        row_budget,
                        target_row_count,
                        &target_filter,
                    )
                    .map_err(|error| format!(
                        "Target {}.{}.{}: {error}",
                        options.target_database, options.target_schema, options.target_table
                    ))
                )?;
                let source_truncated = validate_full_compare_read(source_row_count, src.len(), row_budget)?;
                let target_truncated = validate_full_compare_read(target_row_count, tgt.len(), row_budget)?;
                (src, tgt, 1.0, "full_compare".to_string(), source_truncated, target_truncated)
            }
            DegradationLevel::Sample => {
                let (src, tgt) = tokio::try_join!(
                    fetch_sampled_compare_rows(
                        state,
                        &options.source_connection_id,
                        &options.source_database,
                        &options.source_schema,
                        &options.source_table,
                        &source_column_names,
                        &source_key_columns,
                        source_database_type,
                        &sampling_strategy,
                        threshold.sample_size.max(1),
                        &source_filter,
                    )
                    .map_err(|error| format!(
                        "Source {}.{}.{}: {error}",
                        options.source_database, options.source_schema, options.source_table
                    )),
                    fetch_sampled_compare_rows(
                        state,
                        &options.target_connection_id,
                        &options.target_database,
                        &options.target_schema,
                        &options.target_table,
                        &columns,
                        &options.key_columns,
                        target_database_type,
                        &sampling_strategy,
                        threshold.sample_size.max(1),
                        &target_filter,
                    )
                    .map_err(|error| format!(
                        "Target {}.{}.{}: {error}",
                        options.target_database, options.target_schema, options.target_table
                    ))
                )?;
                let src = normalize_numeric_compare_rows(&columns, src, &numeric_columns);
                let tgt = normalize_numeric_compare_rows(&columns, tgt, &numeric_columns);
                let column_indexes = column_index_map(&columns);
                let (src, tgt) = pair_sample_rows_by_key(src, tgt, source_row_count, target_row_count, |row| {
                    key_for_row(row, &options.key_columns, &column_indexes, options.trim_strings)
                });
                let max_count = source_row_count.max(target_row_count);
                let sample_rate =
                    if max_count > 0 { threshold.sample_size.max(1) as f64 / max_count as f64 } else { 1.0 };
                let method = "paired_key_sample".to_string();
                let source_truncated = source_row_count > src.len() as u64;
                let target_truncated = target_row_count > tgt.len() as u64;
                (src, tgt, sample_rate.min(1.0), method, source_truncated, target_truncated)
            }
            DegradationLevel::SkipWithRisk => {
                (Vec::new(), Vec::new(), 0.0, "skipped".to_string(), source_row_count > 0, target_row_count > 0)
            }
        };

    let source_rows = normalize_numeric_compare_rows(&columns, source_rows, &numeric_columns);
    let target_rows = normalize_numeric_compare_rows(&columns, target_rows, &numeric_columns);

    let sync_eligible = matches!(degradation_level, DegradationLevel::Full)
        && !source_truncated
        && !target_truncated
        && !skipped_binary_columns;

    // `columns` has already excluded ignored and binary columns, so checksums judge
    // the exact scope that the diff judges.
    let source_checksums = if enable_checksum && !source_rows.is_empty() {
        Some(compute_column_checksums(&columns, &source_rows, options.trim_strings))
    } else {
        None
    };
    let target_checksums = if enable_checksum && !target_rows.is_empty() {
        Some(compute_column_checksums(&columns, &target_rows, options.trim_strings))
    } else {
        None
    };

    let row_count_match = source_row_count == target_row_count;
    let confidence_score =
        compute_confidence(sampling_rate, &degradation_level, row_count_match, source_row_count, target_row_count);

    let preparation = prepare_data_compare_where(
        DataComparePreparationOptions {
            table_name: options.target_table,
            schema: Some(options.target_schema),
            columns: columns.clone(),
            key_columns: options.key_columns,
            ignored_columns: Vec::new(),
            column_info: target_column_info
                .into_iter()
                .filter(|column| columns.iter().any(|name| name.eq_ignore_ascii_case(&column.name)))
                .map(data_grid_column_info)
                .collect(),
            source_rows,
            target_rows,
            database_type: Some(target_database_type),
        },
        &where_condition,
        if options.amount_tolerance_enabled {
            columns.iter().filter(|name| numeric_columns.contains(name.as_str())).cloned().collect()
        } else {
            Vec::new()
        },
        options.null_equals_empty,
        options.trim_strings,
    )?;

    let has_corrupted_added = !preparation.result.added.is_empty()
        && (preparation
            .result
            .encoding_errors
            .iter()
            .any(|err| err.side == "source" && err.other_side_value.is_none() && !err.is_key_column)
            || preparation.result.added.iter().any(|row| !is_writable_added_row(row)));
    let sync_eligible = sync_eligible && !has_corrupted_added;
    let (sync_statements, sync_sql) =
        if sync_eligible { (preparation.sync_statements, preparation.sync_sql) } else { (Vec::new(), String::new()) };

    Ok(DataCompareFromTablesPreparation {
        result: preparation.result,
        sync_statements,
        sync_sql,
        pre_sync_statements: Vec::new(),
        source_row_count,
        target_row_count,
        source_truncated,
        target_truncated,
        row_budget,
        sync_eligible,
        degradation_level: Some(degradation_level.to_string()),
        sampling_rate: Some(sampling_rate),
        confidence_score: Some(confidence_score),
        verification_method: Some(verification_method),
        source_checksums,
        target_checksums,
    })
}

pub async fn prepare_data_compare_missing_target(
    state: &AppState,
    options: DataCompareMissingTargetOptions,
) -> Result<DataCompareFromTablesPreparation, String> {
    let where_condition = normalize_where_condition(options.where_condition.as_deref())?;
    let source_database_type = connection_database_type(state, &options.source_connection_id).await?;
    let target_database_type = connection_database_type(state, &options.target_connection_id).await?;
    ensure_data_compare_supported(source_database_type, "source")?;
    ensure_data_compare_supported(target_database_type, "target")?;
    let fetch_batch_size = options.fetch_batch_size.unwrap_or(DEFAULT_FETCH_BATCH_SIZE).max(1);
    let source_columns = get_columns_core(
        state,
        &options.source_connection_id,
        &options.source_database,
        &options.source_schema,
        &options.source_table,
    )
    .await?;
    let selected_columns = select_compare_columns(
        &source_columns.iter().map(|column| column.name.clone()).collect::<Vec<_>>(),
        None,
        &options.key_columns,
        &options.ignored_columns,
    )?;
    let column_names = source_columns
        .iter()
        .filter(|column| selected_columns.iter().any(|(name, _)| name == &column.name))
        .filter(|column| !is_binary_compare_type(Some(&column.data_type)))
        .map(|column| column.name.clone())
        .collect::<Vec<_>>();
    if column_names.is_empty() {
        return Err("No comparable non-binary columns were found".to_string());
    }
    if options.key_columns.iter().any(|key| !column_names.iter().any(|column| column.eq_ignore_ascii_case(key))) {
        return Err("Binary columns cannot be used as data comparison keys".to_string());
    }

    let source_filter = combine_compare_filters(
        &build_key_exclusion_filter(
            source_database_type,
            &options.key_columns,
            &options.key_columns,
            &source_columns.iter().cloned().map(data_grid_column_info).collect::<Vec<_>>(),
            &options.key_exclusions,
        )?,
        &where_condition,
    );
    let source_count_sql = build_filtered_compare_count_sql(
        source_database_type,
        &options.source_schema,
        &options.source_table,
        &source_filter,
    );
    let source_count_result = execute_sql_statement_with_options(
        state,
        &options.source_connection_id,
        &options.source_database,
        &source_count_sql,
        Some(&options.source_schema),
        None,
        compare_query_options(state, &options.source_connection_id, Some(1)).await,
    )
    .await?;
    let source_row_count = first_count(&source_count_result.rows)?;
    let threshold = options.degradation_threshold.clone().unwrap_or_default();
    let degradation_level = selected_degradation_level(options.compare_mode.as_ref(), source_row_count, 0, &threshold);
    let sampling_strategy = options.sampling_strategy.clone().unwrap_or(SamplingStrategy::Hybrid);
    let row_budget = if options.compare_mode.is_none() {
        usize::try_from(threshold.full_compare_max_rows).unwrap_or(usize::MAX).max(1)
    } else {
        selected_rows_read_budget(options.compare_mode.as_ref(), &degradation_level, &threshold)
    };
    let (source_rows, source_truncated, sampling_rate, verification_method) = if options.compare_mode.is_none() {
        let rows = fetch_compare_rows(
            state,
            &options.source_connection_id,
            &options.source_database,
            &options.source_schema,
            &options.source_table,
            &column_names,
            &options.key_columns,
            source_database_type,
            fetch_batch_size,
            row_budget,
            source_row_count,
            &source_filter,
        )
        .await?;
        let truncated = validate_full_compare_read(source_row_count, rows.len(), row_budget)?;
        let rate = if truncated { row_budget as f64 / source_row_count.max(1) as f64 } else { 1.0 };
        let method = if truncated { "missing_target_prefix" } else { "missing_target_full" };
        (rows, truncated, rate, method.to_string())
    } else {
        match &degradation_level {
            DegradationLevel::Full => {
                let rows = fetch_compare_rows(
                    state,
                    &options.source_connection_id,
                    &options.source_database,
                    &options.source_schema,
                    &options.source_table,
                    &column_names,
                    &options.key_columns,
                    source_database_type,
                    fetch_batch_size,
                    row_budget,
                    source_row_count,
                    &source_filter,
                )
                .await?;
                let truncated = validate_full_compare_read(source_row_count, rows.len(), row_budget)?;
                (rows, truncated, 1.0, "missing_target_full".to_string())
            }
            DegradationLevel::Sample => {
                let rows = fetch_sampled_compare_rows(
                    state,
                    &options.source_connection_id,
                    &options.source_database,
                    &options.source_schema,
                    &options.source_table,
                    &column_names,
                    &options.key_columns,
                    source_database_type,
                    &sampling_strategy,
                    threshold.sample_size.max(1),
                    &source_filter,
                )
                .await?;
                let truncated = source_row_count > rows.len() as u64;
                let rate = (threshold.sample_size.max(1) as f64 / source_row_count.max(1) as f64).min(1.0);
                (rows, truncated, rate, "missing_target_sample".to_string())
            }
            DegradationLevel::SkipWithRisk => (Vec::new(), true, 0.0, "skipped".to_string()),
        }
    };
    let skipped_binary_columns = column_names.len() != source_columns.len();
    let result = missing_target_diff(&column_names, &options.key_columns, source_rows);
    let sync_eligible = !skipped_binary_columns
        && !source_truncated
        && !matches!(&options.compare_mode, Some(DataCompareMode::Sample))
        && result.encoding_error_count == 0;
    let mut pre_sync_statements = Vec::new();
    pre_sync_statements.push(format!(
        "{};",
        generate_create_table_ddl(
            &source_columns,
            &options.target_table,
            &options.source_schema,
            &options.target_schema,
            &target_database_type,
            &source_database_type,
            None,
            None,
        )
    ));
    pre_sync_statements.extend(
        generate_comment_ddl(
            &source_columns,
            &options.target_table,
            &options.target_schema,
            &target_database_type,
            None,
        )
        .into_iter()
        .map(|statement| format!("{statement};")),
    );

    let column_info = source_columns.iter().cloned().map(data_grid_column_info).collect::<Vec<_>>();
    let sync_plan = build_data_compare_sync_plan_from_refs(&[DataCompareSyncPlanTableRef {
        table_name: &options.target_table,
        schema: Some(&options.target_schema),
        columns: &column_names,
        key_columns: &options.key_columns,
        column_info: &column_info,
        diff: &result,
        database_type: Some(target_database_type),
        pre_sync_statements: &pre_sync_statements,
        where_condition: &where_condition,
    }]);

    Ok(DataCompareFromTablesPreparation {
        result,
        sync_statements: if sync_eligible { sync_plan.sync_statements } else { Vec::new() },
        sync_sql: if sync_eligible { sync_plan.sync_sql } else { String::new() },
        pre_sync_statements,
        source_row_count,
        target_row_count: 0,
        source_truncated,
        target_truncated: false,
        row_budget,
        sync_eligible,
        degradation_level: Some(degradation_level.to_string()),
        sampling_rate: Some(sampling_rate),
        confidence_score: Some(if source_truncated || matches!(&degradation_level, DegradationLevel::Sample) {
            0.5
        } else {
            1.0
        }),
        verification_method: Some(verification_method),
        source_checksums: None,
        target_checksums: None,
    })
}

pub fn build_data_compare_sync_plan(options: DataCompareSyncPlanOptions) -> DataCompareSyncPlan {
    let tables = options
        .tables
        .iter()
        .filter(|table| table.sync_eligible)
        .map(|table| DataCompareSyncPlanTableRef {
            table_name: &table.table_name,
            schema: table.schema.as_deref(),
            columns: &table.columns,
            key_columns: &table.key_columns,
            column_info: &table.column_info,
            diff: &table.diff,
            database_type: table.database_type,
            pre_sync_statements: &table.pre_sync_statements,
            where_condition: table.where_condition.as_deref().unwrap_or_default(),
        })
        .collect::<Vec<_>>();
    build_data_compare_sync_plan_from_refs(&tables)
}

#[derive(Debug, Clone, Copy)]
struct DataCompareSyncPlanTableRef<'a> {
    where_condition: &'a str,
    table_name: &'a str,
    schema: Option<&'a str>,
    columns: &'a [String],
    key_columns: &'a [String],
    column_info: &'a [DataGridColumnInfo],
    diff: &'a DataCompareResult,
    database_type: Option<DatabaseType>,
    pre_sync_statements: &'a [String],
}

fn build_data_compare_sync_plan_from_refs(tables: &[DataCompareSyncPlanTableRef<'_>]) -> DataCompareSyncPlan {
    let mut sync_statements = Vec::new();
    let mut insert_count = 0;
    let mut update_count = 0;
    let mut delete_count = 0;

    for table in tables {
        let Ok(where_condition) = normalize_where_condition(Some(table.where_condition)) else {
            // Conditions are validated by comparison first. A malformed direct
            // sync-plan request must not produce executable statements.
            continue;
        };
        insert_count += table.diff.added.iter().filter(|row| is_writable_added_row(row)).count();
        update_count += table.diff.modified.iter().filter(|row| has_writable_changes(row, table.column_info)).count();
        delete_count += table.diff.removed.iter().filter(|row| is_writable_removed_row(row)).count();
        sync_statements.extend(table.pre_sync_statements.iter().cloned());
        sync_statements.extend(generate_data_sync_statements(&GenerateDataSyncSqlOptions {
            table_name: table.table_name,
            schema: table.schema,
            columns: table.columns,
            key_columns: table.key_columns,
            column_info: table.column_info,
            diff: table.diff,
            database_type: table.database_type,
            where_condition: &where_condition,
        }));
    }

    let statement_count = sync_statements.len();
    let sync_sql = sync_statements.join("\n");
    DataCompareSyncPlan { insert_count, update_count, delete_count, statement_count, sync_statements, sync_sql }
}

fn missing_target_diff(columns: &[String], key_columns: &[String], source_rows: Vec<Vec<Value>>) -> DataCompareResult {
    let mut added = Vec::new();
    let mut encoding_errors = Vec::new();
    let mut encoding_error_count = 0usize;
    let column_indexes = column_index_map(columns);

    for (index, row) in source_rows.into_iter().enumerate() {
        let has_key_error = key_columns.iter().any(|key| {
            column_indexes
                .get(key.as_str())
                .is_some_and(|col_idx| extract_encoding_error_sentinel(row_value(&row, *col_idx)).is_some())
        });
        let row_key_values = sanitize_key_values_for_row(&row, key_columns, &column_indexes);
        for (col_idx, cell) in row.iter().enumerate() {
            if let Some(err) = extract_encoding_error_sentinel(cell) {
                let col_name = columns.get(col_idx).cloned().unwrap_or_else(|| err.column.clone());
                let is_key = err.is_key_column || key_columns.iter().any(|k| k.eq_ignore_ascii_case(&col_name));
                push_encoding_error(
                    &mut encoding_errors,
                    &mut encoding_error_count,
                    DataCompareEncodingError {
                        side: "source".to_string(),
                        row_index: err.row_index,
                        column: col_name,
                        is_key_column: is_key,
                        key_values: if err.key_values.is_empty() { row_key_values.clone() } else { err.key_values },
                        keys_complete: err.keys_complete && !has_key_error,
                        other_side_value: None,
                        message: err.message,
                    },
                );
            } else if contains_replacement_char(cell) {
                let col_name = columns.get(col_idx).cloned().unwrap_or_default();
                let is_key = key_columns.iter().any(|k| k.eq_ignore_ascii_case(&col_name));
                push_encoding_error(
                    &mut encoding_errors,
                    &mut encoding_error_count,
                    DataCompareEncodingError {
                        side: "source".to_string(),
                        row_index: index + 1,
                        column: col_name,
                        is_key_column: is_key,
                        key_values: row_key_values.clone(),
                        keys_complete: !has_key_error,
                        other_side_value: None,
                        message: REPLACEMENT_CHAR_ENCODING_MESSAGE.to_string(),
                    },
                );
            }
        }
        if has_key_error {
            continue;
        }
        let values = sanitize_row_object_owned(columns, row);
        let key = if key_columns.is_empty() { index.to_string() } else { key_for(&values, key_columns) };
        added.push(DataCompareRow { key, key_values: key_values(&values, key_columns), values });
    }

    DataCompareResult {
        tolerance_matches: Vec::new(),
        null_empty_matches: Vec::new(),
        added,
        removed: Vec::new(),
        modified: Vec::new(),
        ignored_only_count: 0,
        encoding_errors,
        encoding_error_count,
    }
}

pub fn compare_data_rows(options: CompareDataRowsOptions) -> Result<DataCompareResult, String> {
    if options.key_columns.is_empty() {
        return Err("At least one key column is required for data comparison".to_string());
    }

    let column_indexes = column_index_map(&options.columns);
    let mut encoding_errors = Vec::new();
    let mut encoding_error_count = 0usize;
    let (source, source_order) = collect_compare_rows(
        &options.columns,
        &options.key_columns,
        &column_indexes,
        options.source_rows,
        "source",
        options.trim_strings,
        &mut encoding_errors,
        &mut encoding_error_count,
    )?;
    let (target, target_order) = collect_compare_rows(
        &options.columns,
        &options.key_columns,
        &column_indexes,
        options.target_rows,
        "target",
        options.trim_strings,
        &mut encoding_errors,
        &mut encoding_error_count,
    )?;
    let key_columns: HashSet<&str> = options.key_columns.iter().map(String::as_str).collect();
    let ignored_columns = resolve_ignored_columns(&options.columns, &options.ignored_columns, &options.key_columns);

    let mut added = Vec::new();
    let mut modified = Vec::new();
    let mut tolerance_matches = Vec::new();
    let mut null_empty_matches = Vec::new();
    let tolerance_columns: HashSet<_> = options.numeric_tolerance_columns.iter().map(String::as_str).collect();
    let mut ignored_only_count = 0usize;

    for key in &source_order {
        let (source_row_index, source_values) = source.get(key).expect("source key should exist");
        let Some((target_row_index, target_values)) = target.get(key) else {
            let row_keys = key_values_for_row(source_values, &options.key_columns, &column_indexes);
            for (col_idx, cell) in source_values.iter().enumerate() {
                if let Some(err) = extract_encoding_error_sentinel(cell) {
                    let col_name = options.columns.get(col_idx).cloned().unwrap_or(err.column);
                    push_encoding_error(
                        &mut encoding_errors,
                        &mut encoding_error_count,
                        DataCompareEncodingError {
                            side: "source".to_string(),
                            row_index: err.row_index,
                            column: col_name,
                            is_key_column: false,
                            key_values: row_keys.clone(),
                            keys_complete: true,
                            other_side_value: None,
                            message: err.message,
                        },
                    );
                } else if contains_replacement_char(cell) {
                    let col_name = options.columns.get(col_idx).cloned().unwrap_or_default();
                    if !key_columns.contains(col_name.as_str()) {
                        push_encoding_error(
                            &mut encoding_errors,
                            &mut encoding_error_count,
                            DataCompareEncodingError {
                                side: "source".to_string(),
                                row_index: *source_row_index,
                                column: col_name,
                                is_key_column: false,
                                key_values: row_keys.clone(),
                                keys_complete: true,
                                other_side_value: None,
                                message: REPLACEMENT_CHAR_ENCODING_MESSAGE.to_string(),
                            },
                        );
                    }
                }
            }
            added.push(DataCompareRow {
                key: key.clone(),
                key_values: row_keys,
                values: sanitize_row_object(&options.columns, source_values),
            });
            continue;
        };

        let matched_key_values = if options.trim_strings {
            key_values_for_row(target_values, &options.key_columns, &column_indexes)
        } else {
            key_values_for_row(source_values, &options.key_columns, &column_indexes)
        };

        let mut changes = Vec::new();
        let mut tolerated = Vec::new();
        let mut null_empty = Vec::new();
        let mut has_ignored_change = false;
        for column in options.columns.iter().filter(|column| !key_columns.contains(column.as_str())) {
            let Some(index) = column_indexes.get(column.as_str()).copied() else { continue };
            let source_value = row_value(source_values, index);
            let target_value = row_value(target_values, index);
            let src_err = extract_encoding_error_sentinel(source_value);
            let tgt_err = extract_encoding_error_sentinel(target_value);
            if src_err.is_some() || tgt_err.is_some() {
                if let Some(err) = src_err {
                    push_encoding_error(
                        &mut encoding_errors,
                        &mut encoding_error_count,
                        DataCompareEncodingError {
                            side: "source".to_string(),
                            row_index: err.row_index,
                            column: column.clone(),
                            is_key_column: false,
                            key_values: matched_key_values.clone(),
                            keys_complete: true,
                            other_side_value: if tgt_err.is_none() { Some(target_value.clone()) } else { None },
                            message: err.message,
                        },
                    );
                }
                if let Some(err) = tgt_err {
                    push_encoding_error(
                        &mut encoding_errors,
                        &mut encoding_error_count,
                        DataCompareEncodingError {
                            side: "target".to_string(),
                            row_index: err.row_index,
                            column: column.clone(),
                            is_key_column: false,
                            key_values: matched_key_values.clone(),
                            keys_complete: true,
                            other_side_value: if extract_encoding_error_sentinel(source_value).is_none() {
                                Some(source_value.clone())
                            } else {
                                None
                            },
                            message: err.message,
                        },
                    );
                }
                continue;
            }
            if contains_replacement_char(source_value) {
                push_encoding_error(
                    &mut encoding_errors,
                    &mut encoding_error_count,
                    DataCompareEncodingError {
                        side: "source".to_string(),
                        row_index: *source_row_index,
                        column: column.clone(),
                        is_key_column: false,
                        key_values: matched_key_values.clone(),
                        keys_complete: true,
                        other_side_value: Some(target_value.clone()),
                        message: REPLACEMENT_CHAR_ENCODING_MESSAGE.to_string(),
                    },
                );
            }
            if contains_replacement_char(target_value) {
                push_encoding_error(
                    &mut encoding_errors,
                    &mut encoding_error_count,
                    DataCompareEncodingError {
                        side: "target".to_string(),
                        row_index: *target_row_index,
                        column: column.clone(),
                        is_key_column: false,
                        key_values: matched_key_values.clone(),
                        keys_complete: true,
                        other_side_value: Some(source_value.clone()),
                        message: REPLACEMENT_CHAR_ENCODING_MESSAGE.to_string(),
                    },
                );
            }
            let source_cmp = compare_value_for_trim(source_value, options.trim_strings);
            let target_cmp = compare_value_for_trim(target_value, options.trim_strings);
            if source_cmp == target_cmp {
                continue;
            }
            if ignored_columns.contains(column.as_str()) {
                has_ignored_change = true;
                continue;
            }
            if options.null_equals_empty
                && ((source_cmp.is_null() && target_cmp.as_str() == Some(""))
                    || (target_cmp.is_null() && source_cmp.as_str() == Some("")))
            {
                null_empty.push(DataCompareChangedCell {
                    column: column.clone(),
                    source: source_value.clone(),
                    target: target_value.clone(),
                });
                continue;
            }
            if let Some(absolute_difference) = tolerance_columns
                .contains(column.as_str())
                .then(|| numeric_difference_within_cent(&source_cmp, &target_cmp))
                .flatten()
            {
                tolerated.push(DataCompareToleratedCell {
                    column: column.clone(),
                    source: source_value.clone(),
                    target: target_value.clone(),
                    absolute_difference,
                });
            } else {
                changes.push(DataCompareChangedCell {
                    column: column.clone(),
                    source: source_value.clone(),
                    target: target_value.clone(),
                });
            }
        }
        if !tolerated.is_empty() {
            tolerance_matches.push(DataCompareToleranceMatch {
                key: key.clone(),
                key_values: matched_key_values.clone(),
                source_values: sanitize_row_object(&options.columns, source_values),
                target_values: sanitize_row_object(&options.columns, target_values),
                changes: tolerated,
            });
        }
        if !null_empty.is_empty() {
            null_empty_matches.push(DataCompareNullEmptyMatch {
                key: key.clone(),
                key_values: matched_key_values.clone(),
                changes: null_empty,
            });
        }

        // An ignored column's difference never affects row identity: only changes on
        // compared columns are reported, and a row whose differences were all ignored
        // is counted separately instead of being reported as modified.
        if changes.is_empty() && has_ignored_change {
            ignored_only_count += 1;
        }

        if !changes.is_empty() {
            modified.push(DataCompareModifiedRow {
                key: key.clone(),
                key_values: matched_key_values,
                source_values: sanitize_row_object(&options.columns, source_values),
                target_values: sanitize_row_object(&options.columns, target_values),
                changes,
            });
        }
    }

    let mut removed = Vec::new();
    for key in &target_order {
        if let Some((target_row_index, target_values)) = target.get(key).filter(|_| !source.contains_key(key)) {
            let row_keys = key_values_for_row(target_values, &options.key_columns, &column_indexes);
            for (col_idx, cell) in target_values.iter().enumerate() {
                if let Some(err) = extract_encoding_error_sentinel(cell) {
                    let col_name = options.columns.get(col_idx).cloned().unwrap_or(err.column);
                    push_encoding_error(
                        &mut encoding_errors,
                        &mut encoding_error_count,
                        DataCompareEncodingError {
                            side: "target".to_string(),
                            row_index: err.row_index,
                            column: col_name,
                            is_key_column: false,
                            key_values: row_keys.clone(),
                            keys_complete: true,
                            other_side_value: None,
                            message: err.message,
                        },
                    );
                } else if contains_replacement_char(cell) {
                    let col_name = options.columns.get(col_idx).cloned().unwrap_or_default();
                    if !key_columns.contains(col_name.as_str()) {
                        push_encoding_error(
                            &mut encoding_errors,
                            &mut encoding_error_count,
                            DataCompareEncodingError {
                                side: "target".to_string(),
                                row_index: *target_row_index,
                                column: col_name,
                                is_key_column: false,
                                key_values: row_keys.clone(),
                                keys_complete: true,
                                other_side_value: None,
                                message: REPLACEMENT_CHAR_ENCODING_MESSAGE.to_string(),
                            },
                        );
                    }
                }
            }
            removed.push(DataCompareRow {
                key: key.clone(),
                key_values: row_keys,
                values: sanitize_row_object(&options.columns, target_values),
            });
        }
    }

    Ok(DataCompareResult {
        null_empty_matches,
        tolerance_matches,
        added,
        removed,
        modified,
        ignored_only_count,
        encoding_errors,
        encoding_error_count,
    })
}

/// Resolves user-supplied ignored column names against the columns being compared.
/// Matching is case-insensitive so a cross-database compare tolerates case drift;
/// names matching no compared column are dropped (they may exist only on the source
/// side or nowhere); a name that is also a key column keeps its key role, because
/// locating rows must win over ignoring a column.
fn resolve_ignored_columns(columns: &[String], ignored_columns: &[String], key_columns: &[String]) -> HashSet<String> {
    if ignored_columns.is_empty() {
        return HashSet::new();
    }
    let key_set: HashSet<&str> = key_columns.iter().map(String::as_str).collect();
    columns
        .iter()
        .filter(|column| !key_set.contains(column.as_str()))
        .filter(|column| ignored_columns.iter().any(|name| name.eq_ignore_ascii_case(column)))
        .cloned()
        .collect()
}

/// Rows per page when a compare reads a table. Keyset paging keeps each page an index seek,
/// so larger pages mostly just save round trips.
const DEFAULT_FETCH_BATCH_SIZE: usize = 10_000;

static NULL_VALUE: Value = Value::Null;

type CompareRowValues = Vec<Value>;
type CompareRowMap = HashMap<String, (usize, CompareRowValues)>;

fn column_index_map(columns: &[String]) -> HashMap<&str, usize> {
    let mut indexes = HashMap::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        indexes.insert(column.as_str(), index);
    }
    indexes
}

#[allow(clippy::too_many_arguments)]
fn collect_compare_rows(
    columns: &[String],
    key_columns: &[String],
    column_indexes: &HashMap<&str, usize>,
    rows: Vec<Vec<Value>>,
    label: &str,
    trim_strings: bool,
    encoding_errors: &mut Vec<DataCompareEncodingError>,
    encoding_error_count: &mut usize,
) -> Result<(CompareRowMap, Vec<String>), String> {
    let mut items = HashMap::with_capacity(rows.len());
    let mut order = Vec::with_capacity(rows.len());

    for (row_idx, row) in rows.into_iter().enumerate() {
        let has_key_error = key_columns.iter().any(|key| {
            column_indexes
                .get(key.as_str())
                .is_some_and(|col_idx| extract_encoding_error_sentinel(row_value(&row, *col_idx)).is_some())
        });
        if has_key_error {
            let readable_keys = sanitize_key_values_for_row(&row, key_columns, column_indexes);
            for (col_idx, cell) in row.iter().enumerate() {
                if let Some(err) = extract_encoding_error_sentinel(cell) {
                    let col_name = columns.get(col_idx).cloned().unwrap_or(err.column);
                    let is_key = err.is_key_column || key_columns.iter().any(|k| k.eq_ignore_ascii_case(&col_name));
                    push_encoding_error(
                        encoding_errors,
                        encoding_error_count,
                        DataCompareEncodingError {
                            side: label.to_string(),
                            row_index: err.row_index,
                            column: col_name,
                            is_key_column: is_key,
                            key_values: if err.key_values.is_empty() { readable_keys.clone() } else { err.key_values },
                            keys_complete: false,
                            other_side_value: None,
                            message: err.message,
                        },
                    );
                }
            }
            continue;
        }
        let mut has_replacement_key = false;
        let readable_keys = key_values_for_row(&row, key_columns, column_indexes);
        for key_col in key_columns {
            if let Some(col_idx) = column_indexes.get(key_col.as_str()).copied() {
                if contains_replacement_char(row_value(&row, col_idx)) {
                    has_replacement_key = true;
                    push_encoding_error(
                        encoding_errors,
                        encoding_error_count,
                        DataCompareEncodingError {
                            side: label.to_string(),
                            row_index: row_idx + 1,
                            column: key_col.clone(),
                            is_key_column: true,
                            key_values: readable_keys.clone(),
                            keys_complete: true,
                            other_side_value: None,
                            message: REPLACEMENT_CHAR_ENCODING_MESSAGE.to_string(),
                        },
                    );
                }
            }
        }
        let key = key_for_row(&row, key_columns, column_indexes, trim_strings);
        if items.contains_key(&key) {
            if has_replacement_key {
                continue;
            }
            return Err(duplicate_key_error(label, key_columns, &key));
        }
        order.push(key.clone());
        items.insert(key, (row_idx + 1, normalize_row_len(row, columns.len())));
    }

    Ok((items, order))
}

struct EncodingErrorSentinel {
    row_index: usize,
    column: String,
    is_key_column: bool,
    key_values: HashMap<String, Value>,
    keys_complete: bool,
    message: String,
}

fn push_encoding_error(list: &mut Vec<DataCompareEncodingError>, total: &mut usize, entry: DataCompareEncodingError) {
    *total += 1;
    if list.len() < MAX_REPORTED_ENCODING_ERRORS {
        list.push(entry);
    }
}

fn make_encoding_error_sentinel(
    row_index: usize,
    column: String,
    is_key_column: bool,
    key_values: HashMap<String, Value>,
    keys_complete: bool,
    message: String,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert(INTERNAL_ENCODING_ERROR_SENTINEL_KEY.to_string(), Value::Bool(true));
    map.insert("rowIndex".to_string(), Value::Number((row_index as u64).into()));
    map.insert("column".to_string(), Value::String(column));
    map.insert("isKeyColumn".to_string(), Value::Bool(is_key_column));
    map.insert("keyValues".to_string(), serde_json::to_value(key_values).unwrap_or(Value::Object(Default::default())));
    map.insert("keysComplete".to_string(), Value::Bool(keys_complete));
    map.insert("message".to_string(), Value::String(message));
    Value::Object(map)
}

fn extract_encoding_error_sentinel(value: &Value) -> Option<EncodingErrorSentinel> {
    let Value::Object(map) = value else { return None };
    if map.get(INTERNAL_ENCODING_ERROR_SENTINEL_KEY).and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let row_index = map.get("rowIndex").and_then(Value::as_u64).unwrap_or(0) as usize;
    let column = map.get("column").and_then(Value::as_str).unwrap_or("").to_string();
    let is_key_column = map.get("isKeyColumn").and_then(Value::as_bool).unwrap_or(false);
    let keys_complete = map.get("keysComplete").and_then(Value::as_bool).unwrap_or(false);
    let message = map.get("message").and_then(Value::as_str).unwrap_or("Character encoding error").to_string();
    let key_values = map
        .get("keyValues")
        .and_then(Value::as_object)
        .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    Some(EncodingErrorSentinel { row_index, column, is_key_column, key_values, keys_complete, message })
}

fn apply_query_encoding_error_sentinels(
    rows: &mut [Vec<Value>],
    messages: &[crate::types::QueryMessage],
    columns: &[String],
    row_offset: usize,
) -> usize {
    let mut tagged = 0usize;
    for msg in messages {
        let Some(code) = msg.code.as_deref() else { continue };
        let Some(detail_str) = msg.detail.as_deref() else { continue };
        if code == ENCODING_ERROR_MESSAGE_CODE {
            let Ok(detail) = serde_json::from_str::<Value>(detail_str) else { continue };
            let Some(row_idx) = detail.get("rowIndex").and_then(Value::as_u64).map(|n| n as usize) else { continue };
            let Some(col_idx) = detail.get("columnIndex").and_then(Value::as_u64).map(|n| n as usize) else { continue };
            let Some(row) = rows.get_mut(row_idx) else { continue };
            if col_idx >= row.len() {
                continue;
            }
            let column = detail
                .get("columnName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .or_else(|| columns.get(col_idx).cloned())
                .unwrap_or_default();
            let is_key_column = detail.get("isKeyColumn").and_then(Value::as_bool).unwrap_or(false);
            let keys_complete = detail.get("keysComplete").and_then(Value::as_bool).unwrap_or(false);
            let key_values = detail
                .get("keyValues")
                .and_then(Value::as_object)
                .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default();
            row[col_idx] = make_encoding_error_sentinel(
                row_offset + row_idx + 1,
                column,
                is_key_column,
                key_values,
                keys_complete,
                msg.message.clone(),
            );
            tagged += 1;
        } else if code == ENCODING_ERROR_OVERFLOW_MESSAGE_CODE {
            let Ok(detail) = serde_json::from_str::<Value>(detail_str) else { continue };
            let Some(cells) = detail.get("cells").and_then(Value::as_array) else { continue };
            for cell in cells {
                let Some(arr) = cell.as_array() else { continue };
                let Some(row_idx) = arr.first().and_then(Value::as_u64).map(|n| n as usize) else { continue };
                let Some(col_idx) = arr.get(1).and_then(Value::as_u64).map(|n| n as usize) else { continue };
                let is_key_column = arr.get(2).and_then(Value::as_bool).unwrap_or(false);
                let Some(row) = rows.get_mut(row_idx) else { continue };
                if col_idx >= row.len() {
                    continue;
                }
                let column = columns.get(col_idx).cloned().unwrap_or_default();
                row[col_idx] = make_encoding_error_sentinel(
                    row_offset + row_idx + 1,
                    column,
                    is_key_column,
                    HashMap::new(),
                    false,
                    msg.message.clone(),
                );
                tagged += 1;
            }
        }
    }
    tagged
}

fn sanitize_row_object(columns: &[String], row: &[Value]) -> HashMap<String, Value> {
    columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            let value = row.get(index).unwrap_or(&NULL_VALUE);
            let clean = if extract_encoding_error_sentinel(value).is_some() { Value::Null } else { value.clone() };
            (column.clone(), clean)
        })
        .collect()
}

fn sanitize_row_object_owned(columns: &[String], row: Vec<Value>) -> HashMap<String, Value> {
    let mut values = HashMap::with_capacity(columns.len());
    let mut row_values = row.into_iter();
    for column in columns {
        let value = row_values.next().unwrap_or(Value::Null);
        let clean = if extract_encoding_error_sentinel(&value).is_some() { Value::Null } else { value };
        values.insert(column.clone(), clean);
    }
    values
}

fn sanitize_key_values_for_row(
    row: &[Value],
    key_columns: &[String],
    column_indexes: &HashMap<&str, usize>,
) -> HashMap<String, Value> {
    let mut map = HashMap::new();
    for column in key_columns {
        if let Some(index) = column_indexes.get(column.as_str()) {
            let value = row_value(row, *index);
            if extract_encoding_error_sentinel(value).is_none() {
                map.insert(column.clone(), value.clone());
            }
        }
    }
    map
}

/// Formats a duplicate-key error so the user can tell which side (source or
/// target) failed, which columns make up the key and which key value repeated.
///
/// Single-column keys render as `Duplicate source key for column(s) [id]: "1"`;
/// composite keys render as `Duplicate target key for column(s) [a, b]: ["1", "2"]`.
fn duplicate_key_error(label: &str, key_columns: &[String], key: &str) -> String {
    let columns = key_columns.join(", ");
    let key_display = if key_columns.len() > 1 {
        let values = key.split('\u{001f}').collect::<Vec<_>>();
        format!("[{}]", values.join(", "))
    } else {
        key.to_string()
    };
    format!("Duplicate {label} key for column(s) [{columns}]: {key_display}")
}

#[derive(Debug, Clone, Copy)]
struct GenerateDataSyncSqlOptions<'a> {
    where_condition: &'a str,
    table_name: &'a str,
    schema: Option<&'a str>,
    columns: &'a [String],
    key_columns: &'a [String],
    column_info: &'a [DataGridColumnInfo],
    diff: &'a DataCompareResult,
    database_type: Option<DatabaseType>,
}

fn select_compare_columns(
    columns: &[String],
    source_columns: Option<&Vec<String>>,
    key_columns: &[String],
    ignored_columns: &[String],
) -> Result<Vec<(String, String)>, String> {
    let ignored: HashSet<String> = ignored_columns.iter().map(|column| column.trim().to_lowercase()).collect();
    let source_names = aligned_source_column_names(columns, source_columns);
    let mut selected = Vec::new();
    for (target, source) in columns.iter().zip(source_names) {
        if ignored.contains(&target.to_lowercase()) || ignored.contains(&source.to_lowercase()) {
            if key_columns.iter().any(|key| key.eq_ignore_ascii_case(target) || key.eq_ignore_ascii_case(&source)) {
                return Err(format!("Key column {target} cannot be ignored"));
            }
        } else {
            selected.push((target.clone(), source));
        }
    }
    Ok(selected)
}

fn key_for(row: &HashMap<String, Value>, key_columns: &[String]) -> String {
    key_columns.iter().map(|column| json_stringify(&value_for(row, column))).collect::<Vec<_>>().join("\u{001f}")
}

fn compare_value_for_trim<'a>(value: &'a Value, trim_strings: bool) -> std::borrow::Cow<'a, Value> {
    if trim_strings {
        if let Value::String(text) = value {
            let trimmed = text.trim();
            if trimmed.len() != text.len() {
                return std::borrow::Cow::Owned(Value::String(trimmed.to_string()));
            }
        }
    }
    std::borrow::Cow::Borrowed(value)
}

fn key_for_row(
    row: &[Value],
    key_columns: &[String],
    column_indexes: &HashMap<&str, usize>,
    trim_strings: bool,
) -> String {
    key_columns
        .iter()
        .map(|column| {
            column_indexes
                .get(column.as_str())
                .map(|index| json_stringify(&compare_value_for_trim(row_value(row, *index), trim_strings)))
                .unwrap_or_else(|| json_stringify(&NULL_VALUE))
        })
        .collect::<Vec<_>>()
        .join("\u{001f}")
}

fn key_values(row: &HashMap<String, Value>, key_columns: &[String]) -> HashMap<String, Value> {
    key_columns.iter().map(|column| (column.clone(), value_for(row, column))).collect()
}

fn key_values_for_row(
    row: &[Value],
    key_columns: &[String],
    column_indexes: &HashMap<&str, usize>,
) -> HashMap<String, Value> {
    key_columns
        .iter()
        .map(|column| {
            let value =
                column_indexes.get(column.as_str()).map(|index| row_value(row, *index).clone()).unwrap_or(Value::Null);
            (column.clone(), value)
        })
        .collect()
}

fn value_for(row: &HashMap<String, Value>, column: &str) -> Value {
    row.get(column).cloned().unwrap_or(Value::Null)
}

fn row_value(row: &[Value], index: usize) -> &Value {
    row.get(index).unwrap_or(&NULL_VALUE)
}

fn normalize_row_len(mut row: Vec<Value>, column_len: usize) -> Vec<Value> {
    if row.len() < column_len {
        row.resize(column_len, Value::Null);
    }
    row
}

fn json_stringify(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_string())
}

fn generate_data_sync_statements(options: &GenerateDataSyncSqlOptions<'_>) -> Vec<String> {
    let table = qualified_table_name(options.database_type, options.schema, options.table_name);
    let column_info = options.column_info;
    let added = generate_insert_sync_statements(options, &table, column_info);
    let sequence_resets = generate_sequence_reset_statements(options, &table, column_info);
    let modified = generate_update_sync_statements(options, &table, column_info);
    let removed = generate_delete_sync_statements(options, &table, column_info);

    let mut statements = Vec::with_capacity(added.len() + sequence_resets.len() + modified.len() + removed.len());
    statements.extend(added);
    statements.extend(sequence_resets);
    statements.extend(modified);
    statements.extend(removed);
    statements
}

/// Rows that share one `INSERT … VALUES (…), (…), …` statement.
///
/// Oracle-family servers take a single row per `INSERT … VALUES`, so the MySQL
/// and PostgreSQL multi-row list is a syntax error there (#15442 reports
/// `ORA-00933: SQL command not properly ended`); those dialects get one
/// statement per added row instead.
fn sync_insert_batch_size(database_type: Option<DatabaseType>) -> usize {
    if database_type.is_some_and(uses_single_row_insert_statements) {
        1
    } else {
        DATA_SYNC_INSERT_BATCH_SIZE
    }
}

fn generate_insert_sync_statements(
    options: &GenerateDataSyncSqlOptions<'_>,
    table: &str,
    column_info: &[DataGridColumnInfo],
) -> Vec<String> {
    let writable_added = options.diff.added.iter().filter(|row| is_writable_added_row(row)).collect::<Vec<_>>();
    if writable_added.is_empty() {
        return Vec::new();
    }
    let writable_columns = options
        .columns
        .iter()
        .filter(|column| !is_non_identity_generated_column(column_info_for(column_info, column)))
        .collect::<Vec<_>>();
    let columns = writable_columns
        .iter()
        .map(|column| quote_table_identifier(options.database_type, column))
        .collect::<Vec<_>>()
        .join(", ");
    if writable_columns.is_empty() {
        return writable_added.par_iter().map(|_| format!("INSERT INTO {table} DEFAULT VALUES;")).collect();
    }
    let writes_identity = |is_identity: fn(Option<&str>) -> bool| {
        writable_columns
            .iter()
            .any(|column| is_identity(column_info_for(column_info, column).and_then(|info| info.extra.as_deref())))
    };
    // SQL Server rejects explicit identity values (error 544) unless IDENTITY_INSERT is on.
    // The wrapper stays inside each statement so a per-statement retry keeps it.
    let sqlserver_identity_insert =
        options.database_type == Some(DatabaseType::SqlServer) && writes_identity(is_identity_column_extra);
    // PostgreSQL rejects explicit values for GENERATED ALWAYS identity columns without an override.
    let overriding = if options.database_type == Some(DatabaseType::Postgres)
        && writes_identity(is_postgres_generated_always_identity_extra)
    {
        " OVERRIDING SYSTEM VALUE"
    } else {
        ""
    };
    writable_added
        .par_chunks(sync_insert_batch_size(options.database_type))
        .map(|chunk| {
            let values = chunk
                .iter()
                .map(|row| {
                    let row_values = writable_columns
                        .iter()
                        .map(|column| {
                            format_grid_sql_literal(
                                row.values.get(*column).unwrap_or(&Value::Null),
                                options.database_type,
                                column_info_for(column_info, column),
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("({row_values})")
                })
                .collect::<Vec<_>>()
                .join(", ");
            let insert = format!("INSERT INTO {table} ({columns}){overriding} VALUES {values};");
            if sqlserver_identity_insert {
                wrap_dameng_identity_insert_sql_for_table(&insert, table)
            } else {
                insert
            }
        })
        .collect()
}

/// Explicit inserts into serial/identity columns do not advance PostgreSQL sequences,
/// so the next default value would collide with a synchronized row. Move each sequence
/// past the column's current maximum once the inserts have run.
///
/// Shares the transfer pipeline's `setval` shape, so like pg_dump the reset can also
/// move a sequence backward when it sits above the table maximum (ids that were
/// allocated and later deleted).
fn generate_sequence_reset_statements(
    options: &GenerateDataSyncSqlOptions<'_>,
    table: &str,
    column_info: &[DataGridColumnInfo],
) -> Vec<String> {
    if options.database_type != Some(DatabaseType::Postgres) || !options.diff.added.iter().any(is_writable_added_row) {
        return Vec::new();
    }
    options
        .columns
        .iter()
        .filter(|column| is_postgres_sequence_backed_column(column_info_for(column_info, column)))
        .map(|column| format!("{};", postgres_sequence_sync_statement(table, column)))
        .collect()
}

fn is_postgres_sequence_backed_column(column_info: Option<&DataGridColumnInfo>) -> bool {
    let Some(column_info) = column_info else {
        return false;
    };
    let extra = column_info.extra.as_deref().unwrap_or("").trim().to_ascii_lowercase();
    let default = column_info.column_default.as_deref().unwrap_or("").trim_start().to_ascii_lowercase();
    extra.contains("identity") || extra.ends_with("serial") || default.starts_with("nextval(")
}

fn sync_where_by_key(
    options: &GenerateDataSyncSqlOptions<'_>,
    column_info: &[DataGridColumnInfo],
    key_values: &HashMap<String, Value>,
) -> String {
    combine_compare_filters(
        &where_by_key(key_values, options.key_columns, options.database_type, column_info),
        options.where_condition,
    )
}

fn generate_update_sync_statements(
    options: &GenerateDataSyncSqlOptions<'_>,
    table: &str,
    column_info: &[DataGridColumnInfo],
) -> Vec<String> {
    let writable_rows =
        options.diff.modified.iter().filter(|row| has_writable_changes(row, column_info)).collect::<Vec<_>>();
    writable_rows
        .par_chunks(DATA_SYNC_CONDITION_BATCH_SIZE)
        .flat_map_iter(|chunk| {
            if chunk.len() == 1 {
                return vec![generate_single_update_statement(options, table, column_info, chunk[0])];
            }
            let changed_columns = options
                .columns
                .iter()
                .filter(|column| !is_non_identity_generated_column(column_info_for(column_info, column)))
                .filter(|column| {
                    chunk.iter().any(|row| {
                        row.changes
                            .iter()
                            .any(|change| change.column == **column && is_writable_change(change, column_info))
                    })
                })
                .collect::<Vec<_>>();
            if changed_columns.is_empty() {
                return Vec::new();
            }
            let assignments = changed_columns
                .iter()
                .map(|column| {
                    let quoted_column = quote_table_identifier(options.database_type, column);
                    let cases = chunk
                        .iter()
                        .filter_map(|row| {
                            let change = row
                                .changes
                                .iter()
                                .find(|change| change.column == **column && is_writable_change(change, column_info))?;
                            Some(format!(
                                "WHEN {} THEN {}",
                                sync_where_by_key(options, column_info, &row.key_values),
                                format_grid_sql_literal(
                                    &change.source,
                                    options.database_type,
                                    column_info_for(column_info, column),
                                )
                            ))
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    format!("{quoted_column} = CASE {cases} ELSE {quoted_column} END")
                })
                .collect::<Vec<_>>()
                .join(", ");
            let where_clause = chunk
                .iter()
                .map(|row| format!("({})", sync_where_by_key(options, column_info, &row.key_values)))
                .collect::<Vec<_>>()
                .join(" OR ");
            vec![format!("UPDATE {table} SET {assignments} WHERE {where_clause};")]
        })
        .collect()
}

fn generate_single_update_statement(
    options: &GenerateDataSyncSqlOptions<'_>,
    table: &str,
    column_info: &[DataGridColumnInfo],
    row: &DataCompareModifiedRow,
) -> String {
    let assignments = row
        .changes
        .iter()
        .filter(|change| is_writable_change(change, column_info))
        .map(|change| {
            format!(
                "{} = {}",
                quote_table_identifier(options.database_type, &change.column),
                format_grid_sql_literal(
                    &change.source,
                    options.database_type,
                    column_info_for(column_info, &change.column),
                )
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("UPDATE {table} SET {assignments} WHERE {};", sync_where_by_key(options, column_info, &row.key_values))
}

fn generate_delete_sync_statements(
    options: &GenerateDataSyncSqlOptions<'_>,
    table: &str,
    column_info: &[DataGridColumnInfo],
) -> Vec<String> {
    let writable_removed = options.diff.removed.iter().filter(|row| is_writable_removed_row(row)).collect::<Vec<_>>();
    writable_removed
        .par_chunks(DATA_SYNC_CONDITION_BATCH_SIZE)
        .map(|chunk| {
            if chunk.len() == 1 {
                return format!(
                    "DELETE FROM {table} WHERE {};",
                    sync_where_by_key(options, column_info, &chunk[0].key_values)
                );
            }
            let where_clause = chunk
                .iter()
                .map(|row| format!("({})", sync_where_by_key(options, column_info, &row.key_values)))
                .collect::<Vec<_>>()
                .join(" OR ");
            format!("DELETE FROM {table} WHERE {where_clause};")
        })
        .collect()
}

async fn connection_database_type(state: &AppState, connection_id: &str) -> Result<DatabaseType, String> {
    state
        .configs
        .read()
        .await
        .get(connection_id)
        .map(|config| config.db_type)
        .ok_or_else(|| format!("Connection config not found: {connection_id}"))
}

fn ensure_data_compare_supported(database_type: DatabaseType, endpoint: &str) -> Result<(), String> {
    if dbx_types::database_manifest::supports_compare_mode(
        &database_type,
        dbx_types::database_manifest::DatabaseCompareMode::Data,
    ) {
        return Ok(());
    }
    Err(format!("{endpoint} database {} does not support data comparison", database_type.as_str()))
}

fn first_count(rows: &[Vec<Value>]) -> Result<u64, String> {
    let value = rows.first().and_then(|row| row.first()).ok_or_else(|| "COUNT query returned no rows".to_string())?;
    match value {
        Value::Number(number) => {
            number.as_u64().or_else(|| number.as_i64().and_then(|value| u64::try_from(value).ok()))
        }
        Value::String(text) => text.parse::<u64>().ok(),
        _ => None,
    }
    .ok_or_else(|| format!("COUNT query returned non-numeric value: {value}"))
}

/// Data compare matches columns case-insensitively across databases that store
/// identifiers with different case conventions (e.g. SQL Server keeps the created
/// case while Oracle stores upper case). `columns` carries target-side names, so
/// the source side is queried with its own names in the same positional order.
fn aligned_source_column_names(columns: &[String], source_columns: Option<&Vec<String>>) -> Vec<String> {
    match source_columns {
        Some(source_columns) if source_columns.len() == columns.len() => source_columns.clone(),
        _ => columns.to_vec(),
    }
}

fn aligned_source_key_columns(columns: &[String], source_columns: &[String], key_columns: &[String]) -> Vec<String> {
    key_columns
        .iter()
        .map(|key| match columns.iter().position(|column| column == key) {
            Some(index) => source_columns[index].clone(),
            None => key.clone(),
        })
        .collect()
}

fn build_key_exclusion_filter(
    database_type: DatabaseType,
    keys: &[String],
    physical_keys: &[String],
    column_info: &[DataGridColumnInfo],
    exclusions: &[DataCompareKeyExclusion],
) -> Result<String, String> {
    let mut predicates = Vec::new();
    for rule in exclusions {
        let index = keys
            .iter()
            .position(|key| key.eq_ignore_ascii_case(rule.column.trim()))
            .ok_or_else(|| format!("Row exclusions must reference a selected match column: {}", rule.column))?;
        let name = physical_keys.get(index).ok_or("Match column mapping is incomplete")?;
        let info = column_info
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("Excluded match column does not exist: {name}"))?;
        if is_binary_compare_type(Some(&info.data_type)) {
            return Err(format!("Binary columns cannot be used as data comparison keys: {name}"));
        }
        let column = quote_table_identifier(Some(database_type), &info.name);
        let data_type = info.data_type.to_ascii_lowercase();
        let character_column = ["char", "text", "clob", "string", "graphic"].iter().any(|ty| data_type.contains(ty))
            || data_type.starts_with("enum")
            || data_type.starts_with("set");
        if rule.exclude_empty_string && !character_column {
            return Err(format!("Empty-string exclusions require a character match column: {name}"));
        }
        let empty_is_null =
            matches!(database_type, DatabaseType::Oracle | DatabaseType::OceanbaseOracle | DatabaseType::Dameng);
        let exclude_null = rule.exclude_null || (rule.exclude_empty_string && empty_is_null);
        let mut conditions = Vec::new();
        if exclude_null {
            conditions.push(format!("{column} IS NOT NULL"));
        }
        let mut values = rule.values.clone();
        if rule.exclude_empty_string && !empty_is_null {
            values.push(String::new());
        }
        let mut literals = Vec::new();
        for value in values {
            let literal = format_data_grid_sql_literal(&Value::String(value.clone()), Some(database_type), Some(info));
            if is_numeric_compare_type(Some(&info.data_type))
                && !literal
                    .as_bytes()
                    .first()
                    .is_some_and(|byte| byte.is_ascii_digit() || matches!(*byte, b'-' | b'+' | b'.'))
            {
                return Err(format!("Invalid numeric exclusion value for {name}: {value}"));
            }
            if !literals.contains(&literal) {
                literals.push(literal);
            }
        }
        // Keep NULL unless explicitly excluded: NOT IN alone would discard it via SQL's UNKNOWN.
        if !literals.is_empty() {
            let not_in = format!("{column} NOT IN ({})", literals.join(", "));
            conditions.push(if exclude_null { not_in } else { format!("({column} IS NULL OR {not_in})") });
        }
        if !conditions.is_empty() {
            predicates.push(format!("({})", conditions.join(" AND ")));
        }
    }
    Ok(predicates.join(" AND "))
}

fn build_filtered_compare_count_sql(database_type: DatabaseType, schema: &str, table: &str, filter: &str) -> String {
    let sql = build_count_table_sql(Some(database_type), Some(schema), table);
    if filter.is_empty() {
        sql
    } else {
        format!("{} WHERE {filter}", sql.trim_end_matches(';'))
    }
}

#[cfg(test)]
fn build_data_compare_select_sql(
    database_type: DatabaseType,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    row_limit: usize,
    offset: usize,
) -> String {
    build_filtered_data_compare_select_sql(
        database_type,
        schema,
        table_name,
        columns,
        key_columns,
        row_limit,
        offset,
        "",
    )
}

fn is_informix_clause_keyword(column: &str) -> bool {
    matches!(
        column.trim().to_ascii_lowercase().as_str(),
        "first"
            | "skip"
            | "limit"
            | "middle"
            | "distinct"
            | "unique"
            | "all"
            | "desc"
            | "asc"
            | "order"
            | "group"
            | "where"
            | "from"
            | "select"
            | "into"
            | "union"
            | "check"
            | "index"
            | "key"
            | "match"
            | "matches"
            | "outer"
            | "inner"
            | "left"
            | "right"
            | "join"
            | "cross"
            | "full"
            | "table"
            | "view"
            | "values"
            | "default"
            | "current"
            | "interval"
            | "today"
            | "user"
            | "case"
            | "when"
            | "then"
            | "else"
            | "end"
            | "and"
            | "or"
            | "not"
            | "in"
            | "is"
            | "null"
            | "like"
            | "between"
            | "exists"
            | "as"
            | "on"
            | "to"
            | "by"
            | "for"
            | "of"
            | "set"
            | "update"
            | "insert"
            | "delete"
            | "create"
            | "alter"
            | "drop"
            | "begin"
            | "commit"
            | "rollback"
            | "work"
            | "temp"
            | "row"
            | "role"
            | "lock"
            | "mode"
            | "option"
            | "public"
            | "range"
            | "unit"
            | "units"
            | "date"
            | "year"
            | "month"
            | "day"
            | "hour"
            | "minute"
            | "second"
            | "fraction"
            | "type"
            | "value"
            | "level"
            | "status"
    )
}

fn quote_compare_column(database_type: DatabaseType, table_name: &str, column: &str) -> String {
    if database_type == DatabaseType::Iris {
        quote_iris_identifier(column, None)
    } else if matches!(database_type, DatabaseType::Informix | DatabaseType::Gbase8s)
        && is_informix_clause_keyword(column)
    {
        format!(
            "{}.{}",
            quote_table_identifier(Some(database_type), table_name),
            quote_table_identifier(Some(database_type), column)
        )
    } else {
        quote_table_identifier(Some(database_type), column)
    }
}

fn is_sql_syntax_error(error: &str) -> bool {
    error.contains("-201")
        || error.contains("SQLSyntaxErrorException")
        || error.to_ascii_lowercase().contains("syntax error")
}

fn annotate_sql_syntax_error(error: String, sql: &str) -> String {
    if !is_sql_syntax_error(&error) {
        return error;
    }
    log::warn!("[data-compare:sql-syntax-error] sql={sql} error={error}");
    let total_chars = sql.chars().count();
    let preview = if total_chars <= 1200 {
        sql.to_string()
    } else {
        let head: String = sql.chars().take(750).collect();
        let tail: String = sql.chars().skip(total_chars - 400).collect();
        format!("{head} ... {tail}")
    };
    format!("{error} [SQL: {preview}]")
}

#[allow(clippy::too_many_arguments)]
fn build_filtered_data_compare_select_sql(
    database_type: DatabaseType,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    row_limit: usize,
    offset: usize,
    filter: &str,
) -> String {
    let table = if database_type == DatabaseType::Iris {
        table_data_qualified_table_name(Some(database_type), Some(schema), table_name, None)
    } else {
        qualified_table_name(Some(database_type), Some(schema), table_name)
    };
    let quote_column = |column: &str| quote_compare_column(database_type, table_name, column);
    let select_columns = if columns.is_empty() {
        "*".to_string()
    } else {
        columns.iter().map(|column| quote_column(column)).collect::<Vec<_>>().join(", ")
    };
    let order_by = if key_columns.is_empty() {
        String::new()
    } else {
        format!(
            " ORDER BY {}",
            key_columns.iter().map(|column| format!("{} ASC", quote_column(column))).collect::<Vec<_>>().join(", ")
        )
    };
    let order_expression = if key_columns.is_empty() {
        "(SELECT NULL)".to_string()
    } else {
        key_columns.iter().map(|column| format!("{} ASC", quote_column(column))).collect::<Vec<_>>().join(", ")
    };
    let where_sql = if filter.is_empty() { String::new() } else { format!(" WHERE {filter}") };

    match pagination_strategy(Some(database_type), PaginationContext::BoundedRead) {
        TablePaginationStrategy::Db2FetchFirst => build_table_data_select_sql(TableDataSelectSqlOptions {
            database_type: Some(database_type),
            schema: Some(schema.to_string()),
            table_name: table_name.to_string(),
            columns: columns.to_vec(),
            order_by: (!key_columns.is_empty()).then_some(order_expression),
            limit: Some(row_limit),
            offset: Some(offset),
            where_input: (!filter.is_empty()).then(|| filter.to_string()),
            project_columns: true,
            ..Default::default()
        }),
        TablePaginationStrategy::FetchFirst => {
            let offset_sql = if offset > 0 { format!(" OFFSET {offset} ROWS") } else { String::new() };
            format!("SELECT {select_columns} FROM {table}{where_sql}{order_by}{offset_sql} FETCH FIRST {row_limit} ROWS ONLY")
        }
        TablePaginationStrategy::Rownum => build_rownum_data_compare_select_sql(
            database_type,
            &format!("{table}{where_sql}"),
            &select_columns,
            &order_by,
            columns,
            row_limit,
            offset,
        ),
        TablePaginationStrategy::SqlServerTop => {
            if offset == 0 {
                return format!("SELECT TOP ({row_limit}) {select_columns} FROM {table}{where_sql}{order_by}");
            }
            let page_alias = quote_table_identifier(Some(DatabaseType::SqlServer), "dbx_page");
            let row_number_alias = quote_table_identifier(Some(DatabaseType::SqlServer), "__dbx_row_num");
            let end = offset + row_limit;
            format!(
                "WITH {page_alias} AS (SELECT {select_columns}, ROW_NUMBER() OVER (ORDER BY {order_expression}) AS {row_number_alias} FROM {table}{where_sql}) SELECT {select_columns} FROM {page_alias} WHERE {row_number_alias} > {offset} AND {row_number_alias} <= {end} ORDER BY {row_number_alias}"
            )
        }
        TablePaginationStrategy::TeradataTop => {
            if offset == 0 {
                return format!("SELECT TOP {row_limit} {select_columns} FROM {table}{order_by}");
            }
            // The window specification needs an ORDER BY. Compares select key columns
            // before paging, so `order_by` is normally ` ORDER BY ...`; `ORDER BY 1`
            // keeps the SQL valid if a keyless compare ever reaches this arm.
            let window = if order_by.is_empty() { "ORDER BY 1" } else { order_by.trim() };
            let end = offset + row_limit;
            format!(
                "SELECT * FROM (SELECT {select_columns}, ROW_NUMBER() OVER ({window}) AS \"__dbx_row_num\" FROM {table}) \"dbx_page\" WHERE \"__dbx_row_num\" > {offset} AND \"__dbx_row_num\" <= {end} ORDER BY \"__dbx_row_num\""
            )
        }
        TablePaginationStrategy::IrisTop => {
            build_iris_table_select_sql(&select_columns, &table, &where_sql, &order_by, row_limit, offset as u64)
        }
        TablePaginationStrategy::InformixFirst => {
            let row_limit_clause =
                if offset > 0 { format!("SKIP {offset} FIRST {row_limit}") } else { format!("FIRST {row_limit}") };
            format!("SELECT {row_limit_clause} {select_columns} FROM {table}{where_sql}{order_by}")
        }
        TablePaginationStrategy::FirebirdRows => {
            let rows = firebird_rows_clause(row_limit, offset);
            format!("SELECT {select_columns} FROM {table}{where_sql}{order_by} {rows}")
        }
        TablePaginationStrategy::AgentMaxRows => format!("SELECT {select_columns} FROM {table}{where_sql}{order_by};"),
        TablePaginationStrategy::Unbounded => format!("SELECT {select_columns} FROM {table}{where_sql}{order_by}"),
        TablePaginationStrategy::QuestDbLimit => {
            if offset > 0 {
                let upper_bound = offset + row_limit;
                format!("SELECT {select_columns} FROM {table}{where_sql}{order_by} LIMIT {offset}, {upper_bound}")
            } else {
                format!("SELECT {select_columns} FROM {table}{where_sql}{order_by} LIMIT {row_limit}")
            }
        }
        TablePaginationStrategy::LimitOffset => {
            let offset_sql = if offset > 0 { format!(" OFFSET {offset}") } else { String::new() };
            format!("SELECT {select_columns} FROM {table}{where_sql}{order_by} LIMIT {row_limit}{offset_sql};")
        }
    }
}

fn build_rownum_data_compare_select_sql(
    database_type: DatabaseType,
    table: &str,
    select_columns: &str,
    order_by: &str,
    columns: &[String],
    row_limit: usize,
    offset: usize,
) -> String {
    let base = format!("SELECT {select_columns} FROM {table}{order_by}");
    if offset == 0 {
        return format!("SELECT {select_columns} FROM ({base}) WHERE ROWNUM <= {row_limit}");
    }

    let row_number_alias = quote_table_identifier(Some(database_type), "__dbx_row_num");
    let end = offset + row_limit;
    let outer_columns = if columns.is_empty() {
        "*".to_string()
    } else {
        columns.iter().map(|column| quote_table_identifier(Some(database_type), column)).collect::<Vec<_>>().join(", ")
    };
    format!(
        "SELECT {outer_columns} FROM (SELECT dbx_inner.*, ROWNUM AS {row_number_alias} FROM ({base}) dbx_inner WHERE ROWNUM <= {end}) WHERE {row_number_alias} > {offset}"
    )
}

#[allow(clippy::too_many_arguments)]
/// Counts and reads must agree before a bounded full comparison can be trusted.
/// A short read (or a concurrent table change) must never produce deletion SQL.
fn validate_full_compare_read(expected: u64, actual: usize, row_budget: usize) -> Result<bool, String> {
    let required = expected.min(row_budget as u64);
    if actual as u64 != required {
        return Err(format!(
            "Comparison read incomplete or table changed: COUNT(*) returned {expected}, expected to read {required} rows, read {actual}. Retry against unchanged tables; no synchronization plan was generated."
        ));
    }
    Ok(expected > actual as u64)
}

/// Fetches the rows a comparison needs, stopping after `row_budget` rows.
///
/// A compare reads both sides into memory and ships the diff to the UI, so an unbounded
/// fetch turns a large table into an out-of-memory freeze on the client. Callers derive
/// `source_truncated` / `target_truncated` from the table's row count versus `row_budget`
/// so a partial diff is never mistaken for a complete one.
///
/// SQL Server and PostgreSQL page by key (seek) instead of by offset: an offset page
/// re-reads every earlier row, which makes a full read quadratic in the table size.
/// `expected_rows` is the table's counted size; when a keyset read ends with a different
/// number of rows (NULL or non-unique keys, a key literal that does not round-trip), the
/// table is re-read with offset paging so the result is never silently incomplete.
async fn fetch_compare_rows(
    state: &AppState,
    connection_id: &str,
    database: &str,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    database_type: DatabaseType,
    fetch_batch_size: usize,
    row_budget: usize,
    expected_rows: u64,
    filter: &str,
) -> Result<Vec<Vec<Value>>, String> {
    if let Some(key_indexes) = keyset_key_indexes(database_type, columns, key_columns).filter(|_| filter.is_empty()) {
        // A keyset page error (e.g. a key column whose rendered text literal does
        // not implicitly cast in a `>` predicate, such as PostgreSQL money/bytea)
        // falls back to offset paging instead of failing a compare that the
        // offset path can still serve.
        let rows = match fetch_compare_rows_by_key(
            state,
            connection_id,
            database,
            schema,
            table_name,
            columns,
            key_columns,
            &key_indexes,
            database_type,
            fetch_batch_size,
            row_budget,
        )
        .await
        {
            Ok(rows) => rows,
            Err(error) => {
                log::warn!(
                    "[data-compare:keyset-fallback] database_type={database_type:?} table={table_name} error={error}"
                );
                None
            }
        };
        if let Some(rows) = rows {
            let expected = expected_rows.min(row_budget as u64);
            if rows.len() as u64 == expected {
                return Ok(rows);
            }
        }
    }

    fetch_compare_rows_by_offset(
        state,
        connection_id,
        database,
        schema,
        table_name,
        columns,
        key_columns,
        database_type,
        fetch_batch_size,
        row_budget,
        0,
        Vec::new(),
        filter,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn fetch_compare_rows_by_offset(
    state: &AppState,
    connection_id: &str,
    database: &str,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    database_type: DatabaseType,
    fetch_batch_size: usize,
    row_budget: usize,
    mut offset: usize,
    mut rows: Vec<Vec<Value>>,
    filter: &str,
) -> Result<Vec<Vec<Value>>, String> {
    while rows.len() < row_budget {
        let batch_size = fetch_batch_size.min(row_budget - rows.len());
        let sql = build_filtered_data_compare_select_sql(
            database_type,
            schema,
            table_name,
            columns,
            key_columns,
            batch_size,
            offset,
            filter,
        );
        let mut result = match execute_sql_statement_with_options(
            state,
            connection_id,
            database,
            &sql,
            Some(schema),
            None,
            QueryExecutionOptions {
                result_key_columns: key_columns.to_vec(),
                tolerate_encoding_errors: true,
                ..compare_query_options(state, connection_id, Some(batch_size)).await
            },
        )
        .await
        {
            Ok(result) => result,
            Err(error) => {
                if matches!(database_type, DatabaseType::Informix | DatabaseType::Gbase8s)
                    && offset > 0
                    && is_sql_syntax_error(&error)
                    && !key_columns.is_empty()
                {
                    if let Some(key_indexes) = key_columns
                        .iter()
                        .map(|key| columns.iter().position(|column| column == key))
                        .collect::<Option<Vec<usize>>>()
                    {
                        if let Some(fallback_rows) = fetch_informix_compare_rows_by_key_fallback(
                            state,
                            connection_id,
                            database,
                            schema,
                            table_name,
                            columns,
                            key_columns,
                            &key_indexes,
                            database_type,
                            fetch_batch_size,
                            row_budget,
                            rows,
                            filter,
                        )
                        .await?
                        {
                            return Ok(fallback_rows);
                        }
                    }
                }
                return Err(annotate_sql_syntax_error(error, &sql));
            }
        };
        let fetched = result.rows.len();
        if result.truncated && fetched < batch_size {
            return Err(format!(
                "Comparison page was truncated: requested {batch_size} rows, received {fetched} at offset {offset}."
            ));
        }
        if fetched == 0 {
            break;
        }
        apply_query_encoding_error_sentinels(&mut result.rows, &result.messages, columns, rows.len());
        rows.extend(result.rows);
        if fetched < batch_size {
            break;
        }
        offset += fetched;
    }

    Ok(rows)
}

/// Fallback for Informix servers that reject `SELECT SKIP <offset> FIRST <limit>` with `-201`.
/// Continues from the already-fetched prefix using keyset paging with `SELECT FIRST <limit>`.
#[allow(clippy::too_many_arguments)]
async fn fetch_informix_compare_rows_by_key_fallback(
    state: &AppState,
    connection_id: &str,
    database: &str,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    key_indexes: &[usize],
    database_type: DatabaseType,
    fetch_batch_size: usize,
    row_budget: usize,
    mut rows: Vec<Vec<Value>>,
    filter: &str,
) -> Result<Option<Vec<Vec<Value>>>, String> {
    let table = qualified_table_name(Some(database_type), Some(schema), table_name);
    let quoted_keys =
        key_columns.iter().map(|column| quote_compare_column(database_type, table_name, column)).collect::<Vec<_>>();
    let select_columns = columns
        .iter()
        .map(|column| quote_compare_column(database_type, table_name, column))
        .collect::<Vec<_>>()
        .join(", ");
    let order_by = quoted_keys.iter().map(|column| format!("{column} ASC")).collect::<Vec<_>>().join(", ");

    while rows.len() < row_budget {
        let Some(last_row) = rows.last() else {
            return Ok(None);
        };
        let Some(boundary) = keyset_boundary_literals(database_type, last_row, key_indexes) else {
            return Ok(None);
        };
        let batch_size = fetch_batch_size.min(row_budget - rows.len());
        let after_pred = keyset_after_predicate(database_type, &quoted_keys, &boundary);
        let combined_filter = combine_compare_filters(filter, &after_pred);
        let sql = format!(
            "SELECT FIRST {batch_size} {select_columns} FROM {table} WHERE {combined_filter} ORDER BY {order_by}"
        );
        let mut result = execute_sql_statement_with_options(
            state,
            connection_id,
            database,
            &sql,
            Some(schema),
            None,
            QueryExecutionOptions {
                result_key_columns: key_columns.to_vec(),
                tolerate_encoding_errors: true,
                ..compare_query_options(state, connection_id, Some(batch_size)).await
            },
        )
        .await
        .map_err(|error| annotate_sql_syntax_error(error, &sql))?;
        let fetched = result.rows.len();
        if fetched == 0 {
            break;
        }
        apply_query_encoding_error_sentinels(&mut result.rows, &result.messages, columns, rows.len());
        rows.extend(result.rows);
        if fetched < batch_size {
            break;
        }
    }

    Ok(Some(rows))
}

/// Reads pages by key. Returns `None` when a page boundary cannot be expressed as a key
/// predicate (a NULL or structured key value), so the caller falls back to offset paging.
#[allow(clippy::too_many_arguments)]
async fn fetch_compare_rows_by_key(
    state: &AppState,
    connection_id: &str,
    database: &str,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    key_indexes: &[usize],
    database_type: DatabaseType,
    fetch_batch_size: usize,
    row_budget: usize,
) -> Result<Option<Vec<Vec<Value>>>, String> {
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut after: Option<Vec<String>> = None;

    while rows.len() < row_budget {
        let batch_size = fetch_batch_size.min(row_budget - rows.len());
        let sql = build_keyset_data_compare_select_sql(
            database_type,
            schema,
            table_name,
            columns,
            key_columns,
            batch_size,
            after.as_deref(),
        );
        let mut result = execute_sql_statement_with_options(
            state,
            connection_id,
            database,
            &sql,
            Some(schema),
            None,
            QueryExecutionOptions {
                result_key_columns: key_columns.to_vec(),
                tolerate_encoding_errors: true,
                ..compare_query_options(state, connection_id, Some(batch_size)).await
            },
        )
        .await?;
        let fetched = result.rows.len();
        if fetched == 0 {
            break;
        }
        apply_query_encoding_error_sentinels(&mut result.rows, &result.messages, columns, rows.len());
        rows.extend(result.rows);
        if fetched < batch_size {
            break;
        }
        let Some(last_row) = rows.last() else { break };
        let Some(boundary) = keyset_boundary_literals(database_type, last_row, key_indexes) else {
            return Ok(None);
        };
        after = Some(boundary);
    }

    Ok(Some(rows))
}

/// Positions of the key columns in `columns`, when this database pages compares by key.
fn keyset_key_indexes(database_type: DatabaseType, columns: &[String], key_columns: &[String]) -> Option<Vec<usize>> {
    if !matches!(database_type, DatabaseType::SqlServer | DatabaseType::Postgres) || key_columns.is_empty() {
        return None;
    }
    key_columns.iter().map(|key| columns.iter().position(|column| column == key)).collect()
}

/// SQL literals for the last row's key values; `None` when one cannot bound a key range.
fn keyset_boundary_literals(database_type: DatabaseType, row: &[Value], key_indexes: &[usize]) -> Option<Vec<String>> {
    key_indexes
        .iter()
        .map(|&index| {
            let value = row.get(index)?;
            matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
                .then(|| format_grid_sql_literal(value, Some(database_type), None))
        })
        .collect()
}

/// Builds one keyset page: rows ordered by key, strictly after the `after` key literals.
fn build_keyset_data_compare_select_sql(
    database_type: DatabaseType,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    row_limit: usize,
    after: Option<&[String]>,
) -> String {
    let table = qualified_table_name(Some(database_type), Some(schema), table_name);
    let quote_column = |column: &str| quote_table_identifier(Some(database_type), column);
    let select_columns = columns.iter().map(|column| quote_column(column)).collect::<Vec<_>>().join(", ");
    let quoted_keys = key_columns.iter().map(|column| quote_column(column)).collect::<Vec<_>>();
    let order_by = quoted_keys.iter().map(|column| format!("{column} ASC")).collect::<Vec<_>>().join(", ");
    let where_sql = after
        .map(|literals| format!(" WHERE {}", keyset_after_predicate(database_type, &quoted_keys, literals)))
        .unwrap_or_default();

    if database_type == DatabaseType::SqlServer {
        format!("SELECT TOP ({row_limit}) {select_columns} FROM {table}{where_sql} ORDER BY {order_by}")
    } else {
        format!("SELECT {select_columns} FROM {table}{where_sql} ORDER BY {order_by} LIMIT {row_limit};")
    }
}

/// `(k1, k2) > (v1, v2)` - PostgreSQL compares row values natively (and seeks a composite
/// index with it); SQL Server needs the expanded `k1 > v1 OR (k1 = v1 AND k2 > v2)` form.
fn keyset_after_predicate(database_type: DatabaseType, quoted_keys: &[String], literals: &[String]) -> String {
    if quoted_keys.len() == 1 {
        return format!("{} > {}", quoted_keys[0], literals[0]);
    }
    if database_type == DatabaseType::Postgres {
        return format!("({}) > ({})", quoted_keys.join(", "), literals.join(", "));
    }
    (0..quoted_keys.len())
        .map(|position| {
            let mut terms = (0..position)
                .map(|earlier| format!("{} = {}", quoted_keys[earlier], literals[earlier]))
                .collect::<Vec<_>>();
            terms.push(format!("{} > {}", quoted_keys[position], literals[position]));
            format!("({})", terms.join(" AND "))
        })
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn where_by_key(
    key_values: &HashMap<String, Value>,
    key_columns: &[String],
    database_type: Option<DatabaseType>,
    column_info: &[DataGridColumnInfo],
) -> String {
    key_columns
        .iter()
        .map(|column| {
            let identifier = quote_table_identifier(database_type, column);
            let value = key_values.get(column).unwrap_or(&Value::Null);
            if value.is_null() {
                format!("{identifier} IS NULL")
            } else {
                format!(
                    "{identifier} = {}",
                    format_grid_sql_literal(value, database_type, column_info_for(column_info, column))
                )
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn is_binary_compare_type(data_type: Option<&str>) -> bool {
    let Some(data_type) = data_type else { return false };
    let data_type = data_type.trim().to_ascii_lowercase();
    data_type.contains("blob")
        || data_type.contains("binary")
        || data_type.contains("for bit data")
        || data_type == "bit"
        || data_type.starts_with("bit(")
        || data_type == "image"
        || data_type == "bytea"
}

fn is_numeric_compare_type(data_type: Option<&str>) -> bool {
    let Some(data_type) = data_type else { return false };
    let ty = data_type.trim().to_ascii_lowercase();
    [
        "tinyint",
        "smallint",
        "mediumint",
        "int",
        "integer",
        "bigint",
        "decimal",
        "numeric",
        "number",
        "real",
        "float",
        "double",
        "decfloat",
        "serial",
    ]
    .iter()
    .any(|name| ty == *name || ty.starts_with(&format!("{name}(")) || ty.starts_with(&format!("{name} ")))
}

fn normalize_numeric_compare_rows(
    columns: &[String],
    rows: Vec<Vec<Value>>,
    numeric_columns: &HashSet<&str>,
) -> Vec<Vec<Value>> {
    let indexes = columns
        .iter()
        .enumerate()
        .filter_map(|(index, name)| numeric_columns.contains(name.as_str()).then_some(index))
        .collect::<Vec<_>>();
    rows.into_iter()
        .map(|mut row| {
            for index in &indexes {
                if let Some(value) = row.get_mut(*index) {
                    if let Some(normalized) = normalize_numeric_compare_value(value) {
                        *value = Value::String(normalized);
                    }
                }
            }
            row
        })
        .collect()
}

fn normalize_numeric_compare_value(value: &Value) -> Option<String> {
    if value.is_null() || value.is_boolean() {
        return None;
    }
    let raw = match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        _ => return None,
    };
    let (negative, unsigned) = raw.strip_prefix('-').map_or((false, raw.as_str()), |value| (true, value));
    let (mantissa, exponent) = unsigned
        .find(['e', 'E'])
        .map(|index| {
            let (mantissa, exponent) = unsigned.split_at(index);
            (mantissa, exponent[1..].parse::<i32>().ok())
        })
        .unwrap_or((unsigned, Some(0)));
    let Some(exponent) = exponent.filter(|value| value.unsigned_abs() <= 100_000) else {
        return Some(raw);
    };
    let mut parts = mantissa.split('.');
    let integer = parts.next()?;
    let fraction = parts.next().unwrap_or("");
    if parts.next().is_some()
        || integer.is_empty()
        || !integer.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Some(raw);
    }
    let digits = format!("{integer}{fraction}");
    let decimal_position = integer.len() as i64 + i64::from(exponent);
    let (integer, fraction) = if decimal_position <= 0 {
        ("0".to_string(), format!("{}{digits}", "0".repeat((-decimal_position) as usize)))
    } else if decimal_position as usize >= digits.len() {
        (format!("{digits}{}", "0".repeat(decimal_position as usize - digits.len())), String::new())
    } else {
        let position = decimal_position as usize;
        (digits[..position].to_string(), digits[position..].to_string())
    };
    let integer = integer.trim_start_matches('0');
    let integer = if integer.is_empty() { "0" } else { integer };
    let fraction = fraction.trim_end_matches('0');
    let is_zero = integer == "0" && fraction.is_empty();
    Some(format!(
        "{}{integer}{}{}",
        if negative && !is_zero { "-" } else { "" },
        if fraction.is_empty() { "" } else { "." },
        fraction
    ))
}

/// Exact base-10 arithmetic: never round a value into the one-cent boundary.
fn numeric_difference_within_cent(source: &Value, target: &Value) -> Option<String> {
    fn decimal(value: &Value) -> Option<(BigInt, usize)> {
        let canonical = normalize_numeric_compare_value(value)?;
        let (negative, unsigned) = canonical.strip_prefix('-').map_or((false, canonical.as_str()), |v| (true, v));
        let mut parts = unsigned.split('.');
        let integer = parts.next()?;
        let fraction = parts.next().unwrap_or("");
        if parts.next().is_some()
            || integer.is_empty()
            || !integer.bytes().all(|c| c.is_ascii_digit())
            || !fraction.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        let digits = format!("{integer}{fraction}");
        let integer = BigInt::parse_bytes(digits.as_bytes(), 10)?;
        Some((if negative { -integer } else { integer }, fraction.len()))
    }
    let (source, source_scale) = decimal(source)?;
    let (target, target_scale) = decimal(target)?;
    let scale = source_scale.max(target_scale).max(2);
    let source = source * BigInt::from(10).pow(u32::try_from(scale - source_scale).ok()?);
    let target = target * BigInt::from(10).pow(u32::try_from(scale - target_scale).ok()?);
    let difference = source - target;
    let difference = if difference < BigInt::from(0) { -difference } else { difference };
    let threshold = BigInt::from(10).pow(u32::try_from(scale - 2).ok()?);
    if difference > threshold {
        return None;
    }
    let digits = format!("{:0>width$}", difference.to_string(), width = scale + 1);
    let (integer, fraction) = digits.split_at(digits.len() - scale);
    let fraction = fraction.trim_end_matches('0');
    Some(if fraction.is_empty() { integer.to_string() } else { format!("{integer}.{fraction}") })
}

fn format_grid_sql_literal(
    value: &Value,
    database_type: Option<DatabaseType>,
    column_info: Option<&DataGridColumnInfo>,
) -> String {
    format_data_grid_sql_literal(value, database_type, column_info)
}

fn column_info_for<'a>(columns: &'a [DataGridColumnInfo], name: &str) -> Option<&'a DataGridColumnInfo> {
    let normalized = name.to_ascii_lowercase();
    columns.iter().find(|column| column.name.to_ascii_lowercase() == normalized)
}

fn is_non_identity_generated_column(column_info: Option<&DataGridColumnInfo>) -> bool {
    let extra = column_info.and_then(|column| column.extra.as_deref()).unwrap_or("").to_ascii_lowercase();
    // Keep this aligned with data_grid_sql: identity also says "generated always" but remains explicitly writable.
    extra.contains("generated always as") && !extra.contains("identity")
}

fn contains_replacement_char(value: &Value) -> bool {
    matches!(value, Value::String(text) if text.contains('\u{FFFD}'))
}

fn key_values_have_replacement_char(key_values: &HashMap<String, Value>) -> bool {
    key_values.values().any(contains_replacement_char)
}

fn is_writable_change(change: &DataCompareChangedCell, column_info: &[DataGridColumnInfo]) -> bool {
    !is_non_identity_generated_column(column_info_for(column_info, &change.column))
        && !contains_replacement_char(&change.source)
}

fn is_writable_added_row(row: &DataCompareRow) -> bool {
    !key_values_have_replacement_char(&row.key_values) && !row.values.values().any(contains_replacement_char)
}

fn is_writable_removed_row(row: &DataCompareRow) -> bool {
    !key_values_have_replacement_char(&row.key_values)
}

fn has_writable_changes(row: &DataCompareModifiedRow, column_info: &[DataGridColumnInfo]) -> bool {
    !key_values_have_replacement_char(&row.key_values)
        && row.changes.iter().any(|change| is_writable_change(change, column_info))
}

fn data_grid_column_info(column: crate::types::ColumnInfo) -> DataGridColumnInfo {
    DataGridColumnInfo {
        name: column.name,
        data_type: column.data_type,
        is_nullable: column.is_nullable,
        is_primary_key: column.is_primary_key,
        column_default: column.column_default,
        extra: column.extra,
        collation: column.collation,
    }
}

/// Rows per side a compare may read for a given degradation level.
fn rows_read_budget(level: &DegradationLevel, threshold: &DegradationThreshold) -> usize {
    match level {
        DegradationLevel::Full => usize::try_from(threshold.full_compare_max_rows).unwrap_or(usize::MAX).max(1),
        DegradationLevel::Sample => threshold.sample_size.max(1),
        DegradationLevel::SkipWithRisk => 0,
    }
}

fn selected_degradation_level(
    mode: Option<&DataCompareMode>,
    source_row_count: u64,
    target_row_count: u64,
    threshold: &DegradationThreshold,
) -> DegradationLevel {
    match mode {
        Some(DataCompareMode::Full) => DegradationLevel::Full,
        Some(DataCompareMode::Sample) => DegradationLevel::Sample,
        None => should_degrade(source_row_count, target_row_count, threshold),
    }
}

fn selected_rows_read_budget(
    mode: Option<&DataCompareMode>,
    level: &DegradationLevel,
    threshold: &DegradationThreshold,
) -> usize {
    match mode {
        Some(DataCompareMode::Full) => usize::MAX,
        Some(DataCompareMode::Sample) => threshold.sample_size.max(1),
        None => rows_read_budget(level, threshold),
    }
}

fn should_degrade(source_row_count: u64, target_row_count: u64, threshold: &DegradationThreshold) -> DegradationLevel {
    let max_count = source_row_count.max(target_row_count);
    if max_count <= threshold.full_compare_max_rows {
        DegradationLevel::Full
    } else if max_count <= threshold.sample_max_rows {
        DegradationLevel::Sample
    } else {
        DegradationLevel::SkipWithRisk
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DegradationEvent {
    pub source_row_count: u64,
    pub target_row_count: u64,
    pub decided_level: String,
    pub sample_rate: f64,
    pub confidence: f64,
    pub auto_decision: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DegradationChain {
    pub threshold: DegradationThreshold,
    pub events: Vec<DegradationEvent>,
    pub auto_upgrade_enabled: bool,
    pub auto_downgrade_enabled: bool,
}

impl DegradationChain {
    pub fn new(threshold: DegradationThreshold) -> Self {
        Self { threshold, events: Vec::new(), auto_upgrade_enabled: true, auto_downgrade_enabled: true }
    }

    pub fn decide(
        &mut self,
        source_row_count: u64,
        target_row_count: u64,
        metrics: Option<&crate::risk_metrics::DegradationMetrics>,
    ) -> DegradationLevel {
        let max_count = source_row_count.max(target_row_count);
        let new_level = if max_count <= self.threshold.full_compare_max_rows {
            DegradationLevel::Full
        } else if max_count <= self.threshold.sample_max_rows {
            DegradationLevel::Sample
        } else {
            DegradationLevel::SkipWithRisk
        };

        let (sample_rate, confidence) = match &new_level {
            DegradationLevel::Full => (1.0, 1.0),
            DegradationLevel::Sample => {
                let rate = self.threshold.sample_size as f64 / max_count as f64;
                let conf = 0.95 * rate;
                (rate, conf.clamp(0.5, 0.95))
            }
            DegradationLevel::SkipWithRisk => (0.0, 0.0),
        };

        if self.auto_upgrade_enabled {
            if let Some(last) = self.events.last() {
                let auto_upgrade = matches!(
                    (last.decided_level.as_str(), &new_level),
                    ("skip_with_risk", DegradationLevel::Sample) | ("sample", DegradationLevel::Full)
                );
                if auto_upgrade {
                    if let Some(m) = metrics {
                        m.record_auto_upgrade();
                    }
                }
            }
        }

        if self.auto_downgrade_enabled {
            if let Some(last) = self.events.last() {
                let auto_downgrade = matches!(
                    (last.decided_level.as_str(), &new_level),
                    ("full", DegradationLevel::Sample | DegradationLevel::SkipWithRisk)
                        | ("sample", DegradationLevel::SkipWithRisk)
                );
                if auto_downgrade {
                    if let Some(m) = metrics {
                        m.record_auto_downgrade();
                    }
                }
            }
        }

        if let Some(m) = metrics {
            m.record_degradation(&new_level.to_string(), sample_rate, confidence);
        }

        let auto_decision = if new_level == DegradationLevel::Full {
            "auto".to_string()
        } else if new_level == DegradationLevel::Sample {
            "auto_degraded".to_string()
        } else {
            "auto_skipped".to_string()
        };

        self.events.push(DegradationEvent {
            source_row_count,
            target_row_count,
            decided_level: new_level.to_string(),
            sample_rate,
            confidence,
            auto_decision,
            timestamp: chrono::Utc::now().to_rfc3339(),
        });

        new_level
    }

    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    pub fn last_event(&self) -> Option<&DegradationEvent> {
        self.events.last()
    }
}

impl Default for DegradationChain {
    fn default() -> Self {
        Self::new(DegradationThreshold::default())
    }
}

fn uses_oracle_rownum_sampling(database_type: DatabaseType) -> bool {
    matches!(database_type, DatabaseType::Oracle | DatabaseType::OceanbaseOracle | DatabaseType::Dameng)
}

fn build_limited_sampling_select_sql(
    database_type: DatabaseType,
    table: &str,
    select_columns: &str,
    order_by: Option<&str>,
    row_limit: usize,
) -> String {
    match pagination_strategy(Some(database_type), PaginationContext::BoundedRead) {
        TablePaginationStrategy::Rownum if uses_oracle_rownum_sampling(database_type) => {
            if let Some(order_by) = order_by {
                format!(
                    "SELECT {select_columns} FROM (SELECT {select_columns} FROM {table} ORDER BY {order_by}) WHERE ROWNUM <= {row_limit}"
                )
            } else {
                format!("SELECT {select_columns} FROM {table} WHERE ROWNUM <= {row_limit}")
            }
        }
        TablePaginationStrategy::SqlServerTop => {
            let order = order_by.map(|order_by| format!(" ORDER BY {order_by}")).unwrap_or_default();
            format!("SELECT TOP ({row_limit}) {select_columns} FROM {table}{order}")
        }
        TablePaginationStrategy::InformixFirst => {
            let order = order_by.map(|order_by| format!(" ORDER BY {order_by}")).unwrap_or_default();
            format!("SELECT FIRST {row_limit} {select_columns} FROM {table}{order}")
        }
        TablePaginationStrategy::Db2FetchFirst => {
            if row_limit == 0 {
                return format!("SELECT {select_columns} FROM {table} WHERE 1 = 0");
            }
            let order = order_by.map(|order_by| format!(" ORDER BY {order_by}")).unwrap_or_default();
            format!("SELECT {select_columns} FROM {table}{order} FETCH FIRST {row_limit} ROWS ONLY")
        }
        _ => {
            let order = order_by.map(|order_by| format!(" ORDER BY {order_by}")).unwrap_or_default();
            format!("SELECT {select_columns} FROM {table}{order} LIMIT {row_limit}")
        }
    }
}

fn build_sampling_union_sql(parts: &[String]) -> String {
    parts
        .iter()
        .enumerate()
        .map(|(branch, sql)| format!("SELECT dbx_sample.*, '{branch}' AS dbx_sample_branch FROM ({sql}) dbx_sample"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ")
}

/// Returns the rows fetched for a sampling strategy, collapsing duplicates
/// that multi-branch sampling can fabricate.
///
/// `Hybrid` and `ExtremeValues` sampling merge several independent SELECT
/// branches with `UNION ALL` (random + key ASC extremes + key DESC extremes
/// for Hybrid, ASC + DESC extremes for ExtremeValues). The same physical row
/// can be picked by more than one branch - for example the random branch
/// hitting a key that the head/tail extreme branches already selected. That
/// branch overlap is an artifact of sampling and must not be mistaken for a
/// duplicate key in the compared table. The trailing internal branch marker
/// lets us retain the largest occurrence count within any single branch before
/// `collect_compare_rows` runs, then remove the marker from the returned rows.
///
/// Both identical rows within a branch and rows sharing a key but differing
/// in other columns are kept for the duplicate-key check. The `Random` strategy cannot
/// fabricate duplicates, so its rows pass through untouched and genuine
/// duplicates stay visible.
fn sampled_rows_for(strategy: &SamplingStrategy, rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    match strategy {
        SamplingStrategy::Random => rows,
        SamplingStrategy::ExtremeValues | SamplingStrategy::Hybrid => dedupe_sampled_rows(rows),
    }
}

fn dedupe_sampled_rows(rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    let mut counts: HashMap<Vec<Value>, (HashMap<Value, usize>, usize)> = HashMap::with_capacity(rows.len());
    let mut sampled_rows = Vec::with_capacity(rows.len());
    for mut row in rows {
        let Some(branch) = row.pop() else {
            sampled_rows.push(row);
            continue;
        };
        let (branch_counts, retained_count) = counts.entry(row.clone()).or_default();
        let branch_count = branch_counts.entry(branch).or_default();
        *branch_count += 1;
        if *branch_count > *retained_count {
            *retained_count = *branch_count;
            sampled_rows.push(row);
        }
    }
    sampled_rows
}

#[cfg(test)]
fn build_sampling_select_sql(
    database_type: DatabaseType,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    strategy: &SamplingStrategy,
    sample_size: usize,
) -> String {
    build_filtered_sampling_select_sql(
        database_type,
        schema,
        table_name,
        columns,
        key_columns,
        strategy,
        sample_size,
        "",
    )
}

#[allow(clippy::too_many_arguments)]
fn build_filtered_sampling_select_sql(
    database_type: DatabaseType,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    strategy: &SamplingStrategy,
    sample_size: usize,
    filter: &str,
) -> String {
    let table = qualified_table_name(Some(database_type), Some(schema), table_name);
    let select_columns = if columns.is_empty() {
        "*".to_string()
    } else {
        columns.iter().map(|column| quote_table_identifier(Some(database_type), column)).collect::<Vec<_>>().join(", ")
    };
    // Every sampling branch reads the same filtered relation before applying its limit.
    let table = if filter.is_empty() {
        table
    } else {
        format!("(SELECT {select_columns} FROM {table} WHERE {filter}) dbx_filtered")
    };

    match strategy {
        SamplingStrategy::Random => match database_type {
            DatabaseType::Db2 => {
                build_limited_sampling_select_sql(database_type, &table, &select_columns, Some("RAND()"), sample_size)
            }
            DatabaseType::Postgres | DatabaseType::Redshift | DatabaseType::DuckDb | DatabaseType::Databricks => {
                if filter.is_empty() {
                    format!("SELECT {select_columns} FROM {table} TABLESAMPLE SYSTEM (1) LIMIT {sample_size}")
                } else {
                    format!("SELECT {select_columns} FROM {table} ORDER BY RANDOM() LIMIT {sample_size}")
                }
            }
            DatabaseType::SqlServer => {
                if filter.is_empty() {
                    format!("SELECT TOP ({sample_size}) {select_columns} FROM {table} TABLESAMPLE ({sample_size} ROWS)")
                } else {
                    format!("SELECT TOP ({sample_size}) {select_columns} FROM {table} ORDER BY NEWID()")
                }
            }
            DatabaseType::Mysql | DatabaseType::Doris | DatabaseType::StarRocks | DatabaseType::Goldendb => {
                format!("SELECT {select_columns} FROM {table} ORDER BY RAND() LIMIT {sample_size}")
            }
            DatabaseType::Sqlite | DatabaseType::Rqlite | DatabaseType::Turso => {
                format!("SELECT {select_columns} FROM {table} ORDER BY RANDOM() LIMIT {sample_size}")
            }
            DatabaseType::ClickHouse => {
                format!("SELECT {select_columns} FROM {table} ORDER BY rand() LIMIT {sample_size}")
            }
            DatabaseType::Oracle | DatabaseType::OceanbaseOracle | DatabaseType::Dameng => {
                format!("SELECT {select_columns} FROM (SELECT {select_columns} FROM {table} ORDER BY DBMS_RANDOM.VALUE) WHERE ROWNUM <= {sample_size}")
            }
            DatabaseType::Iris => {
                format!("SELECT TOP {sample_size} {select_columns} FROM {table} ORDER BY RAND()")
            }
            DatabaseType::Questdb => {
                format!("SELECT {select_columns} FROM {table} ORDER BY RAND() LIMIT {sample_size}")
            }
            DatabaseType::Informix | DatabaseType::Gbase8s => {
                format!("SELECT FIRST {sample_size} {select_columns} FROM {table}")
            }
            _ => {
                if key_columns.is_empty() {
                    format!("SELECT {select_columns} FROM {table} LIMIT {sample_size}")
                } else {
                    let order_by = key_columns
                        .iter()
                        .map(|column| format!("{} ASC", quote_table_identifier(Some(database_type), column)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("SELECT {select_columns} FROM {table} ORDER BY {order_by} LIMIT {sample_size}")
                }
            }
        },
        SamplingStrategy::ExtremeValues => {
            if key_columns.is_empty() {
                return build_limited_sampling_select_sql(database_type, &table, &select_columns, None, sample_size);
            }
            let order_keys = key_columns
                .iter()
                .map(|column| format!("{} ASC", quote_table_identifier(Some(database_type), column)))
                .collect::<Vec<_>>();
            let asc_order = order_keys.join(", ");
            let desc_order = key_columns
                .iter()
                .map(|column| format!("{} DESC", quote_table_identifier(Some(database_type), column)))
                .collect::<Vec<_>>()
                .join(", ");

            let head_count = sample_size / 2;
            let tail_count = sample_size - head_count;
            let head =
                build_limited_sampling_select_sql(database_type, &table, &select_columns, Some(&asc_order), head_count);
            let tail = build_limited_sampling_select_sql(
                database_type,
                &table,
                &select_columns,
                Some(&desc_order),
                tail_count,
            );

            build_sampling_union_sql(&[head, tail])
        }
        SamplingStrategy::Hybrid => {
            if key_columns.is_empty() {
                return build_limited_sampling_select_sql(database_type, &table, &select_columns, None, sample_size);
            }
            let order_keys = key_columns
                .iter()
                .map(|column| format!("{} ASC", quote_table_identifier(Some(database_type), column)))
                .collect::<Vec<_>>();
            let asc_order = order_keys.join(", ");
            let desc_order = key_columns
                .iter()
                .map(|column| format!("{} DESC", quote_table_identifier(Some(database_type), column)))
                .collect::<Vec<_>>()
                .join(", ");

            let random_count = sample_size / 2;
            let head_count = (sample_size - random_count) / 2;
            let tail_count = sample_size - random_count - head_count;

            let random_part = match database_type {
                DatabaseType::Db2 => build_limited_sampling_select_sql(
                    database_type,
                    &table,
                    &select_columns,
                    Some("RAND()"),
                    random_count,
                ),
                DatabaseType::Postgres | DatabaseType::Redshift | DatabaseType::DuckDb | DatabaseType::Databricks => {
                    if filter.is_empty() {
                        format!("SELECT {select_columns} FROM {table} TABLESAMPLE SYSTEM (1) LIMIT {random_count}")
                    } else {
                        format!("SELECT {select_columns} FROM {table} ORDER BY RANDOM() LIMIT {random_count}")
                    }
                }
                DatabaseType::SqlServer => {
                    if filter.is_empty() {
                        format!(
                        "SELECT TOP ({random_count}) {select_columns} FROM {table} TABLESAMPLE ({random_count} ROWS)"
                    )
                    } else {
                        format!("SELECT TOP ({random_count}) {select_columns} FROM {table} ORDER BY NEWID()")
                    }
                }
                DatabaseType::Mysql | DatabaseType::Doris | DatabaseType::StarRocks | DatabaseType::Goldendb => {
                    format!("SELECT {select_columns} FROM {table} ORDER BY RAND() LIMIT {random_count}")
                }
                DatabaseType::Sqlite | DatabaseType::Rqlite | DatabaseType::Turso => {
                    format!("SELECT {select_columns} FROM {table} ORDER BY RANDOM() LIMIT {random_count}")
                }
                DatabaseType::ClickHouse => {
                    format!("SELECT {select_columns} FROM {table} ORDER BY rand() LIMIT {random_count}")
                }
                DatabaseType::Oracle | DatabaseType::OceanbaseOracle | DatabaseType::Dameng => {
                    build_limited_sampling_select_sql(
                        database_type,
                        &table,
                        &select_columns,
                        Some("DBMS_RANDOM.VALUE"),
                        random_count,
                    )
                }
                DatabaseType::Iris => {
                    format!("SELECT TOP {random_count} {select_columns} FROM {table} ORDER BY RAND()")
                }
                DatabaseType::Questdb => {
                    format!("SELECT {select_columns} FROM {table} ORDER BY RAND() LIMIT {random_count}")
                }
                DatabaseType::Informix | DatabaseType::Gbase8s => {
                    format!("SELECT FIRST {random_count} {select_columns} FROM {table}")
                }
                _ => {
                    format!("SELECT {select_columns} FROM {table} LIMIT {random_count}")
                }
            };
            let head =
                build_limited_sampling_select_sql(database_type, &table, &select_columns, Some(&asc_order), head_count);
            let tail = build_limited_sampling_select_sql(
                database_type,
                &table,
                &select_columns,
                Some(&desc_order),
                tail_count,
            );

            build_sampling_union_sql(&[random_part, head, tail])
        }
    }
}

/// Informix and GBase 8s reject `ORDER BY RAND()` and forbid `FIRST` / `ORDER BY`
/// inside derived-table subqueries (`FROM (SELECT FIRST ... ORDER BY ...) dbx_sample`),
/// returning `-201: A syntax error has occurred`. Run each sampling branch as a plain
/// top-level `SELECT FIRST <n>` statement instead and merge/deduplicate in Rust.
#[allow(clippy::too_many_arguments)]
fn build_informix_sampling_branch_queries(
    database_type: DatabaseType,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    strategy: &SamplingStrategy,
    sample_size: usize,
    filter: &str,
) -> Vec<(usize, String)> {
    if sample_size == 0 {
        return Vec::new();
    }
    let table = qualified_table_name(Some(database_type), Some(schema), table_name);
    let select_columns = if columns.is_empty() {
        "*".to_string()
    } else {
        columns
            .iter()
            .map(|column| quote_compare_column(database_type, table_name, column))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let where_sql = if filter.is_empty() { String::new() } else { format!(" WHERE {filter}") };
    let plain_query = |limit: usize, order_by: Option<&str>| {
        let order = order_by.map(|clause| format!(" ORDER BY {clause}")).unwrap_or_default();
        format!("SELECT FIRST {limit} {select_columns} FROM {table}{where_sql}{order}")
    };

    if matches!(strategy, SamplingStrategy::Random) || key_columns.is_empty() {
        return vec![(sample_size, plain_query(sample_size, None))];
    }

    let asc_order = key_columns
        .iter()
        .map(|column| format!("{} ASC", quote_compare_column(database_type, table_name, column)))
        .collect::<Vec<_>>()
        .join(", ");
    let desc_order = key_columns
        .iter()
        .map(|column| format!("{} DESC", quote_compare_column(database_type, table_name, column)))
        .collect::<Vec<_>>()
        .join(", ");

    let mut branches = Vec::new();
    match strategy {
        SamplingStrategy::Random => unreachable!(),
        SamplingStrategy::ExtremeValues => {
            let head_count = sample_size / 2;
            let tail_count = sample_size - head_count;
            if head_count > 0 {
                branches.push((head_count, plain_query(head_count, Some(&asc_order))));
            }
            if tail_count > 0 {
                branches.push((tail_count, plain_query(tail_count, Some(&desc_order))));
            }
        }
        SamplingStrategy::Hybrid => {
            let random_count = sample_size / 2;
            let head_count = (sample_size - random_count) / 2;
            let tail_count = sample_size - random_count - head_count;
            if random_count > 0 {
                branches.push((random_count, plain_query(random_count, None)));
            }
            if head_count > 0 {
                branches.push((head_count, plain_query(head_count, Some(&asc_order))));
            }
            if tail_count > 0 {
                branches.push((tail_count, plain_query(tail_count, Some(&desc_order))));
            }
        }
    }
    branches
}

#[allow(clippy::too_many_arguments)]
async fn fetch_sampled_compare_rows(
    state: &AppState,
    connection_id: &str,
    database: &str,
    schema: &str,
    table_name: &str,
    columns: &[String],
    key_columns: &[String],
    database_type: DatabaseType,
    strategy: &SamplingStrategy,
    sample_size: usize,
    filter: &str,
) -> Result<Vec<Vec<Value>>, String> {
    if sample_size == 0 {
        return Ok(Vec::new());
    }

    if matches!(database_type, DatabaseType::Informix | DatabaseType::Gbase8s) {
        let branches = build_informix_sampling_branch_queries(
            database_type,
            schema,
            table_name,
            columns,
            key_columns,
            strategy,
            sample_size,
            filter,
        );
        let multi_branch = branches.len() > 1;
        let mut combined = Vec::new();
        for (branch_index, (branch_limit, branch_sql)) in branches.into_iter().enumerate() {
            let mut result = execute_sql_statement_with_options(
                state,
                connection_id,
                database,
                &branch_sql,
                Some(schema),
                None,
                QueryExecutionOptions {
                    result_key_columns: key_columns.to_vec(),
                    tolerate_encoding_errors: true,
                    ..compare_query_options(state, connection_id, Some(branch_limit)).await
                },
            )
            .await
            .map_err(|error| annotate_sql_syntax_error(error, &branch_sql))?;
            apply_query_encoding_error_sentinels(&mut result.rows, &result.messages, columns, combined.len());
            if multi_branch {
                let marker = Value::String(branch_index.to_string());
                for mut row in result.rows {
                    row.push(marker.clone());
                    combined.push(row);
                }
            } else {
                combined.extend(result.rows);
            }
        }
        return Ok(if multi_branch { dedupe_sampled_rows(combined) } else { combined });
    }

    let sql = build_filtered_sampling_select_sql(
        database_type,
        schema,
        table_name,
        columns,
        key_columns,
        strategy,
        sample_size,
        filter,
    );

    let mut result = execute_sql_statement_with_options(
        state,
        connection_id,
        database,
        &sql,
        Some(schema),
        None,
        QueryExecutionOptions {
            result_key_columns: key_columns.to_vec(),
            tolerate_encoding_errors: true,
            ..compare_query_options(state, connection_id, Some(sample_size)).await
        },
    )
    .await
    .map_err(|error| annotate_sql_syntax_error(error, &sql))?;
    apply_query_encoding_error_sentinels(&mut result.rows, &result.messages, columns, 0);

    if key_columns.is_empty() {
        Ok(result.rows)
    } else {
        Ok(sampled_rows_for(strategy, result.rows))
    }
}

fn compute_column_checksums(columns: &[String], rows: &[Vec<Value>], trim_strings: bool) -> HashMap<String, String> {
    let mut column_hashers: HashMap<String, Sha256> = columns.iter().map(|col| (col.clone(), Sha256::new())).collect();

    let column_indexes = column_index_map(columns);

    for row in rows {
        for (column_name, index) in &column_indexes {
            if let Some(hasher) = column_hashers.get_mut(*column_name) {
                let cell = row_value(row, *index);
                if extract_encoding_error_sentinel(cell).is_some() {
                    hasher.update(b"__DBX_ENCODING_ERROR__\n");
                } else {
                    let value_str = json_stringify(&compare_value_for_trim(cell, trim_strings));
                    hasher.update(value_str.as_bytes());
                    hasher.update(b"\n");
                }
            }
        }
    }

    column_hashers
        .into_iter()
        .map(|(name, hasher)| {
            let hash = format!("{:x}", hasher.finalize());
            (name, hash)
        })
        .collect()
}

fn compute_confidence(
    sampling_rate: f64,
    degradation_level: &DegradationLevel,
    row_count_match: bool,
    source_row_count: u64,
    target_row_count: u64,
) -> f64 {
    match degradation_level {
        DegradationLevel::Full => {
            if row_count_match {
                1.0
            } else {
                0.99
            }
        }
        DegradationLevel::Sample => {
            let count_ratio =
                source_row_count.min(target_row_count) as f64 / source_row_count.max(target_row_count).max(1) as f64;
            let base = if row_count_match { 0.95 } else { 0.85 };
            let adjusted = base * sampling_rate * count_ratio.sqrt();
            adjusted.clamp(0.5, 0.95)
        }
        DegradationLevel::SkipWithRisk => 0.0,
    }
}

pub async fn verify_data(state: &AppState, options: VerifyDataOptions) -> Result<VerifyDataResult, String> {
    let degradation_threshold = options.degradation_threshold.unwrap_or_default();
    let sampling_strategy = options.sampling_strategy.unwrap_or(SamplingStrategy::Hybrid);
    let enable_checksum = options.enable_checksum.unwrap_or(true);

    let from_tables_options = DataCompareFromTablesOptions {
        amount_tolerance_enabled: false,
        null_equals_empty: false,
        trim_strings: false,
        where_condition: None,
        source_connection_id: options.source_connection_id,
        source_database: options.source_database,
        source_schema: options.source_schema,
        source_table: options.source_table,
        target_connection_id: options.target_connection_id,
        target_database: options.target_database,
        target_schema: options.target_schema,
        target_table: options.target_table,
        columns: options.columns,
        key_columns: options.key_columns,
        ignored_columns: options.ignored_columns,
        key_exclusions: Vec::new(),
        source_columns: None,
        fetch_batch_size: options.fetch_batch_size,
        degradation_threshold: Some(degradation_threshold),
        compare_mode: None,
        sampling_strategy: Some(sampling_strategy),
        enable_checksum: Some(enable_checksum),
    };

    let preparation = prepare_data_compare_from_tables(state, from_tables_options).await?;

    let degradation_level = preparation
        .degradation_level
        .as_deref()
        .and_then(|s| DegradationLevel::try_from(s).ok())
        .unwrap_or(DegradationLevel::SkipWithRisk);
    let sampling_rate = preparation.sampling_rate.unwrap_or(1.0);
    let confidence_score = preparation.confidence_score.unwrap_or(0.0);
    let row_count_match = preparation.source_row_count == preparation.target_row_count;

    let checksums_match = match (&preparation.source_checksums, &preparation.target_checksums) {
        (Some(src), Some(tgt)) => Some(src == tgt),
        _ => None,
    };
    let verification_method = preparation.verification_method.clone().unwrap_or_else(|| "unknown".to_string());

    Ok(VerifyDataResult {
        preparation,
        degradation_level,
        sampling_rate,
        confidence_score,
        row_count_match,
        checksums_match,
        verification_method,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::connection::DatabaseType;
    use serde_json::json;

    fn data_compare_column(name: &str, data_type: &str) -> DataGridColumnInfo {
        DataGridColumnInfo {
            name: name.to_string(),
            data_type: data_type.to_string(),
            is_nullable: true,
            is_primary_key: false,
            column_default: None,
            extra: None,
            collation: None,
        }
    }

    fn data_compare_column_with_extra(name: &str, data_type: &str, extra: &str) -> DataGridColumnInfo {
        DataGridColumnInfo { extra: Some(extra.to_string()), ..data_compare_column(name, data_type) }
    }

    #[tokio::test]
    async fn compare_query_options_follows_connection_query_timeout() {
        // #13330: compare queries used to run on the 30-second default regardless of
        // the connection's configured query timeout, so large tables could never
        // finish. The compare options must carry the connection's setting, with an
        // explicit 0 meaning "no limit".
        let directory = tempfile::tempdir().unwrap();
        let storage = crate::persistence::test_storage::open(&directory.path().join("state.db")).await.unwrap();
        let state = AppState::new(storage);
        let config: crate::models::connection::ConnectionConfig = serde_json::from_value(json!({
            "id": "compare-timeout",
            "name": "compare timeout",
            "db_type": DatabaseType::Mysql,
            "host": "localhost",
            "port": 3306,
            "username": "root",
            "password": "",
            "query_timeout_secs": 0,
        }))
        .unwrap();
        state.configs.write().await.insert(config.id.clone(), config);

        let unlimited = compare_query_options(&state, "compare-timeout", Some(500)).await;
        assert_eq!(unlimited.timeout_secs, Some(0));

        state.configs.write().await.get_mut("compare-timeout").unwrap().query_timeout_secs = 120;
        let configured = compare_query_options(&state, "compare-timeout", Some(500)).await;
        assert_eq!(configured.timeout_secs, Some(120));

        // An unknown connection keeps the historical 30-second default instead of
        // silently dropping the timeout.
        let unknown = compare_query_options(&state, "missing", Some(500)).await;
        assert_eq!(unknown.timeout_secs, None);
    }

    #[test]
    fn amount_tolerance_uses_exact_decimal_cent_boundaries() {
        for (source, target, expected) in [
            ("100", "100.01", Some("0.01")),
            ("100", "100.009", Some("0.009")),
            ("100", "100.01000000000000000001", None),
            ("-0.005", "0.005", Some("0.01")),
            ("-100.01", "-100", Some("0.01")),
            ("100.001", "100.011", Some("0.01")),
            ("100", "100.011", None),
            ("99999999999999999999999999999999999999.99", "99999999999999999999999999999999999999.98", Some("0.01")),
            ("1e-3", "1.1e-2", Some("0.01")),
        ] {
            assert_eq!(
                numeric_difference_within_cent(&json!(source), &json!(target)).as_deref(),
                expected,
                "{source} vs {target}"
            );
        }
        for value in [Value::Null, json!(""), json!(true), json!("abc"), json!("NaN"), json!("Infinity")] {
            assert!(numeric_difference_within_cent(&value, &json!(0)).is_none());
        }
    }

    #[test]
    fn amount_tolerance_is_opt_in_and_never_changes_key_matching() {
        let options = |enabled| CompareDataRowsOptions {
            ignored_columns: Vec::new(),
            columns: vec!["id".into(), "amount".into()],
            key_columns: vec!["id".into()],
            numeric_tolerance_columns: if enabled { vec!["id".into(), "amount".into()] } else { vec![] },
            null_equals_empty: false,
            trim_strings: false,
            source_rows: vec![vec![json!(1), json!("100")]],
            target_rows: vec![vec![json!(1), json!("100.01")]],
        };
        let exact = compare_data_rows(options(false)).unwrap();
        assert_eq!(exact.modified.len(), 1);
        assert!(exact.tolerance_matches.is_empty());
        let matched = compare_data_rows(options(true)).unwrap();
        assert!(matched.modified.is_empty());
        assert_eq!(matched.tolerance_matches.len(), 1);
        assert_eq!(matched.tolerance_matches[0].changes[0].absolute_difference, "0.01");
        let mut keys_differ = options(true);
        keys_differ.target_rows[0][0] = json!(1.01);
        let unmatched = compare_data_rows(keys_differ).unwrap();
        assert_eq!((unmatched.added.len(), unmatched.removed.len()), (1, 1));
        assert!(unmatched.tolerance_matches.is_empty());
    }

    #[test]
    fn amount_tolerance_audits_mixed_rows_without_updating_tolerated_fields() {
        let preparation = prepare_data_compare_where(
            DataComparePreparationOptions {
                ignored_columns: Vec::new(),
                table_name: "orders".into(),
                schema: None,
                columns: vec!["id".into(), "amount".into(), "note".into()],
                key_columns: vec!["id".into()],
                column_info: vec![],
                database_type: Some(DatabaseType::Sqlite),
                source_rows: vec![vec![json!(1), json!("100"), json!("new")]],
                target_rows: vec![vec![json!(1), json!("100.01"), json!("old")]],
            },
            "",
            vec!["amount".into()],
            false,
            false,
        )
        .unwrap();
        assert_eq!(preparation.result.modified[0].changes.len(), 1);
        assert_eq!(preparation.result.modified[0].changes[0].column, "note");
        assert_eq!(preparation.result.tolerance_matches[0].key_values["id"], json!(1));
        assert_eq!(preparation.result.tolerance_matches[0].changes[0].source, json!("100"));
        assert_eq!(preparation.result.tolerance_matches[0].changes[0].target, json!("100.01"));
        assert!(preparation.sync_sql.contains("\"note\" ="));
        assert!(!preparation.sync_sql.contains("\"amount\" ="));
    }

    #[test]
    fn amount_tolerance_does_not_relax_text_null_or_missing_rows() {
        let result = compare_data_rows(CompareDataRowsOptions {
            ignored_columns: Vec::new(),
            columns: vec!["id".into(), "amount".into(), "text".into()],
            key_columns: vec!["id".into()],
            numeric_tolerance_columns: vec!["amount".into()],
            null_equals_empty: false,
            trim_strings: false,
            source_rows: vec![vec![json!(1), Value::Null, json!("100")], vec![json!(2), json!(1), json!("a")]],
            target_rows: vec![vec![json!(1), json!(0), json!("100.01")], vec![json!(3), json!(1), json!("a")]],
        })
        .unwrap();
        assert_eq!((result.added.len(), result.removed.len(), result.modified.len()), (1, 1, 1));
        assert_eq!(result.modified[0].changes.len(), 2);
        assert!(result.tolerance_matches.is_empty());
    }

    #[test]
    fn amount_tolerance_does_not_overwrite_matched_amounts_in_batched_updates() {
        let preparation = prepare_data_compare_where(
            DataComparePreparationOptions {
                ignored_columns: Vec::new(),
                table_name: "orders".into(),
                schema: None,
                columns: vec!["id".into(), "amount".into(), "note".into()],
                key_columns: vec!["id".into()],
                column_info: vec![],
                database_type: Some(DatabaseType::Sqlite),
                source_rows: vec![
                    vec![json!(1), json!("100"), json!("new")],
                    vec![json!(2), json!("200"), json!("same")],
                ],
                target_rows: vec![
                    vec![json!(1), json!("100.01"), json!("old")],
                    vec![json!(2), json!("200.02"), json!("same")],
                ],
            },
            "",
            vec!["amount".into()],
            false,
            false,
        )
        .unwrap();
        assert_eq!(preparation.result.modified.len(), 2);
        assert_eq!(preparation.result.tolerance_matches.len(), 1);
        assert!(!preparation.sync_sql.contains("100"));
        assert!(preparation.sync_sql.contains("200"));
        assert!(preparation.sync_sql.contains("CASE"));
    }

    #[test]
    fn nullable_sync_keys_use_is_null_predicate() {
        let keys = HashMap::from([("nullable_id".to_string(), Value::Null)]);
        assert_eq!(where_by_key(&keys, &["nullable_id".to_string()], None, &[]), "\"nullable_id\" IS NULL");
    }

    #[test]
    fn null_empty_equivalence_is_opt_in_and_does_not_trim_spaces_or_match_keys() {
        let options = |enabled| CompareDataRowsOptions {
            ignored_columns: Vec::new(),
            null_equals_empty: enabled,
            trim_strings: false,
            numeric_tolerance_columns: Vec::new(),
            columns: vec!["id".into(), "text".into()],
            key_columns: vec!["id".into()],
            source_rows: vec![vec![json!(1), Value::Null]],
            target_rows: vec![vec![json!(1), json!("")]],
        };
        assert_eq!(compare_data_rows(options(false)).unwrap().modified.len(), 1);
        let matched = compare_data_rows(options(true)).unwrap();
        assert!(matched.modified.is_empty());
        assert_eq!(matched.null_empty_matches[0].changes[0].source, Value::Null);
        assert_eq!(matched.null_empty_matches[0].changes[0].target, json!(""));
        let mut spaces = options(true);
        spaces.target_rows[0][1] = json!(" ");
        assert_eq!(compare_data_rows(spaces).unwrap().modified.len(), 1);
        let mut keys = options(true);
        keys.source_rows[0][0] = Value::Null;
        keys.target_rows[0][0] = json!("");
        let unmatched = compare_data_rows(keys).unwrap();
        assert_eq!((unmatched.added.len(), unmatched.removed.len()), (1, 1));
        assert!(unmatched.null_empty_matches.is_empty());
    }

    #[test]
    fn null_empty_and_amount_rules_keep_real_changes_and_sync_only_those_fields() {
        let preparation = prepare_data_compare_where(
            DataComparePreparationOptions {
                ignored_columns: Vec::new(),
                table_name: "orders".into(),
                schema: None,
                database_type: Some(DatabaseType::Sqlite),
                column_info: vec![],
                columns: vec!["id".into(), "text".into(), "amount".into(), "note".into()],
                key_columns: vec!["id".into()],
                source_rows: vec![vec![json!(1), Value::Null, json!("100"), json!("new")]],
                target_rows: vec![vec![json!(1), json!(""), json!("100.01"), json!("old")]],
            },
            "",
            vec!["amount".into()],
            true,
            false,
        )
        .unwrap();
        assert_eq!(preparation.result.null_empty_matches.len(), 1);
        assert_eq!(preparation.result.tolerance_matches.len(), 1);
        assert_eq!(preparation.result.modified[0].changes.len(), 1);
        assert_eq!(preparation.result.modified[0].changes[0].column, "note");
        assert!(preparation.sync_sql.contains("\"note\" ="));
        assert!(!preparation.sync_sql.contains("\"text\" ="));
        assert!(!preparation.sync_sql.contains("\"amount\" ="));
    }

    #[test]
    fn trim_strings_matches_keys_and_values_while_preserving_original_sync_sql() {
        let preparation = prepare_data_compare_where(
            DataComparePreparationOptions {
                ignored_columns: Vec::new(),
                table_name: "accounts".into(),
                schema: None,
                database_type: Some(DatabaseType::Sqlite),
                column_info: vec![],
                columns: vec!["id".into(), "name".into(), "note".into()],
                key_columns: vec!["id".into()],
                source_rows: vec![
                    vec![json!("A01   "), json!("  Alice  "), json!("  same\t")],
                    vec![json!("A02   "), json!("  Bob "), json!("  updated  ")],
                    vec![json!("A03  "), json!("  New  "), json!("raw")],
                ],
                target_rows: vec![
                    vec![json!("A01"), json!("Alice"), json!("same")],
                    vec![json!("A02"), json!("Bob"), json!("old")],
                ],
            },
            "",
            Vec::new(),
            false,
            true,
        )
        .unwrap();

        assert_eq!(preparation.result.added.len(), 1);
        assert_eq!(preparation.result.added[0].values["id"], json!("A03  "));
        assert_eq!(preparation.result.added[0].values["name"], json!("  New  "));
        assert!(preparation.result.removed.is_empty());
        assert_eq!(preparation.result.modified.len(), 1);
        assert_eq!(preparation.result.modified[0].key_values["id"], json!("A02"));
        assert_eq!(preparation.result.modified[0].changes.len(), 1);
        assert_eq!(preparation.result.modified[0].changes[0].column, "note");
        assert_eq!(preparation.result.modified[0].changes[0].source, json!("  updated  "));
        assert_eq!(preparation.result.modified[0].changes[0].target, json!("old"));
        // Sync SQL preserves original source values in INSERT/UPDATE SET and matches target's raw key in WHERE.
        assert!(preparation.sync_sql.contains("'A03  '"));
        assert!(preparation.sync_sql.contains("'  New  '"));
        assert!(preparation.sync_sql.contains("'  updated  '"));
        assert!(preparation.sync_sql.contains("\"id\" = 'A02'"));
    }

    #[test]
    fn trim_strings_combines_with_null_equals_empty_and_rejects_trimmed_duplicate_keys() {
        let matched = compare_data_rows(CompareDataRowsOptions {
            ignored_columns: Vec::new(),
            null_equals_empty: true,
            trim_strings: true,
            numeric_tolerance_columns: Vec::new(),
            columns: vec!["id".into(), "note".into()],
            key_columns: vec!["id".into()],
            source_rows: vec![vec![json!(" 1 "), json!("   ")]],
            target_rows: vec![vec![json!("1"), Value::Null]],
        })
        .unwrap();
        assert!(matched.added.is_empty());
        assert!(matched.removed.is_empty());
        assert!(matched.modified.is_empty());
        assert_eq!(matched.null_empty_matches.len(), 1);
        assert_eq!(matched.null_empty_matches[0].changes[0].source, json!("   "));
        assert_eq!(matched.null_empty_matches[0].changes[0].target, Value::Null);

        let dup = compare_data_rows(CompareDataRowsOptions {
            ignored_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: true,
            numeric_tolerance_columns: Vec::new(),
            columns: vec!["id".into(), "note".into()],
            key_columns: vec!["id".into()],
            source_rows: vec![vec![json!("A"), json!("1")], vec![json!(" A "), json!("2")]],
            target_rows: vec![],
        });
        assert!(dup.is_err());

        let cols = vec!["id".to_string(), "name".to_string()];
        let left = compute_column_checksums(&cols, &[vec![json!(" 1 "), json!(" Alice ")]], true);
        let right = compute_column_checksums(&cols, &[vec![json!("1"), json!("Alice")]], true);
        assert_eq!(left, right);
        let untrimmed_left = compute_column_checksums(&cols, &[vec![json!(" 1 "), json!(" Alice ")]], false);
        assert_ne!(untrimmed_left, right);
    }

    #[test]
    fn trim_strings_option_defaults_false_in_deserialized_requests() {
        let base = json!({
            "sourceConnectionId": "src",
            "sourceDatabase": "db",
            "sourceSchema": "s",
            "sourceTable": "t",
            "targetConnectionId": "tgt",
            "targetDatabase": "db",
            "targetSchema": "s",
            "targetTable": "t",
            "columns": ["id"],
            "keyColumns": ["id"]
        });
        let legacy: DataCompareFromTablesOptions = serde_json::from_value(base.clone()).unwrap();
        assert!(!legacy.trim_strings);
        let mut with_trim = base;
        with_trim["trimStrings"] = json!(true);
        let enabled: DataCompareFromTablesOptions = serde_json::from_value(with_trim).unwrap();
        assert!(enabled.trim_strings);
    }

    #[test]
    fn encoding_error_on_non_key_cell_continues_comparing_other_columns_and_rows_without_polluting_sync_sql() {
        let columns = vec!["id".to_string(), "addr".to_string(), "note".to_string()];
        let mut source_rows =
            vec![vec![json!(1), Value::Null, json!("new-note")], vec![json!(2), json!("ok-addr"), json!("same")]];
        let messages = vec![crate::types::QueryMessage {
            severity: "WARNING".to_string(),
            message: "SQLCODE=-4220: CharConversionException".to_string(),
            code: Some(ENCODING_ERROR_MESSAGE_CODE.to_string()),
            detail: Some(
                json!({
                    "rowIndex": 0,
                    "columnIndex": 1,
                    "columnName": "addr",
                    "jdbcType": 12,
                    "isKeyColumn": false,
                    "keyValues": { "id": 1 },
                    "keysComplete": true
                })
                .to_string(),
            ),
            hint: None,
        }];
        assert_eq!(apply_query_encoding_error_sentinels(&mut source_rows, &messages, &columns, 0), 1);

        let preparation = prepare_data_compare_where(
            DataComparePreparationOptions {
                ignored_columns: Vec::new(),
                table_name: "users".into(),
                schema: None,
                database_type: Some(DatabaseType::Sqlite),
                column_info: vec![],
                columns,
                key_columns: vec!["id".into()],
                source_rows,
                target_rows: vec![
                    vec![json!(1), json!("target-addr"), json!("old-note")],
                    vec![json!(2), json!("ok-addr"), json!("same")],
                ],
            },
            "",
            Vec::new(),
            true,
            false,
        )
        .unwrap();

        assert_eq!(preparation.result.encoding_error_count, 1);
        assert_eq!(preparation.result.encoding_errors.len(), 1);
        let err = &preparation.result.encoding_errors[0];
        assert_eq!(err.side, "source");
        assert_eq!(err.column, "addr");
        assert!(!err.is_key_column);
        assert_eq!(err.key_values["id"], json!(1));
        assert_eq!(err.other_side_value, Some(json!("target-addr")));

        // Row 1's other column (`note`) is still compared and synced; broken `addr` is NOT in modified or sync SQL.
        assert_eq!(preparation.result.modified.len(), 1);
        assert_eq!(preparation.result.modified[0].changes.len(), 1);
        assert_eq!(preparation.result.modified[0].changes[0].column, "note");
        assert!(preparation.sync_sql.contains("\"note\" = 'new-note'"));
        assert!(!preparation.sync_sql.contains("\"addr\" ="));
        // Clean row 2 matched without error.
        assert!(preparation.result.added.is_empty());
        assert!(preparation.result.removed.is_empty());
    }

    #[test]
    fn encoding_error_on_key_column_skips_only_that_row_and_continues_comparing_remaining_rows() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let mut source_rows = vec![
            vec![Value::Null, json!("corrupted-key-row")],
            vec![json!("K2"), json!("Alice-new")],
            vec![json!("K3"), json!("Only-in-source")],
        ];
        let messages = vec![crate::types::QueryMessage {
            severity: "WARNING".to_string(),
            message: "SQLCODE=-4220".to_string(),
            code: Some(ENCODING_ERROR_MESSAGE_CODE.to_string()),
            detail: Some(
                json!({
                    "rowIndex": 0,
                    "columnIndex": 0,
                    "columnName": "id",
                    "jdbcType": 1,
                    "isKeyColumn": true,
                    "keyValues": {},
                    "keysComplete": false
                })
                .to_string(),
            ),
            hint: None,
        }];
        apply_query_encoding_error_sentinels(&mut source_rows, &messages, &columns, 0);

        let diff = compare_data_rows(CompareDataRowsOptions {
            null_equals_empty: false,
            trim_strings: false,
            numeric_tolerance_columns: Vec::new(),
            ignored_columns: Vec::new(),
            columns,
            key_columns: vec!["id".into()],
            source_rows,
            target_rows: vec![vec![json!("K2"), json!("Alice-old")]],
        })
        .unwrap();

        assert_eq!(diff.encoding_error_count, 1);
        assert!(diff.encoding_errors[0].is_key_column);
        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].key_values["id"], json!("K2"));
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].key_values["id"], json!("K3"));
        assert!(diff.removed.is_empty());
    }

    #[test]
    fn replacement_char_cells_keep_decoded_text_in_diff_flag_encoding_errors_and_never_write_to_sync_sql() {
        let columns = vec!["id".to_string(), "addr".to_string(), "note".to_string()];
        let preparation = prepare_data_compare_where(
            DataComparePreparationOptions {
                ignored_columns: Vec::new(),
                table_name: "users".into(),
                schema: None,
                database_type: Some(DatabaseType::Sqlite),
                column_info: vec![],
                columns: columns.clone(),
                key_columns: vec!["id".into()],
                source_rows: vec![
                    vec![json!(1), json!("张三\u{FFFD}李四"), json!("new-note-1")],
                    vec![json!(2), json!("王五\u{FFFD}赵六"), json!("new-note-2")],
                    vec![json!(3), json!("只改乱码\u{FFFD}列"), json!("same-note")],
                    vec![json!(4), json!("两边乱码\u{FFFD}一致"), json!("same-note")],
                    vec![json!(5), json!("新增乱码\u{FFFD}行"), json!("added-note")],
                ],
                target_rows: vec![
                    vec![json!(1), json!("张三李四"), json!("old-note-1")],
                    vec![json!(2), json!("王五赵六"), json!("old-note-2")],
                    vec![json!(3), json!("正常值"), json!("same-note")],
                    vec![json!(4), json!("两边乱码\u{FFFD}一致"), json!("same-note")],
                ],
            },
            "",
            Vec::new(),
            false,
            false,
        )
        .unwrap();

        // Rows 1, 2, 3 source addr (3) + Row 4 source & target addr (2) + Row 5 added source addr (1) = 6
        assert_eq!(preparation.result.encoding_error_count, 6);
        assert!(preparation
            .result
            .encoding_errors
            .iter()
            .any(|err| err.side == "source" && err.key_values["id"] == json!(4) && err.column == "addr"));
        assert!(preparation
            .result
            .encoding_errors
            .iter()
            .any(|err| err.side == "target" && err.key_values["id"] == json!(4) && err.column == "addr"));

        // Full decoded text with replacement character is preserved in modified & added for visual inspection.
        let row1 = preparation.result.modified.iter().find(|r| r.key_values["id"] == json!(1)).unwrap();
        let addr_change = row1.changes.iter().find(|c| c.column == "addr").unwrap();
        assert_eq!(addr_change.source, json!("张三\u{FFFD}李四"));
        assert_eq!(addr_change.target, json!("张三李四"));
        assert_eq!(preparation.result.added.len(), 1);
        assert_eq!(preparation.result.added[0].values["addr"], json!("新增乱码\u{FFFD}行"));

        // Sync SQL updates clean `note` on rows 1 & 2, never writes `addr` with U+FFFD, never inserts row 5.
        assert!(preparation.sync_sql.contains("new-note-1"));
        assert!(preparation.sync_sql.contains("new-note-2"));
        assert!(!preparation.sync_sql.contains('\u{FFFD}'));
        assert!(!preparation.sync_sql.contains("\"addr\""));
        assert!(!preparation.sync_sql.contains("INSERT INTO"));
        assert!(!preparation.sync_sql.contains("id\" = 3"));
    }

    #[test]
    fn missing_target_diff_records_encoding_errors_for_replacement_chars() {
        let columns = vec!["id".to_string(), "addr".to_string()];
        let diff = missing_target_diff(
            &columns,
            &["id".to_string()],
            vec![vec![json!(1), json!("北京\u{FFFD}上海")], vec![json!(2), json!("正常文本")]],
        );
        assert_eq!(diff.added.len(), 2);
        assert_eq!(diff.added[0].values["addr"], json!("北京\u{FFFD}上海"));
        assert_eq!(diff.encoding_error_count, 1);
        assert_eq!(diff.encoding_errors[0].column, "addr");
        assert_eq!(diff.encoding_errors[0].side, "source");
    }

    #[test]
    fn tolerate_encoding_errors_flag_is_forwarded_in_agent_query_params_only_when_enabled() {
        let enabled = crate::query::agent_execute_query_params(
            "SELECT * FROM T",
            None,
            None,
            QueryExecutionOptions { tolerate_encoding_errors: true, ..Default::default() },
        );
        assert_eq!(enabled["tolerateEncodingErrors"], json!(true));
        let default =
            crate::query::agent_execute_query_params("SELECT * FROM T", None, None, QueryExecutionOptions::default());
        assert!(default.get("tolerateEncodingErrors").is_none());
    }

    #[test]
    fn comparison_keys_are_forwarded_only_when_requested_in_agent_query_params() {
        let params = crate::query::agent_execute_query_params(
            "SELECT * FROM T",
            None,
            None,
            QueryExecutionOptions {
                result_key_columns: vec!["TRN_DATE".into(), "JRNL_NO".into()],
                ..Default::default()
            },
        );
        assert_eq!(params["resultKeyColumns"], json!(["TRN_DATE", "JRNL_NO"]));
        let ordinary =
            crate::query::agent_execute_query_params("SELECT 1", None, None, QueryExecutionOptions::default());
        assert!(ordinary.get("resultKeyColumns").is_none());
    }

    fn key_exclusion(
        column: &str,
        exclude_null: bool,
        exclude_empty_string: bool,
        values: &[&str],
    ) -> DataCompareKeyExclusion {
        DataCompareKeyExclusion {
            column: column.to_string(),
            exclude_null,
            exclude_empty_string,
            values: values.iter().map(|value| value.to_string()).collect(),
        }
    }

    #[test]
    fn key_exclusions_keep_null_distinct_from_empty_and_literal_null() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t (id TEXT); INSERT INTO t VALUES (NULL), (''), ('0'), ('NULL'), ('  '), ('O''Brien'), ('safe');").unwrap();
        let keys = vec!["id".to_string()];
        let info = vec![data_compare_column("id", "VARCHAR(100)")];
        let read = |rule| {
            let filter = build_key_exclusion_filter(DatabaseType::Sqlite, &keys, &keys, &info, &[rule]).unwrap();
            db.prepare(&format!("SELECT id FROM t WHERE {filter} ORDER BY rowid"))
                .unwrap()
                .query_map([], |row| row.get::<_, Option<String>>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            read(key_exclusion("ID", false, false, &["0", "O'Brien"])),
            vec![None, Some("".into()), Some("NULL".into()), Some("  ".into()), Some("safe".into())]
        );
        assert_eq!(
            read(key_exclusion("id", true, true, &["0", "NULL", "O'Brien"])),
            vec![Some("  ".into()), Some("safe".into())]
        );
        assert_eq!(read(key_exclusion("id", false, true, &[])).first(), Some(&None));
    }

    #[test]
    fn key_exclusions_filter_before_paging_sampling_duplicates_and_sync() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE src (id TEXT, value TEXT); CREATE TABLE tgt (id TEXT, value TEXT);
            INSERT INTO src VALUES (NULL,'a'), (NULL,'b'), ('','a'), ('','b'), ('0','a'), ('0','b'), ('1','same'), ('2','new'), ('3','source-only');
            INSERT INTO tgt VALUES (NULL,'c'), (NULL,'d'), ('','c'), ('','d'), ('0','c'), ('0','d'), ('1','same'), ('2','old'), ('4','target-only');").unwrap();
        let columns = vec!["id".to_string(), "value".to_string()];
        let keys = vec!["id".to_string()];
        let info = vec![data_compare_column("id", "TEXT")];
        let filter = build_key_exclusion_filter(
            DatabaseType::Sqlite,
            &keys,
            &keys,
            &info,
            &[key_exclusion("id", true, true, &["0"])],
        )
        .unwrap();
        let read = |sql: &str| {
            db.prepare(sql)
                .unwrap()
                .query_map([], |row| {
                    Ok(vec![
                        row.get::<_, Option<String>>(0)?.map_or(Value::Null, Value::String),
                        json!(row.get::<_, String>(1)?),
                    ])
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        let read_table = |table| {
            let sql = build_filtered_compare_count_sql(DatabaseType::Sqlite, "main", table, &filter);
            assert_eq!(db.query_row(&sql, [], |row| row.get::<_, i64>(0)).unwrap(), 3);
            (0..3)
                .flat_map(|offset| {
                    read(&build_filtered_data_compare_select_sql(
                        DatabaseType::Sqlite,
                        "main",
                        table,
                        &columns,
                        &keys,
                        1,
                        offset,
                        &filter,
                    ))
                })
                .collect::<Vec<_>>()
        };
        let source_rows = read_table("src");
        let target_rows = read_table("tgt");
        for strategy in [SamplingStrategy::Random, SamplingStrategy::ExtremeValues, SamplingStrategy::Hybrid] {
            let sql = build_filtered_sampling_select_sql(
                DatabaseType::Sqlite,
                "main",
                "src",
                &columns,
                &keys,
                &strategy,
                3,
                &filter,
            );
            for row in read(&sql) {
                assert!([json!("1"), json!("2"), json!("3")].contains(&row[0]));
            }
        }
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "tgt".to_string(),
            schema: Some("main".to_string()),
            columns: columns.clone(),
            key_columns: keys.clone(),
            column_info: Vec::new(),
            source_rows,
            target_rows,
            database_type: Some(DatabaseType::Sqlite),
        })
        .unwrap();
        assert_eq!(preparation.result.added.len(), 1);
        assert_eq!(preparation.result.removed.len(), 1);
        assert_eq!(preparation.result.modified.len(), 1);
        assert!(!preparation.sync_sql.contains("'0'"));
        assert!(preparation.sync_sql.contains("'2'"));
        let unfiltered = read("SELECT id, value FROM src");
        assert!(compare_data_rows(CompareDataRowsOptions {
            ignored_columns: Vec::new(),
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            columns,
            key_columns: keys,
            source_rows: unfiltered,
            target_rows: Vec::new()
        })
        .is_err());
        db.execute("INSERT INTO src VALUES ('2', 'still-duplicate')", []).unwrap();
        let remaining = read(&format!("SELECT id, value FROM src WHERE {filter}"));
        assert!(compare_data_rows(CompareDataRowsOptions {
            ignored_columns: Vec::new(),
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            columns: vec!["id".into(), "value".into()],
            key_columns: vec!["id".into()],
            source_rows: remaining,
            target_rows: Vec::new(),
        })
        .is_err());
    }

    #[test]
    fn key_exclusions_validate_types_keys_and_composite_any_match_semantics() {
        let keys = vec!["tenant".to_string(), "id".to_string()];
        let info = vec![data_compare_column("TENANT", "VARCHAR(100)"), data_compare_column("ID", "DECIMAL(31,0)")];
        let physical = vec!["TENANT".to_string(), "ID".to_string()];
        let rules = vec![
            key_exclusion("tenant", true, true, &["O'Brien"]),
            key_exclusion("ID", false, false, &["0", "9007199254740993123456789"]),
        ];
        let filter = build_key_exclusion_filter(DatabaseType::Db2, &keys, &physical, &info, &rules).unwrap();
        assert!(filter.contains("\"TENANT\" IS NOT NULL"));
        assert!(filter.contains("'O''Brien'"));
        assert!(filter.contains("\"ID\" IS NULL OR \"ID\" NOT IN (0, 9007199254740993123456789)"));
        assert!(filter.contains(") AND ("));
        assert!(build_key_exclusion_filter(
            DatabaseType::Db2,
            &keys,
            &physical,
            &info,
            &[key_exclusion("value", true, false, &[])]
        )
        .unwrap_err()
        .contains("selected match column"));
        assert!(build_key_exclusion_filter(
            DatabaseType::Mysql,
            &keys,
            &physical,
            &info,
            &[key_exclusion("id", false, false, &["bad-number"])]
        )
        .unwrap_err()
        .contains("Invalid numeric"));
        assert!(build_key_exclusion_filter(
            DatabaseType::Mysql,
            &keys,
            &physical,
            &info,
            &[key_exclusion("id", false, true, &[])]
        )
        .is_err());
        assert!(build_key_exclusion_filter(
            DatabaseType::Mysql,
            &keys,
            &physical,
            &info,
            &[key_exclusion("id", false, false, &[".5", "+1", "-1"])]
        )
        .is_ok());
    }

    #[test]
    fn key_exclusions_reach_db2_tidb_count_all_pages_and_sample_branches() {
        for (db, column) in [(DatabaseType::Db2, "ID"), (DatabaseType::Mysql, "id")] {
            let keys = vec![column.to_string()];
            let filter = build_key_exclusion_filter(
                db,
                &["id".to_string()],
                &keys,
                &[data_compare_column(column, "VARCHAR(50)")],
                &[key_exclusion("id", true, true, &["0"])],
            )
            .unwrap();
            assert!(build_filtered_compare_count_sql(db, "APP", "USERS", &filter).contains(&format!("WHERE {filter}")));
            for offset in [0, 1000, 2000] {
                let sql =
                    build_filtered_data_compare_select_sql(db, "APP", "USERS", &keys, &keys, 1000, offset, &filter);
                assert!(sql.contains(&filter), "{sql}");
            }
            for strategy in [SamplingStrategy::Random, SamplingStrategy::ExtremeValues, SamplingStrategy::Hybrid] {
                let sql = build_filtered_sampling_select_sql(db, "APP", "USERS", &keys, &keys, &strategy, 100, &filter);
                let branches = if matches!(strategy, SamplingStrategy::Hybrid) {
                    3
                } else if matches!(strategy, SamplingStrategy::ExtremeValues) {
                    2
                } else {
                    1
                };
                assert_eq!(sql.matches(&filter).count(), branches, "{sql}");
            }
        }
    }

    #[test]
    fn filtered_samples_do_not_apply_tablesample_to_a_derived_relation() {
        for db in [DatabaseType::Postgres, DatabaseType::SqlServer] {
            let columns = vec!["id".to_string()];
            for strategy in [SamplingStrategy::Random, SamplingStrategy::Hybrid] {
                let sql = build_filtered_sampling_select_sql(
                    db,
                    "app",
                    "users",
                    &columns,
                    &columns,
                    &strategy,
                    100,
                    "id IS NOT NULL",
                );
                assert!(!sql.contains("TABLESAMPLE"));
                assert!(sql.contains("WHERE id IS NOT NULL"));
            }
        }
        let keys = vec!["id".to_string()];
        let filter = build_key_exclusion_filter(
            DatabaseType::Oracle,
            &keys,
            &keys,
            &[data_compare_column("id", "VARCHAR2(100)")],
            &[key_exclusion("id", false, true, &[])],
        )
        .unwrap();
        assert_eq!(filter, "(\"id\" IS NOT NULL)");
    }

    #[test]
    fn ignored_columns_are_excluded_before_db2_or_tidb_selects_and_sync_sql() {
        let columns = vec!["id".to_string(), "id_iss_org".to_string(), "name".to_string()];
        let source_columns = vec!["ID".to_string(), "ID_ISS_ORG".to_string(), "NAME".to_string()];
        let keys = vec!["id".to_string()];
        let selected =
            select_compare_columns(&columns, Some(&source_columns), &keys, &[" ID_ISS_ORG ".to_string()]).unwrap();
        let (target, source): (Vec<_>, Vec<_>) = selected.into_iter().unzip();
        assert_eq!(target, vec!["id", "name"]);
        assert_eq!(source, vec!["ID", "NAME"]);
        let db2_sql =
            build_data_compare_select_sql(DatabaseType::Db2, "APP", "USERS", &source, &["ID".to_string()], 1000, 0);
        let tidb_sql = build_data_compare_select_sql(DatabaseType::Mysql, "app", "users", &target, &keys, 1000, 0);
        assert!(db2_sql.starts_with("SELECT \"ID\", \"NAME\" FROM"), "{db2_sql}");
        assert!(!db2_sql.contains("SELECT *"), "{db2_sql}");
        assert!(!db2_sql.contains("ID_ISS_ORG"));
        assert!(!tidb_sql.contains("id_iss_org"));

        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "users".to_string(),
            schema: None,
            columns: target,
            key_columns: keys,
            column_info: Vec::new(),
            source_rows: vec![vec![json!(1), json!("source")]],
            target_rows: vec![vec![json!(1), json!("target")]],
            database_type: Some(DatabaseType::Mysql),
        })
        .unwrap();
        assert_eq!(preparation.result.modified.len(), 1);
        assert_eq!(preparation.result.modified[0].changes[0].column, "name");
        assert!(!preparation.sync_sql.to_lowercase().contains("id_iss_org"));
        assert!(preparation.sync_sql.contains("UPDATE"));

        let unfiltered = select_compare_columns(&columns, Some(&source_columns), &["id".to_string()], &[]).unwrap();
        assert_eq!(unfiltered.len(), 3);
    }

    #[test]
    fn ignored_columns_cannot_remove_match_keys_from_either_side() {
        let columns = vec!["id".to_string(), "name".to_string()];
        assert!(select_compare_columns(&columns, None, &["id".to_string()], &["ID".to_string()])
            .unwrap_err()
            .contains("cannot be ignored"));
        let sources = vec!["SOURCE_ID".to_string(), "NAME".to_string()];
        assert!(
            select_compare_columns(&columns, Some(&sources), &["id".to_string()], &["source_id".to_string()]).is_err()
        );
    }

    #[test]
    fn numeric_values_normalize_across_string_and_number_encodings() {
        assert_eq!(normalize_numeric_compare_value(&json!(1)), Some("1".to_string()));
        assert_eq!(normalize_numeric_compare_value(&json!("001.000")), Some("1".to_string()));
        assert_eq!(normalize_numeric_compare_value(&json!("1.23e2")), Some("123".to_string()));
        assert_eq!(normalize_numeric_compare_value(&json!("12.30E-1")), Some("1.23".to_string()));
        assert_eq!(normalize_numeric_compare_value(&json!("-0.00")), Some("0".to_string()));
        assert_eq!(normalize_numeric_compare_value(&Value::Null), None);

        let columns = vec!["id".to_string(), "amount".to_string()];
        let numeric_columns = HashSet::from(["id"]);
        let source_rows =
            normalize_numeric_compare_rows(&columns, vec![vec![json!("001"), json!("5.00")]], &numeric_columns);
        let target_rows = normalize_numeric_compare_rows(&columns, vec![vec![json!(1), json!(5.0)]], &numeric_columns);
        let indexes = column_index_map(&columns);
        let (source_rows, target_rows) = pair_sample_rows_by_key(source_rows, target_rows, 1, 1, |row| {
            key_for_row(row, &["id".to_string()], &indexes, false)
        });
        assert_eq!(source_rows.len(), 1);
        assert_eq!(target_rows.len(), 1);
    }

    #[test]
    fn null_values_compare_equal_only_when_both_sides_are_null() {
        let diff = compare_data_rows(CompareDataRowsOptions {
            ignored_columns: Vec::new(),
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            columns: vec!["id".to_string(), "value".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: vec![vec![json!(1), Value::Null], vec![json!(2), json!("source")]],
            target_rows: vec![vec![json!(1), Value::Null], vec![json!(2), Value::Null]],
        })
        .expect("NULL values are valid compare cells");

        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].key_values.get("id"), Some(&json!(2)));
        assert_eq!(diff.modified[0].changes[0].source, json!("source"));
        assert_eq!(diff.modified[0].changes[0].target, Value::Null);
    }

    #[test]
    fn binary_compare_types_cover_db2_and_tidb_families() {
        for data_type in ["BLOB(1M)", "VARBINARY(20)", "CHARACTER FOR BIT DATA", "BIT(4)", "LONGBLOB"] {
            assert!(is_binary_compare_type(Some(data_type)), "{data_type}");
        }
        assert!(!is_binary_compare_type(Some("VARCHAR(20)")));
    }

    #[test]
    fn compares_rows_by_primary_key_and_reports_added_removed_and_modified_rows() {
        let diff = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string(), "active".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: vec![
                vec![json!(1), json!("Ada"), json!(true)],
                vec![json!(2), json!("Bob"), json!(false)],
                vec![json!(4), json!("Dora"), json!(true)],
            ],
            target_rows: vec![
                vec![json!(1), json!("Ada"), json!(true)],
                vec![json!(2), json!("Bobby"), json!(false)],
                vec![json!(3), json!("Cara"), json!(true)],
            ],
        })
        .expect("data comparison should succeed");

        assert_eq!(
            diff.added.iter().map(|row| row.key_values.get("id").cloned()).collect::<Vec<_>>(),
            vec![Some(json!(4))]
        );
        assert_eq!(
            diff.removed.iter().map(|row| row.key_values.get("id").cloned()).collect::<Vec<_>>(),
            vec![Some(json!(3))]
        );
        assert_eq!(diff.modified[0].changes[0].column, "name");
        assert_eq!(diff.modified[0].changes[0].source, json!("Bob"));
        assert_eq!(diff.modified[0].changes[0].target, json!("Bobby"));
    }

    #[test]
    fn ignored_columns_do_not_mark_rows_modified_and_are_counted_separately() {
        let diff = compare_data_rows(CompareDataRowsOptions {
            null_equals_empty: false,
            trim_strings: false,
            numeric_tolerance_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string(), "updated_at".to_string()],
            key_columns: vec!["id".to_string()],
            ignored_columns: vec!["updated_at".to_string()],
            source_rows: vec![
                vec![json!(1), json!("Ada"), json!("2026-01-01 08:00")],
                vec![json!(2), json!("Bob"), json!("2026-01-01 09:00")],
            ],
            target_rows: vec![
                vec![json!(1), json!("Ada"), json!("2026-01-01 09:00")],
                vec![json!(2), json!("Bobby"), json!("2026-01-01 09:00")],
            ],
        })
        .expect("data comparison should succeed");

        // Row 1 differs only in the ignored column: identical for the diff, counted
        // separately. Row 2 is still modified, but only by the compared column.
        assert!(diff.added.is_empty() && diff.removed.is_empty());
        assert_eq!(diff.ignored_only_count, 1);
        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].changes.len(), 1);
        assert_eq!(diff.modified[0].changes[0].column, "name");
    }

    #[test]
    fn ignored_column_names_match_case_insensitively_and_keys_win_over_ignore() {
        let diff = compare_data_rows(CompareDataRowsOptions {
            null_equals_empty: false,
            trim_strings: false,
            numeric_tolerance_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string(), "Version".to_string()],
            key_columns: vec!["id".to_string()],
            ignored_columns: vec!["VERSION".to_string(), "ID".to_string()],
            source_rows: vec![vec![json!(1), json!("Ada"), json!(2)]],
            target_rows: vec![vec![json!(1), json!("Ada"), json!(3)]],
        })
        .expect("data comparison should succeed");

        // "VERSION" ignores the "Version" column despite the case drift; "ID" cannot
        // demote the key column, so the row is still located by it.
        assert!(diff.added.is_empty() && diff.removed.is_empty() && diff.modified.is_empty());
        assert_eq!(diff.ignored_only_count, 1);
    }

    #[test]
    fn unknown_ignored_columns_are_dropped_without_error() {
        let diff = compare_data_rows(CompareDataRowsOptions {
            null_equals_empty: false,
            trim_strings: false,
            numeric_tolerance_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            ignored_columns: vec!["nope".to_string(), "also_missing".to_string()],
            source_rows: vec![vec![json!(1), json!("Ada")]],
            target_rows: vec![vec![json!(1), json!("Bobby")]],
        })
        .expect("data comparison should succeed");

        assert_eq!(diff.modified.len(), 1);
        assert_eq!(diff.modified[0].changes.len(), 1);
        assert_eq!(diff.ignored_only_count, 0);
    }

    #[test]
    fn ignored_columns_stay_in_row_values_for_display_and_sync() {
        let diff = compare_data_rows(CompareDataRowsOptions {
            null_equals_empty: false,
            trim_strings: false,
            numeric_tolerance_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string(), "version".to_string()],
            key_columns: vec!["id".to_string()],
            ignored_columns: vec!["version".to_string()],
            source_rows: vec![vec![json!(1), json!("Ada"), json!(7)]],
            target_rows: Vec::new(),
        })
        .expect("data comparison should succeed");

        // The added row carries the ignored column's real value so generated INSERTs
        // keep it and NOT NULL columns without defaults do not break the sync.
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.added[0].values.get("version"), Some(&json!(7)));
    }

    #[test]
    fn sync_sql_skips_ignored_columns_on_update_but_keeps_them_on_insert() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            table_name: "items".to_string(),
            schema: Some("public".to_string()),
            columns: vec!["id".to_string(), "name".to_string(), "version".to_string()],
            key_columns: vec!["id".to_string()],
            ignored_columns: vec!["version".to_string()],
            column_info: Vec::new(),
            source_rows: vec![
                vec![json!(1), json!("Ada"), json!(9)],
                vec![json!(2), json!("Bob"), json!(3)],
                vec![json!(3), json!("Cara"), json!(5)],
            ],
            target_rows: vec![vec![json!(1), json!("Ada Lovelace"), json!(4)], vec![json!(2), json!("Bob"), json!(8)]],
            database_type: Some(DatabaseType::Postgres),
        })
        .expect("data compare preparation should succeed");

        // Row 1 is modified by "name" only: the UPDATE must not rewrite "version".
        // Row 2 differs only in the ignored "version" column: no statement at all.
        // Row 3 is missing on the target: the INSERT keeps "version" with its value.
        assert_eq!(
            preparation.sync_statements,
            vec![
                "INSERT INTO \"public\".\"items\" (\"id\", \"name\", \"version\") VALUES (3, 'Cara', 5);",
                "UPDATE \"public\".\"items\" SET \"name\" = 'Ada' WHERE \"id\" = 1;",
            ]
        );
        assert_eq!(preparation.result.ignored_only_count, 1);
        assert_eq!(preparation.result.modified.len(), 1);
    }

    #[test]
    fn oracle_family_inserts_one_added_row_per_statement() {
        // Oracle-family servers accept a single row per `INSERT … VALUES`, so the
        // batched list raised `ORA-00933: SQL command not properly ended` (#15442).
        for database_type in [DatabaseType::Oracle, DatabaseType::OceanbaseOracle] {
            let preparation = prepare_data_compare(DataComparePreparationOptions {
                table_name: "role_oper_func".to_string(),
                schema: Some("HOPS".to_string()),
                columns: vec!["ROLE_ID".to_string(), "OPER_ID".to_string(), "FUNC_ID".to_string()],
                key_columns: vec!["ROLE_ID".to_string(), "OPER_ID".to_string(), "FUNC_ID".to_string()],
                ignored_columns: Vec::new(),
                column_info: Vec::new(),
                source_rows: vec![
                    vec![json!(1), json!(2), json!(10)],
                    vec![json!(1), json!(2), json!(11)],
                    vec![json!(1), json!(2), json!(12)],
                ],
                target_rows: Vec::new(),
                database_type: Some(database_type),
            })
            .expect("data compare preparation should succeed");

            assert_eq!(
                preparation.sync_statements,
                vec![
                    "INSERT INTO \"HOPS\".\"role_oper_func\" (\"ROLE_ID\", \"OPER_ID\", \"FUNC_ID\") \
                     VALUES (1, 2, 10);",
                    "INSERT INTO \"HOPS\".\"role_oper_func\" (\"ROLE_ID\", \"OPER_ID\", \"FUNC_ID\") \
                     VALUES (1, 2, 11);",
                    "INSERT INTO \"HOPS\".\"role_oper_func\" (\"ROLE_ID\", \"OPER_ID\", \"FUNC_ID\") \
                     VALUES (1, 2, 12);",
                ],
                "{database_type:?}"
            );
        }
    }

    #[test]
    fn generates_data_synchronization_sql() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "users".to_string(),
            schema: Some("public".to_string()),
            columns: vec!["id".to_string(), "name".to_string(), "active".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: Vec::new(),
            source_rows: vec![vec![json!(1), json!("Ada"), json!(true)], vec![json!(2), json!("Bob"), json!(false)]],
            target_rows: vec![
                vec![json!(1), json!("Ada Lovelace"), json!(true)],
                vec![json!(3), json!("Cara"), json!(true)],
            ],
            database_type: Some(DatabaseType::Postgres),
        })
        .expect("data compare preparation should succeed");

        assert_eq!(
            preparation.sync_sql,
            [
                "INSERT INTO \"public\".\"users\" (\"id\", \"name\", \"active\") VALUES (2, 'Bob', FALSE);",
                "UPDATE \"public\".\"users\" SET \"name\" = 'Ada' WHERE \"id\" = 1;",
                "DELETE FROM \"public\".\"users\" WHERE \"id\" = 3;",
            ]
            .join("\n")
        );
        assert_eq!(preparation.sync_statements.len(), 3);
    }

    #[test]
    fn postgres_sync_omits_generated_columns_but_keeps_identity_columns() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "generated_column_sync_test".to_string(),
            schema: Some("public".to_string()),
            columns: vec!["id".to_string(), "quantity".to_string(), "total_price".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: vec![
                data_compare_column_with_extra("id", "bigint", "generated always as identity"),
                data_compare_column("quantity", "integer"),
                data_compare_column_with_extra(
                    "total_price",
                    "numeric(12,2)",
                    "generated always as (quantity * 3.50) stored",
                ),
            ],
            source_rows: vec![vec![json!(1), json!(2), json!(7.0)], vec![json!(2), json!(3), json!(10.5)]],
            target_rows: vec![vec![json!(2), json!(1), json!(3.5)]],
            database_type: Some(DatabaseType::Postgres),
        })
        .expect("data compare preparation should succeed");

        assert_eq!(
            preparation.sync_sql,
            [
                "INSERT INTO \"public\".\"generated_column_sync_test\" (\"id\", \"quantity\") OVERRIDING SYSTEM VALUE VALUES (1, 2);",
                "SELECT setval(pg_get_serial_sequence('\"public\".\"generated_column_sync_test\"', 'id')::regclass, GREATEST(COALESCE(MAX(\"id\"::bigint), 0), 1), MAX(\"id\"::bigint) IS NOT NULL) FROM \"public\".\"generated_column_sync_test\";",
                "UPDATE \"public\".\"generated_column_sync_test\" SET \"quantity\" = 3 WHERE \"id\" = 2;",
            ]
            .join("\n")
        );
    }

    #[test]
    fn postgres_sync_resets_serial_sequences_after_inserts() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "migration".to_string(),
            schema: Some("public".to_string()),
            columns: vec!["id".to_string(), "legacy_id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: vec![
                data_compare_column_with_extra("id", "integer", "serial"),
                DataGridColumnInfo {
                    column_default: Some("nextval('legacy_seq'::regclass)".to_string()),
                    ..data_compare_column("legacy_id", "bigint")
                },
                data_compare_column("name", "text"),
            ],
            source_rows: vec![vec![json!(5), json!(9), json!("add_column")]],
            target_rows: Vec::new(),
            database_type: Some(DatabaseType::Postgres),
        })
        .expect("data compare preparation should succeed");

        assert_eq!(
            preparation.sync_statements,
            vec![
                "INSERT INTO \"public\".\"migration\" (\"id\", \"legacy_id\", \"name\") VALUES (5, 9, 'add_column');",
                "SELECT setval(pg_get_serial_sequence('\"public\".\"migration\"', 'id')::regclass, GREATEST(COALESCE(MAX(\"id\"::bigint), 0), 1), MAX(\"id\"::bigint) IS NOT NULL) FROM \"public\".\"migration\";",
                "SELECT setval(pg_get_serial_sequence('\"public\".\"migration\"', 'legacy_id')::regclass, GREATEST(COALESCE(MAX(\"legacy_id\"::bigint), 0), 1), MAX(\"legacy_id\"::bigint) IS NOT NULL) FROM \"public\".\"migration\";",
            ]
        );
    }

    #[test]
    fn postgres_sync_sequence_reset_casts_non_integer_columns_to_bigint() {
        // A nextval-backed column does not have to be an integer column; without the
        // ::bigint cast COALESCE(MAX(text), 0) fails to resolve types at run time.
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "legacy_shapes".to_string(),
            schema: Some("public".to_string()),
            columns: vec!["id".to_string(), "legacy_ref".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: vec![
                data_compare_column_with_extra("id", "integer", "serial"),
                DataGridColumnInfo {
                    column_default: Some("nextval('legacy_ref_seq'::regclass)::text".to_string()),
                    ..data_compare_column("legacy_ref", "text")
                },
            ],
            source_rows: vec![vec![json!(1), json!("7")]],
            target_rows: Vec::new(),
            database_type: Some(DatabaseType::Postgres),
        })
        .expect("data compare preparation should succeed");

        let reset = preparation
            .sync_statements
            .iter()
            .find(|statement| statement.contains("setval") && statement.contains("\"legacy_ref\""))
            .expect("sequence reset for legacy_ref");
        assert_eq!(
            *reset,
            "SELECT setval(pg_get_serial_sequence('\"public\".\"legacy_shapes\"', 'legacy_ref')::regclass, GREATEST(COALESCE(MAX(\"legacy_ref\"::bigint), 0), 1), MAX(\"legacy_ref\"::bigint) IS NOT NULL) FROM \"public\".\"legacy_shapes\";"
        );
    }

    #[test]
    fn postgres_sync_skips_sequence_reset_without_inserts() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "migration".to_string(),
            schema: Some("public".to_string()),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: vec![
                data_compare_column_with_extra("id", "integer", "serial"),
                data_compare_column("name", "text"),
            ],
            source_rows: vec![vec![json!(1), json!("new")]],
            target_rows: vec![vec![json!(1), json!("old")], vec![json!(2), json!("gone")]],
            database_type: Some(DatabaseType::Postgres),
        })
        .expect("data compare preparation should succeed");

        assert!(preparation.sync_statements.iter().all(|statement| !statement.contains("setval")));
    }

    #[test]
    fn sqlserver_sync_wraps_identity_inserts_with_identity_insert() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "migration".to_string(),
            schema: Some("dbo".to_string()),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: vec![
                data_compare_column_with_extra("id", "int", "identity(1,1)"),
                data_compare_column("name", "nvarchar(100)"),
            ],
            source_rows: vec![vec![json!(1), json!("Ada")], vec![json!(2), json!("Bob")]],
            target_rows: vec![vec![json!(2), json!("Bobby")]],
            database_type: Some(DatabaseType::SqlServer),
        })
        .expect("data compare preparation should succeed");

        assert_eq!(
            preparation.sync_statements[0],
            "SET IDENTITY_INSERT [dbo].[migration] ON;\nINSERT INTO [dbo].[migration] ([id], [name]) VALUES (1, N'Ada');\nSET IDENTITY_INSERT [dbo].[migration] OFF;"
        );
        assert!(!preparation.sync_statements[1].contains("IDENTITY_INSERT"));
    }

    #[test]
    fn sqlserver_sync_skips_identity_insert_without_identity_columns() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "migration".to_string(),
            schema: Some("dbo".to_string()),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: vec![data_compare_column("id", "int"), data_compare_column("name", "nvarchar(100)")],
            source_rows: vec![vec![json!(1), json!("Ada")]],
            target_rows: Vec::new(),
            database_type: Some(DatabaseType::SqlServer),
        })
        .expect("data compare preparation should succeed");

        assert_eq!(
            preparation.sync_statements,
            vec!["INSERT INTO [dbo].[migration] ([id], [name]) VALUES (1, N'Ada');"]
        );
    }

    #[test]
    fn inserts_default_values_when_all_compared_columns_are_generated() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "generated_only_projection".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["computed_value".to_string()],
                key_columns: Vec::new(),
                column_info: vec![data_compare_column_with_extra(
                    "computed_value",
                    "integer",
                    "generated always as (base_value + 1) stored",
                )],
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: vec![
                        DataCompareRow {
                            key: "0".to_string(),
                            key_values: HashMap::new(),
                            values: HashMap::from([(String::from("computed_value"), json!(2))]),
                        },
                        DataCompareRow {
                            key: "1".to_string(),
                            key_values: HashMap::new(),
                            values: HashMap::from([(String::from("computed_value"), json!(3))]),
                        },
                    ],
                    removed: Vec::new(),
                    modified: Vec::new(),
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: Vec::new(),
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.insert_count, 2);
        assert_eq!(plan.statement_count, 2);
        assert_eq!(
            plan.sync_statements,
            vec![
                "INSERT INTO \"public\".\"generated_only_projection\" DEFAULT VALUES;",
                "INSERT INTO \"public\".\"generated_only_projection\" DEFAULT VALUES;",
            ]
        );
    }

    #[test]
    fn generated_only_changes_do_not_create_updates_or_increment_counts() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "generated_column_sync_test".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["id".to_string(), "total_price".to_string()],
                key_columns: vec!["id".to_string()],
                column_info: vec![
                    data_compare_column("id", "bigint"),
                    data_compare_column_with_extra(
                        "total_price",
                        "numeric(12,2)",
                        "generated always as (quantity * unit_price) stored",
                    ),
                ],
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: Vec::new(),
                    removed: Vec::new(),
                    modified: vec![DataCompareModifiedRow {
                        key: "1".to_string(),
                        key_values: HashMap::from([(String::from("id"), json!(1))]),
                        source_values: HashMap::new(),
                        target_values: HashMap::new(),
                        changes: vec![DataCompareChangedCell {
                            column: "total_price".to_string(),
                            source: json!(7.0),
                            target: json!(8.0),
                        }],
                    }],
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: Vec::new(),
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.update_count, 0);
        assert_eq!(plan.statement_count, 0);
        assert!(plan.sync_sql.is_empty());
    }

    #[test]
    fn generated_only_changes_do_not_enter_batch_update_where_clauses() {
        let mut modified = (1..=200)
            .map(|id| DataCompareModifiedRow {
                key: id.to_string(),
                key_values: HashMap::from([(String::from("id"), json!(id))]),
                source_values: HashMap::new(),
                target_values: HashMap::new(),
                changes: vec![DataCompareChangedCell {
                    column: "quantity".to_string(),
                    source: json!(id + 1),
                    target: json!(id),
                }],
            })
            .collect::<Vec<_>>();
        modified.push(DataCompareModifiedRow {
            key: "999".to_string(),
            key_values: HashMap::from([(String::from("id"), json!(999))]),
            source_values: HashMap::new(),
            target_values: HashMap::new(),
            changes: vec![DataCompareChangedCell {
                column: "total_price".to_string(),
                source: json!(7.0),
                target: json!(8.0),
            }],
        });
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "generated_column_sync_test".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["id".to_string(), "quantity".to_string(), "total_price".to_string()],
                key_columns: vec!["id".to_string()],
                column_info: vec![
                    data_compare_column("id", "bigint"),
                    data_compare_column("quantity", "integer"),
                    data_compare_column_with_extra(
                        "total_price",
                        "numeric(12,2)",
                        "generated always as (quantity * unit_price) stored",
                    ),
                ],
                diff: DataCompareResult {
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    added: Vec::new(),
                    removed: Vec::new(),
                    modified,
                    ignored_only_count: 0,
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: Vec::new(),
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.update_count, 200);
        assert_eq!(plan.statement_count, 1);
        assert!(!plan.sync_sql.contains("\"id\" = 999"));
        assert!(!plan.sync_sql.contains("\"total_price\""));
    }

    #[test]
    fn sync_keeps_legacy_writes_when_column_metadata_is_missing() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "generated_column_sync_test".to_string(),
            schema: Some("public".to_string()),
            columns: vec!["id".to_string(), "total_price".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: Vec::new(),
            source_rows: vec![vec![json!(1), json!(7.0)], vec![json!(2), json!(10.5)]],
            target_rows: vec![vec![json!(2), json!(9.0)]],
            database_type: Some(DatabaseType::Postgres),
        })
        .expect("data compare preparation should succeed");

        assert!(preparation.sync_sql.contains("(\"id\", \"total_price\") VALUES (1, 7.0)"));
        assert!(preparation.sync_sql.contains("SET \"total_price\" = 10.5 WHERE \"id\" = 2"));
    }

    #[test]
    fn generates_mysql_bit_synchronization_literals_without_string_quotes() {
        let preparation = prepare_data_compare(DataComparePreparationOptions {
            ignored_columns: Vec::new(),
            table_name: "users".to_string(),
            schema: None,
            columns: vec!["id".to_string(), "enabled".to_string(), "flags".to_string()],
            key_columns: vec!["id".to_string()],
            column_info: vec![
                data_compare_column("id", "int"),
                data_compare_column("enabled", "bit(1)"),
                data_compare_column("flags", "bit(8)"),
            ],
            source_rows: vec![vec![json!(1), json!("0"), json!("10101010")]],
            target_rows: vec![vec![json!(1), json!("1"), json!("00000001")]],
            database_type: Some(DatabaseType::Mysql),
        })
        .expect("data compare preparation should succeed");

        assert_eq!(preparation.sync_sql, "UPDATE `users` SET `enabled` = 0, `flags` = b'10101010' WHERE `id` = 1;");
    }

    #[test]
    fn builds_batch_sync_plan_from_selected_diffs() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "users".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["id".to_string(), "name".to_string()],
                key_columns: vec!["id".to_string()],
                column_info: Vec::new(),
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: vec![DataCompareRow {
                        key: "1".to_string(),
                        key_values: HashMap::from([(String::from("id"), json!(1))]),
                        values: HashMap::from([(String::from("id"), json!(1)), (String::from("name"), json!("Ada"))]),
                    }],
                    removed: Vec::new(),
                    modified: vec![DataCompareModifiedRow {
                        key: "2".to_string(),
                        key_values: HashMap::from([(String::from("id"), json!(2))]),
                        source_values: HashMap::from([
                            (String::from("id"), json!(2)),
                            (String::from("name"), json!("Bob")),
                        ]),
                        target_values: HashMap::from([
                            (String::from("id"), json!(2)),
                            (String::from("name"), json!("Bobby")),
                        ]),
                        changes: vec![DataCompareChangedCell {
                            column: "name".to_string(),
                            source: json!("Bob"),
                            target: json!("Bobby"),
                        }],
                    }],
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: Vec::new(),
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.insert_count, 1);
        assert_eq!(plan.update_count, 1);
        assert_eq!(plan.delete_count, 0);
        assert_eq!(plan.statement_count, 2);
    }

    #[test]
    fn incomplete_comparisons_cannot_build_sync_statements() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "users".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["id".to_string()],
                key_columns: vec!["id".to_string()],
                column_info: Vec::new(),
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: vec![DataCompareRow {
                        key: "1".to_string(),
                        key_values: HashMap::from([(String::from("id"), json!(1))]),
                        values: HashMap::from([(String::from("id"), json!(1))]),
                    }],
                    removed: Vec::new(),
                    modified: Vec::new(),
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: Vec::new(),
                sync_eligible: false,
            }],
        });

        assert_eq!(plan.statement_count, 0);
        assert!(plan.sync_statements.is_empty());
        assert!(plan.sync_sql.is_empty());
    }

    #[test]
    fn batches_added_rows_into_multi_value_insert_statements() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "users".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["id".to_string(), "name".to_string()],
                key_columns: vec!["id".to_string()],
                column_info: Vec::new(),
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: vec![
                        DataCompareRow {
                            key: "1".to_string(),
                            key_values: HashMap::from([(String::from("id"), json!(1))]),
                            values: HashMap::from([
                                (String::from("id"), json!(1)),
                                (String::from("name"), json!("Ada")),
                            ]),
                        },
                        DataCompareRow {
                            key: "2".to_string(),
                            key_values: HashMap::from([(String::from("id"), json!(2))]),
                            values: HashMap::from([
                                (String::from("id"), json!(2)),
                                (String::from("name"), json!("Bob")),
                            ]),
                        },
                    ],
                    removed: Vec::new(),
                    modified: Vec::new(),
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: Vec::new(),
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.insert_count, 2);
        assert_eq!(plan.statement_count, 1);
        assert_eq!(plan.sync_sql, "INSERT INTO \"public\".\"users\" (\"id\", \"name\") VALUES (1, 'Ada'), (2, 'Bob');");
    }

    #[test]
    fn batches_modified_rows_into_case_update_statements() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "users".to_string(),
                schema: None,
                columns: vec!["id".to_string(), "name".to_string(), "active".to_string()],
                key_columns: vec!["id".to_string()],
                column_info: Vec::new(),
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: Vec::new(),
                    removed: Vec::new(),
                    modified: vec![
                        DataCompareModifiedRow {
                            key: "1".to_string(),
                            key_values: HashMap::from([(String::from("id"), json!(1))]),
                            source_values: HashMap::new(),
                            target_values: HashMap::new(),
                            changes: vec![DataCompareChangedCell {
                                column: "name".to_string(),
                                source: json!("Ada"),
                                target: json!("Ada old"),
                            }],
                        },
                        DataCompareModifiedRow {
                            key: "2".to_string(),
                            key_values: HashMap::from([(String::from("id"), json!(2))]),
                            source_values: HashMap::new(),
                            target_values: HashMap::new(),
                            changes: vec![
                                DataCompareChangedCell {
                                    column: "name".to_string(),
                                    source: json!("Bob"),
                                    target: json!("Bob old"),
                                },
                                DataCompareChangedCell {
                                    column: "active".to_string(),
                                    source: json!(false),
                                    target: json!(true),
                                },
                            ],
                        },
                    ],
                },
                database_type: Some(DatabaseType::Mysql),
                pre_sync_statements: Vec::new(),
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.update_count, 2);
        assert_eq!(plan.statement_count, 1);
        assert_eq!(
            plan.sync_sql,
            "UPDATE `users` SET `name` = CASE WHEN `id` = 1 THEN 'Ada' WHEN `id` = 2 THEN 'Bob' ELSE `name` END, `active` = CASE WHEN `id` = 2 THEN FALSE ELSE `active` END WHERE (`id` = 1) OR (`id` = 2);"
        );
    }

    #[test]
    fn batches_removed_rows_into_or_delete_statements() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "users".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["id".to_string(), "name".to_string()],
                key_columns: vec!["id".to_string()],
                column_info: Vec::new(),
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: Vec::new(),
                    removed: vec![
                        DataCompareRow {
                            key: "1".to_string(),
                            key_values: HashMap::from([(String::from("id"), json!(1))]),
                            values: HashMap::new(),
                        },
                        DataCompareRow {
                            key: "2".to_string(),
                            key_values: HashMap::from([(String::from("id"), json!(2))]),
                            values: HashMap::new(),
                        },
                    ],
                    modified: Vec::new(),
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: Vec::new(),
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.delete_count, 2);
        assert_eq!(plan.statement_count, 1);
        assert_eq!(plan.sync_sql, "DELETE FROM \"public\".\"users\" WHERE (\"id\" = 1) OR (\"id\" = 2);");
    }

    #[test]
    fn borrowed_sync_plan_builder_matches_owned_plan() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let key_columns = vec!["id".to_string()];
        let column_info = Vec::new();
        let pre_sync_statements = vec!["CREATE TABLE \"public\".\"users\" (\"id\" integer);".to_string()];
        let diff = DataCompareResult {
            encoding_errors: Vec::new(),
            encoding_error_count: 0,
            tolerance_matches: Vec::new(),
            null_empty_matches: Vec::new(),
            ignored_only_count: 0,
            added: vec![DataCompareRow {
                key: "1".to_string(),
                key_values: HashMap::from([(String::from("id"), json!(1))]),
                values: HashMap::from([(String::from("id"), json!(1)), (String::from("name"), json!("Ada"))]),
            }],
            removed: vec![DataCompareRow {
                key: "3".to_string(),
                key_values: HashMap::from([(String::from("id"), json!(3))]),
                values: HashMap::from([(String::from("id"), json!(3)), (String::from("name"), json!("Cara"))]),
            }],
            modified: vec![DataCompareModifiedRow {
                key: "2".to_string(),
                key_values: HashMap::from([(String::from("id"), json!(2))]),
                source_values: HashMap::from([(String::from("id"), json!(2)), (String::from("name"), json!("Bob"))]),
                target_values: HashMap::from([(String::from("id"), json!(2)), (String::from("name"), json!("Bobby"))]),
                changes: vec![DataCompareChangedCell {
                    column: "name".to_string(),
                    source: json!("Bob"),
                    target: json!("Bobby"),
                }],
            }],
        };

        let owned_plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "users".to_string(),
                schema: Some("public".to_string()),
                columns: columns.clone(),
                key_columns: key_columns.clone(),
                column_info: column_info.clone(),
                diff: diff.clone(),
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: pre_sync_statements.clone(),
                sync_eligible: true,
            }],
        });
        let borrowed_plan = build_data_compare_sync_plan_from_refs(&[DataCompareSyncPlanTableRef {
            where_condition: "",
            table_name: "users",
            schema: Some("public"),
            columns: &columns,
            key_columns: &key_columns,
            column_info: &column_info,
            diff: &diff,
            database_type: Some(DatabaseType::Postgres),
            pre_sync_statements: &pre_sync_statements,
        }]);

        assert_eq!(borrowed_plan.insert_count, owned_plan.insert_count);
        assert_eq!(borrowed_plan.update_count, owned_plan.update_count);
        assert_eq!(borrowed_plan.delete_count, owned_plan.delete_count);
        assert_eq!(borrowed_plan.statement_count, owned_plan.statement_count);
        assert_eq!(borrowed_plan.sync_statements, owned_plan.sync_statements);
        assert_eq!(borrowed_plan.sync_sql, owned_plan.sync_sql);
    }

    #[test]
    fn build_sync_plan_keeps_missing_target_create_table_statement() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "users".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["id".to_string(), "name".to_string()],
                key_columns: Vec::new(),
                column_info: Vec::new(),
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: vec![DataCompareRow {
                        key: "0".to_string(),
                        key_values: HashMap::new(),
                        values: HashMap::from([(String::from("id"), json!(1)), (String::from("name"), json!("Ada"))]),
                    }],
                    removed: Vec::new(),
                    modified: Vec::new(),
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: vec!["CREATE TABLE \"public\".\"users\" (\"id\" integer);".to_string()],
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.insert_count, 1);
        assert_eq!(plan.statement_count, 2);
        assert!(plan.sync_sql.starts_with("CREATE TABLE"));
        assert!(plan.sync_sql.contains("INSERT INTO \"public\".\"users\""));
    }

    #[test]
    fn missing_target_plan_omits_generated_columns_from_followup_insert() {
        let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions {
            tables: vec![DataCompareSyncPlanTableOptions {
                where_condition: None,
                table_name: "generated_column_sync_test".to_string(),
                schema: Some("public".to_string()),
                columns: vec!["id".to_string(), "quantity".to_string(), "total_price".to_string()],
                key_columns: Vec::new(),
                column_info: vec![
                    data_compare_column("id", "bigint"),
                    data_compare_column("quantity", "integer"),
                    data_compare_column_with_extra(
                        "total_price",
                        "numeric(12,2)",
                        "generated always as (quantity * unit_price) stored",
                    ),
                ],
                diff: DataCompareResult {
                    encoding_errors: Vec::new(),
                    encoding_error_count: 0,
                    tolerance_matches: Vec::new(),
                    null_empty_matches: Vec::new(),
                    ignored_only_count: 0,
                    added: vec![DataCompareRow {
                        key: "0".to_string(),
                        key_values: HashMap::new(),
                        values: HashMap::from([
                            (String::from("id"), json!(1)),
                            (String::from("quantity"), json!(2)),
                            (String::from("total_price"), json!(7.0)),
                        ]),
                    }],
                    removed: Vec::new(),
                    modified: Vec::new(),
                },
                database_type: Some(DatabaseType::Postgres),
                pre_sync_statements: vec![
                    "CREATE TABLE \"public\".\"generated_column_sync_test\" (\"id\" bigint);".to_string()
                ],
                sync_eligible: true,
            }],
        });

        assert_eq!(plan.insert_count, 1);
        assert_eq!(plan.statement_count, 2);
        assert!(plan.sync_sql.starts_with("CREATE TABLE"));
        assert!(plan.sync_sql.contains("(\"id\", \"quantity\") VALUES (1, 2)"));
        assert!(!plan.sync_sql.contains("\"total_price\") VALUES"));
    }

    #[test]
    fn requires_at_least_one_key_column() {
        let err = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string()],
            key_columns: Vec::new(),
            source_rows: vec![vec![json!(1)]],
            target_rows: vec![vec![json!(1)]],
        })
        .expect_err("missing key columns should fail");

        assert!(err.contains("At least one key column"));
    }

    #[test]
    fn rejects_duplicate_row_keys_with_key_column_context() {
        let err = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: vec![vec![json!(1), json!("Ada")], vec![json!(1), json!("Ada Clone")]],
            target_rows: vec![vec![json!(1), json!("Ada")]],
        })
        .expect_err("duplicate source keys should fail");

        assert!(err.contains("Duplicate source key for column(s) [id]: 1"), "{err}");
    }

    #[test]
    fn rejects_duplicate_target_keys_with_key_column_context() {
        let err = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: vec![vec![json!(1), json!("Ada")]],
            target_rows: vec![vec![json!(1), json!("Ada")], vec![json!(1), json!("Ada Clone")]],
        })
        .expect_err("duplicate target keys should fail");

        assert!(err.contains("Duplicate target key for column(s) [id]: 1"), "{err}");
    }

    #[test]
    fn rejects_duplicate_composite_keys_with_both_columns_named() {
        let err = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["tenant_id".to_string(), "user_id".to_string(), "name".to_string()],
            key_columns: vec!["tenant_id".to_string(), "user_id".to_string()],
            source_rows: vec![
                vec![json!("A"), json!(1001), json!("Ada")],
                vec![json!("A"), json!(1001), json!("Ada Clone")],
            ],
            target_rows: vec![vec![json!("A"), json!(1001), json!("Ada")]],
        })
        .expect_err("duplicate composite source keys should fail");

        assert!(err.contains("Duplicate source key"), "{err}");
        assert!(err.contains("[tenant_id, user_id]"), "{err}");
        assert!(err.contains("[\"A\", 1001]"), "{err}");
    }

    #[test]
    fn sampled_rows_preserve_identical_duplicates_within_each_branch() {
        for strategy in [SamplingStrategy::Hybrid, SamplingStrategy::ExtremeValues] {
            for label in ["source", "target"] {
                let branch_count = if strategy == SamplingStrategy::Hybrid { 3 } else { 2 };
                for branch in 0..branch_count {
                    let row = vec![json!(1), json!("Ada"), json!(branch.to_string())];
                    let kept = sampled_rows_for(&strategy, vec![row.clone(), row]);
                    assert_eq!(kept, vec![vec![json!(1), json!("Ada")]; 2]);
                    let unique = vec![vec![json!(1), json!("Ada")]];
                    let (source_rows, target_rows) = if label == "source" { (kept, unique) } else { (unique, kept) };
                    let result = compare_data_rows(CompareDataRowsOptions {
                        numeric_tolerance_columns: Vec::new(),
                        null_equals_empty: false,
                        trim_strings: false,
                        ignored_columns: Vec::new(),
                        columns: vec!["id".to_string(), "name".to_string()],
                        key_columns: vec!["id".to_string()],
                        source_rows,
                        target_rows,
                    });
                    assert!(
                        result.as_ref().is_err_and(|error| error.contains(&format!("Duplicate {label} key"))),
                        "{strategy:?} {label} branch {branch}: {result:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn sampled_rows_keep_maximum_branch_multiplicity_in_any_order() {
        let row = vec![json!(1), json!(null), json!({"nested": [1, 2]})];
        for strategy in [SamplingStrategy::Hybrid, SamplingStrategy::ExtremeValues] {
            for branches in [["0", "1", "1", "0", "1"], ["1", "0", "1", "1", "0"]] {
                let tagged = branches
                    .into_iter()
                    .map(|branch| {
                        let mut tagged_row = row.clone();
                        tagged_row.push(json!(branch));
                        tagged_row
                    })
                    .collect();
                assert_eq!(sampled_rows_for(&strategy, tagged), vec![row.clone(); 3]);
            }
        }
    }

    #[test]
    fn sampled_rows_overlap_compares_on_either_side_without_internal_columns() {
        let rows = vec![vec![json!(1), json!("Ada")], vec![json!(2), json!("Bob")]];
        for strategy in [SamplingStrategy::Hybrid, SamplingStrategy::ExtremeValues] {
            let branch_count = if strategy == SamplingStrategy::Hybrid { 3 } else { 2 };
            let mut tagged = Vec::new();
            for branch in 0..branch_count {
                for row in &rows {
                    let mut tagged_row = row.clone();
                    tagged_row.push(json!(branch.to_string()));
                    tagged.push(tagged_row);
                }
            }
            let kept = sampled_rows_for(&strategy, tagged);
            assert_eq!(kept, rows);
            for (source_rows, target_rows) in [(kept.clone(), rows.clone()), (rows.clone(), kept)] {
                let diff = compare_data_rows(CompareDataRowsOptions {
                    numeric_tolerance_columns: Vec::new(),
                    null_equals_empty: false,
                    trim_strings: false,
                    ignored_columns: Vec::new(),
                    columns: vec!["id".to_string(), "name".to_string()],
                    key_columns: vec!["id".to_string()],
                    source_rows,
                    target_rows,
                })
                .unwrap();
                assert!(diff.added.is_empty() && diff.removed.is_empty() && diff.modified.is_empty());
            }
        }
    }

    #[test]
    fn sampled_rows_are_real_differences_when_the_other_filtered_side_is_empty() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let keys = vec!["id".to_string()];
        let indexes = column_index_map(&columns);
        let rows = vec![vec![json!(1), json!("Ada")], vec![json!(2), json!("Bob")]];
        for (source, target, source_count, target_count, expected_added, expected_removed) in [
            (vec![], rows.clone(), 0, 178_193, 0, 2),
            (rows.clone(), vec![], 178_193, 0, 2, 0),
            (vec![], vec![], 0, 0, 0, 0),
        ] {
            let (source_rows, target_rows) =
                pair_sample_rows_by_key(source, target, source_count, target_count, |row| {
                    key_for_row(row, &keys, &indexes, false)
                });
            let diff = compare_data_rows(CompareDataRowsOptions {
                ignored_columns: Vec::new(),
                numeric_tolerance_columns: Vec::new(),
                null_equals_empty: false,
                trim_strings: false,
                columns: columns.clone(),
                key_columns: keys.clone(),
                source_rows,
                target_rows,
            })
            .unwrap();
            assert_eq!(diff.added.len(), expected_added);
            assert_eq!(diff.removed.len(), expected_removed);
            assert!(diff.modified.is_empty());
        }
    }

    #[test]
    fn a_missing_sample_is_not_proof_that_a_nonempty_table_lacks_those_keys() {
        let rows = vec![vec![json!(1)], vec![json!(2)]];
        let (source, target) = pair_sample_rows_by_key(vec![], rows, 178_193, 178_193, |row| row[0].to_string());
        assert!(source.is_empty() && target.is_empty());
    }

    #[test]
    fn sampled_equal_row_counts_do_not_hide_identical_duplicates() {
        for strategy in [SamplingStrategy::Hybrid, SamplingStrategy::ExtremeValues] {
            let source_rows = sampled_rows_for(
                &strategy,
                vec![
                    vec![json!(1), json!("Ada"), json!("0")],
                    vec![json!(1), json!("Ada"), json!("0")],
                    vec![json!(2), json!("Bob"), json!("0")],
                ],
            );
            let target_rows = sampled_rows_for(
                &strategy,
                vec![
                    vec![json!(1), json!("Ada"), json!("0")],
                    vec![json!(2), json!("Bob"), json!("0")],
                    vec![json!(2), json!("Bob"), json!("0")],
                ],
            );
            assert_eq!(source_rows.len(), target_rows.len());
            let error = compare_data_rows(CompareDataRowsOptions {
                numeric_tolerance_columns: Vec::new(),
                null_equals_empty: false,
                trim_strings: false,
                ignored_columns: Vec::new(),
                columns: vec!["id".to_string(), "name".to_string()],
                key_columns: vec!["id".to_string()],
                source_rows,
                target_rows,
            })
            .unwrap_err();
            assert!(error.contains("Duplicate source key"), "{error}");
        }
    }

    #[test]
    fn sampled_empty_rows_and_full_compare_keep_existing_behavior() {
        for strategy in [SamplingStrategy::Random, SamplingStrategy::Hybrid, SamplingStrategy::ExtremeValues] {
            assert!(sampled_rows_for(&strategy, Vec::new()).is_empty());
        }
        for label in ["source", "target"] {
            let rows = vec![vec![json!(1), json!("Ada")]; 2];
            let (source_rows, target_rows) = if label == "source" { (rows, Vec::new()) } else { (Vec::new(), rows) };
            let error = compare_data_rows(CompareDataRowsOptions {
                numeric_tolerance_columns: Vec::new(),
                null_equals_empty: false,
                trim_strings: false,
                ignored_columns: Vec::new(),
                columns: vec!["id".to_string(), "name".to_string()],
                key_columns: vec!["id".to_string()],
                source_rows,
                target_rows,
            })
            .unwrap_err();
            assert!(error.contains(&format!("Duplicate {label} key")), "{error}");
        }
    }

    #[test]
    fn sampling_sql_marks_only_multi_branch_queries() {
        use sqlparser::dialect::{
            Dialect, GenericDialect, MsSqlDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
        };
        use sqlparser::parser::Parser;

        for database_type in [
            DatabaseType::Oracle,
            DatabaseType::OceanbaseOracle,
            DatabaseType::Dameng,
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::Mysql,
            DatabaseType::Sqlite,
        ] {
            let dialect: Box<dyn Dialect> = match database_type {
                DatabaseType::SqlServer => Box::new(MsSqlDialect {}),
                DatabaseType::Mysql => Box::new(MySqlDialect {}),
                DatabaseType::Postgres => Box::new(PostgreSqlDialect {}),
                DatabaseType::Sqlite => Box::new(SQLiteDialect {}),
                _ => Box::new(GenericDialect {}),
            };
            for strategy in [SamplingStrategy::Random, SamplingStrategy::Hybrid, SamplingStrategy::ExtremeValues] {
                for columns in [Vec::new(), vec!["id".to_string(), "dbx_sample_branch".to_string()]] {
                    let sql = build_sampling_select_sql(
                        database_type,
                        "APP",
                        "EVENTS",
                        &columns,
                        &["id".to_string()],
                        &strategy,
                        10,
                    );
                    let branch_count = match strategy {
                        SamplingStrategy::Random => 0,
                        SamplingStrategy::Hybrid => 3,
                        SamplingStrategy::ExtremeValues => 2,
                    };
                    assert!(Parser::parse_sql(dialect.as_ref(), &sql).is_ok(), "{database_type:?}: {sql}");
                    assert_eq!(sql.matches("AS dbx_sample_branch").count(), branch_count, "{sql}");
                    for branch in 0..branch_count {
                        assert!(sql.contains(&format!("'{branch}' AS dbx_sample_branch")), "{sql}");
                    }
                    let keyless =
                        build_sampling_select_sql(database_type, "APP", "EVENTS", &columns, &[], &strategy, 10);
                    assert!(!keyless.contains("AS dbx_sample_branch"), "{keyless}");
                }
            }
        }
    }

    #[test]
    fn sampling_branch_overlap_is_not_reported_as_duplicate_key() {
        // Hybrid sampling merges three independent branches with UNION ALL:
        // random + head (key ASC extremes) + tail (key DESC extremes). The
        // random branch can pick the same physical row that the head/tail
        // branch already selected. Without deduplication the compare pipeline
        // mistakes the resulting duplicate row for a duplicate key in the
        // source table (issue #9095).
        let overlapped = vec![
            vec![json!(1), json!("Ada")],  // random branch
            vec![json!(2), json!("Bob")],  // random branch
            vec![json!(1), json!("Ada")],  // head branch - same physical row
            vec![json!(4), json!("Dora")], // tail branch
        ];
        let target_rows =
            vec![vec![json!(1), json!("Ada")], vec![json!(2), json!("Bob")], vec![json!(4), json!("Dora")]];

        // The raw multi-branch sampling result currently trips the duplicate
        // check - this is the #9095 false positive.
        let err = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: overlapped.clone(),
            target_rows: target_rows.clone(),
        })
        .expect_err("raw sampling overlap currently fails the duplicate check");
        assert!(err.contains("Duplicate source key for column(s) [id]: 1"), "{err}");

        // The sampled path must collapse identical rows (branch overlap) but
        // still compare the remaining sample successfully.
        let tagged = overlapped
            .into_iter()
            .zip(["0", "0", "1", "2"])
            .map(|(mut row, branch)| {
                row.push(json!(branch));
                row
            })
            .collect();
        let deduped = sampled_rows_for(&SamplingStrategy::Hybrid, tagged);
        assert_eq!(
            deduped,
            vec![vec![json!(1), json!("Ada")], vec![json!(2), json!("Bob")], vec![json!(4), json!("Dora")]]
        );

        let diff = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: deduped,
            target_rows,
        })
        .expect("deduplicated sampling overlap must compare successfully");
        assert!(diff.added.is_empty(), "{:?}", diff.added);
        assert!(diff.removed.is_empty(), "{:?}", diff.removed);
        assert!(diff.modified.is_empty(), "{:?}", diff.modified);
    }

    #[test]
    fn sampled_rows_dedupe_keeps_real_duplicate_rows() {
        // Two different rows sharing the key are a real duplicate in the
        // table - deduplication must keep both so the duplicate-key check
        // can still reject them.
        let rows = vec![vec![json!(100), json!("Row A")], vec![json!(100), json!("Row B")]];
        let tagged = rows
            .iter()
            .cloned()
            .map(|mut row| {
                row.push(json!("0"));
                row
            })
            .collect();
        let kept = sampled_rows_for(&SamplingStrategy::Hybrid, tagged);
        assert_eq!(kept, rows);

        let err = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: kept,
            target_rows: vec![vec![json!(100), json!("Row A")]],
        })
        .expect_err("real duplicate keys must still be rejected after dedupe");
        assert!(err.contains("Duplicate source key for column(s) [id]: 100"), "{err}");
    }

    #[test]
    fn random_sampling_rows_are_not_deduplicated() {
        // A single-branch random sample cannot fabricate duplicates, so two
        // identical rows in its result are a real duplicate in the table and
        // must not be hidden by the sampled path.
        let rows = vec![vec![json!(7), json!("Same")], vec![json!(7), json!("Same")]];
        let kept = sampled_rows_for(&SamplingStrategy::Random, rows.clone());
        assert_eq!(kept, rows);

        let err = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: rows,
            target_rows: vec![vec![json!(7), json!("Same")]],
        })
        .expect_err("random sampling must keep real duplicates visible");
        assert!(err.contains("Duplicate source key"), "{err}");
    }

    #[test]
    fn bigint_keys_beyond_js_safe_range_remain_distinct() {
        // BIGINT values outside the JS safe integer range arrive as exact
        // strings (safe_i64_to_json). Two adjacent values must stay two
        // different keys - collapsing them would corrupt the compare.
        let big_a = json!("-9222269855922960743");
        let big_b = json!("-9222269855922960742");

        let no_diff = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: vec![vec![big_a.clone(), json!("Alpha")]],
            target_rows: vec![vec![big_a.clone(), json!("Alpha")]],
        })
        .expect("identical bigint keys must not produce differences");
        assert!(no_diff.added.is_empty() && no_diff.removed.is_empty() && no_diff.modified.is_empty());

        let diff = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: vec![vec![big_b.clone(), json!("Beta")]],
            target_rows: vec![vec![big_a, json!("Alpha")]],
        })
        .expect("adjacent bigint keys must compare successfully");
        assert_eq!(diff.added.len(), 1, "adjacent key must be a different key");
        assert_eq!(diff.removed.len(), 1, "adjacent key must be a different key");
    }

    #[test]
    fn bigint_duplicate_error_reports_exact_string_key() {
        let err = compare_data_rows(CompareDataRowsOptions {
            numeric_tolerance_columns: Vec::new(),
            null_equals_empty: false,
            trim_strings: false,
            ignored_columns: Vec::new(),
            columns: vec!["id".to_string(), "name".to_string()],
            key_columns: vec!["id".to_string()],
            source_rows: vec![
                vec![json!("-9222269855922960743"), json!("A")],
                vec![json!("-9222269855922960743"), json!("B")],
            ],
            target_rows: vec![vec![json!("-9222269855922960743"), json!("A")]],
        })
        .expect_err("duplicate bigint keys should fail");
        assert!(err.contains("Duplicate source key for column(s) [id]: \"-9222269855922960743\""), "{err}");
    }

    #[test]
    fn builds_keyset_page_sql_for_sqlserver() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let keys = vec!["id".to_string()];
        assert_eq!(
            build_keyset_data_compare_select_sql(DatabaseType::SqlServer, "dbo", "users", &columns, &keys, 500, None),
            "SELECT TOP (500) [id], [name] FROM [dbo].[users] ORDER BY [id] ASC"
        );
        let boundary = keyset_boundary_literals(DatabaseType::SqlServer, &[json!(42), json!("x")], &[0]).unwrap();
        assert_eq!(
            build_keyset_data_compare_select_sql(
                DatabaseType::SqlServer,
                "dbo",
                "users",
                &columns,
                &keys,
                500,
                Some(&boundary)
            ),
            "SELECT TOP (500) [id], [name] FROM [dbo].[users] WHERE [id] > 42 ORDER BY [id] ASC"
        );
    }

    #[test]
    fn builds_keyset_page_sql_for_composite_keys() {
        let columns = vec!["a".to_string(), "b".to_string(), "v".to_string()];
        let keys = vec!["a".to_string(), "b".to_string()];
        let row = [json!(1), json!("o'k"), json!("v")];
        let mssql = keyset_boundary_literals(DatabaseType::SqlServer, &row, &[0, 1]).unwrap();
        assert_eq!(
            build_keyset_data_compare_select_sql(DatabaseType::SqlServer, "dbo", "t", &columns, &keys, 10, Some(&mssql)),
            "SELECT TOP (10) [a], [b], [v] FROM [dbo].[t] WHERE ([a] > 1) OR ([a] = 1 AND [b] > N'o''k') ORDER BY [a] ASC, [b] ASC"
        );
        let pg = keyset_boundary_literals(DatabaseType::Postgres, &row, &[0, 1]).unwrap();
        assert_eq!(
            build_keyset_data_compare_select_sql(DatabaseType::Postgres, "public", "t", &columns, &keys, 10, Some(&pg)),
            "SELECT \"a\", \"b\", \"v\" FROM \"public\".\"t\" WHERE (\"a\", \"b\") > (1, 'o''k') ORDER BY \"a\" ASC, \"b\" ASC LIMIT 10;"
        );
    }

    #[test]
    fn keyset_paging_only_applies_to_supported_databases_with_selected_keys() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let keys = vec!["id".to_string()];
        assert_eq!(keyset_key_indexes(DatabaseType::Postgres, &columns, &keys), Some(vec![0]));
        assert_eq!(keyset_key_indexes(DatabaseType::SqlServer, &columns, &keys), Some(vec![0]));
        assert_eq!(keyset_key_indexes(DatabaseType::Mysql, &columns, &keys), None);
        assert_eq!(keyset_key_indexes(DatabaseType::Postgres, &columns, &[]), None);
        assert_eq!(keyset_key_indexes(DatabaseType::Postgres, &[], &keys), None);
    }

    #[test]
    fn keyset_boundary_rejects_null_and_structured_keys() {
        assert_eq!(keyset_boundary_literals(DatabaseType::Postgres, &[Value::Null], &[0]), None);
        assert_eq!(keyset_boundary_literals(DatabaseType::Postgres, &[json!({"a": 1})], &[0]), None);
        assert_eq!(keyset_boundary_literals(DatabaseType::Postgres, &[json!(1)], &[3]), None);
    }

    #[test]
    fn builds_backend_table_select_sql_with_explicit_columns_and_key_order() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Postgres,
                "public",
                "users",
                &["id".to_string(), "name".to_string()],
                &["id".to_string()],
                1000,
                0,
            ),
            "SELECT \"id\", \"name\" FROM \"public\".\"users\" ORDER BY \"id\" ASC LIMIT 1000;"
        );
    }

    #[test]
    fn db2_compare_pages_reuse_legacy_compatible_table_pagination() {
        let columns = vec!["ACCT_NO".into(), "客户\"姓名".into(), "SEQ".into()];
        let keys = vec!["ACCT_NO".into(), "SEQ".into()];
        let first = build_data_compare_select_sql(DatabaseType::Db2, "ODS", "FCKFH", &columns, &keys, 1000, 0);
        assert!(first.starts_with("SELECT \"ACCT_NO\", \"客户\"\"姓名\", \"SEQ\" FROM"), "{first}");
        assert!(!first.contains("SELECT *"), "{first}");
        assert!(first.ends_with("ORDER BY \"ACCT_NO\" ASC, \"SEQ\" ASC FETCH FIRST 1000 ROWS ONLY"), "{first}");
        for (offset, size) in [(1000, 1000), (2000, 17)] {
            let sql = build_data_compare_select_sql(DatabaseType::Db2, "ODS", "FCKFH", &columns, &keys, size, offset);
            assert!(sql.contains("ROW_NUMBER() OVER (ORDER BY \"ACCT_NO\" ASC, \"SEQ\" ASC)"), "{sql}");
            assert!(sql.contains(&format!("\"__dbx_row_num\" > {offset}")), "{sql}");
            assert!(sql.contains(&format!("\"__dbx_row_num\" <= {}", offset + size)), "{sql}");
            assert!(sql.contains("\"客户\"\"姓名\""), "{sql}");
            assert!(!sql.contains(" OFFSET ") && !sql.contains(" LIMIT "), "{sql}");
            assert!(sql.starts_with("SELECT \"ACCT_NO\", \"客户\"\"姓名\", \"SEQ\" FROM"), "{sql}");
        }
    }

    #[test]
    fn db2_all_sampling_strategies_use_fetch_first_and_keep_branch_markers() {
        for strategy in [SamplingStrategy::Random, SamplingStrategy::ExtremeValues, SamplingStrategy::Hybrid] {
            for size in [1, 2, 10_000] {
                for keys in [vec![], vec!["ACCT_NO".into(), "SEQ".into()]] {
                    let sql = build_sampling_select_sql(
                        DatabaseType::Db2,
                        "ODS",
                        "LONSTS",
                        &["ACCT_NO".into(), "SEQ".into()],
                        &keys,
                        &strategy,
                        size,
                    );
                    assert!(!sql.contains(" LIMIT ") && !sql.contains(" OFFSET "), "{sql}");
                    assert!(sql.contains("FETCH FIRST"), "{sql}");
                    assert!(!sql.contains("FETCH FIRST 0"), "{sql}");
                    if matches!(strategy, SamplingStrategy::Random)
                        || (matches!(strategy, SamplingStrategy::Hybrid) && !keys.is_empty() && size >= 2)
                    {
                        assert!(sql.contains("ORDER BY RAND()"), "{sql}");
                    }
                    if !matches!(strategy, SamplingStrategy::Random) && !keys.is_empty() {
                        assert!(sql.contains("dbx_sample_branch"), "{sql}");
                    }
                }
            }
        }
    }

    #[test]
    fn full_compare_requires_exact_bounded_count_before_sync() {
        for count in [0, 365, 1000, 1017, 100_000] {
            assert_eq!(validate_full_compare_read(count, count as usize, 100_000), Ok(false));
        }
        assert_eq!(validate_full_compare_read(100_001, 100_000, 100_000), Ok(true));
        for (expected, actual) in [(19_877, 365), (1017, 1000), (1000, 1001), (100_001, 99_999)] {
            let error = validate_full_compare_read(expected, actual, 100_000).unwrap_err();
            assert!(error.contains("no synchronization plan was generated"));
        }
    }

    #[test]
    fn explicit_full_or_sample_mode_bypasses_default_row_count_thresholds() {
        let threshold = DegradationThreshold { sample_size: 4321, ..DegradationThreshold::default() };
        let sample_mode = DataCompareMode::Sample;
        for row_count in [10_000_001, 100_000_000, u64::MAX] {
            let level = selected_degradation_level(Some(&sample_mode), row_count, row_count, &threshold);
            assert_eq!(level, DegradationLevel::Sample);
            assert_eq!(selected_rows_read_budget(Some(&sample_mode), &level, &threshold), 4321);
        }

        let full_mode = DataCompareMode::Full;
        for row_count in [10_000_001, u64::MAX] {
            let level = selected_degradation_level(Some(&full_mode), row_count, row_count, &threshold);
            assert_eq!(level, DegradationLevel::Full);
            assert_eq!(selected_rows_read_budget(Some(&full_mode), &level, &threshold), usize::MAX);
        }
    }

    #[test]
    fn db2_10_1_and_tidb_mysql_pagination_keep_native_limit_syntax() {
        let columns = vec!["id".to_string(), "name".to_string()];
        let keys = vec!["id".to_string()];
        let db2_first = build_data_compare_select_sql(DatabaseType::Db2, "APP", "USERS", &columns, &keys, 1000, 0);
        let db2_second = build_data_compare_select_sql(DatabaseType::Db2, "APP", "USERS", &columns, &keys, 1000, 1000);
        assert!(db2_first.contains("FETCH FIRST 1000 ROWS ONLY"), "{db2_first}");
        assert!(db2_second.contains("ROW_NUMBER() OVER (ORDER BY \"id\" ASC)"), "{db2_second}");
        assert!(!db2_second.contains(" LIMIT ") && !db2_second.contains(" OFFSET "), "{db2_second}");

        // TiDB uses the MySQL wire profile in DBX.
        let tidb_first = build_data_compare_select_sql(DatabaseType::Mysql, "app", "users", &columns, &keys, 1000, 0);
        let tidb_second =
            build_data_compare_select_sql(DatabaseType::Mysql, "app", "users", &columns, &keys, 1000, 1000);
        assert!(tidb_first.ends_with("LIMIT 1000;"), "{tidb_first}");
        assert!(tidb_second.ends_with("LIMIT 1000 OFFSET 1000;"), "{tidb_second}");
    }

    #[test]
    fn builds_backend_table_select_sql_for_sqlserver_limit_syntax() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::SqlServer,
                "dbo",
                "users",
                &["id".to_string(), "name".to_string()],
                &["id".to_string()],
                50,
                0,
            ),
            "SELECT TOP (50) [id], [name] FROM [dbo].[users] ORDER BY [id] ASC"
        );
    }

    #[test]
    fn builds_backend_table_select_sql_for_teradata_top_and_row_number_pages() {
        // #14604: Teradata rejects `LIMIT`; bounded reads cap with `TOP n` and page
        // past the first batch through a `ROW_NUMBER()` derived table.
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Teradata,
                "sales",
                "orders",
                &["id".to_string(), "name".to_string()],
                &["id".to_string()],
                500,
                0,
            ),
            "SELECT TOP 500 \"id\", \"name\" FROM \"sales\".\"orders\" ORDER BY \"id\" ASC"
        );
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Teradata,
                "sales",
                "orders",
                &["id".to_string(), "name".to_string()],
                &["id".to_string()],
                500,
                500,
            ),
            "SELECT * FROM (SELECT \"id\", \"name\", ROW_NUMBER() OVER (ORDER BY \"id\" ASC) AS \"__dbx_row_num\" FROM \"sales\".\"orders\") \"dbx_page\" WHERE \"__dbx_row_num\" > 500 AND \"__dbx_row_num\" <= 1000 ORDER BY \"__dbx_row_num\""
        );
    }

    #[test]
    fn builds_backend_table_select_sql_for_firebird_rows_syntax() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Firebird,
                "ignored",
                "USERS",
                &["ID".to_string(), "NAME".to_string()],
                &["ID".to_string()],
                25,
                50,
            ),
            "SELECT \"ID\", \"NAME\" FROM \"USERS\" ORDER BY \"ID\" ASC ROWS 51 TO 75"
        );
    }

    #[test]
    fn builds_backend_table_select_sql_for_iris_offset_pages() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Iris,
                "APP",
                "USERS",
                &["ID".to_string(), "NAME".to_string()],
                &["ID".to_string()],
                25,
                50,
            ),
            "SELECT * FROM (SELECT TOP 75 ID, NAME FROM APP.USERS ORDER BY ID ASC) WHERE %VID > 50"
        );
    }

    #[test]
    fn builds_backend_table_select_sql_for_iris_first_page() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Iris,
                "SQLUser",
                "Users",
                &["ID".to_string(), "Name".to_string()],
                &["ID".to_string()],
                25,
                0,
            ),
            "SELECT TOP 25 ID, Name FROM SQLUser.Users ORDER BY ID ASC"
        );
    }

    #[test]
    fn builds_backend_table_select_sql_for_iris_delimited_names() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Iris,
                "My Schema",
                "User\"Events",
                &["Event ID".to_string(), "User\"Name".to_string()],
                &["Event ID".to_string(), "User\"Name".to_string()],
                25,
                50,
            ),
            "SELECT * FROM (SELECT TOP 75 \"Event ID\", \"User\"\"Name\" FROM \"My Schema\".\"User\"\"Events\" ORDER BY \"Event ID\" ASC, \"User\"\"Name\" ASC) WHERE %VID > 50"
        );
    }

    #[test]
    fn builds_backend_table_select_sql_for_jdbc_without_schema_qualification() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Jdbc,
                "APP",
                "USERS",
                &["ID".to_string()],
                &["ID".to_string()],
                25,
                0,
            ),
            "SELECT ID FROM USERS ORDER BY ID ASC;"
        );
    }

    #[test]
    fn builds_backend_table_select_sql_for_oceanbase_oracle_rownum_pages() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::OceanbaseOracle,
                "APP",
                "EVENTS",
                &["ID".to_string(), "NAME".to_string()],
                &["ID".to_string()],
                25,
                0,
            ),
            "SELECT \"ID\", \"NAME\" FROM (SELECT \"ID\", \"NAME\" FROM \"APP\".\"EVENTS\" ORDER BY \"ID\" ASC) WHERE ROWNUM <= 25"
        );
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::OceanbaseOracle,
                "APP",
                "EVENTS",
                &["ID".to_string(), "NAME".to_string()],
                &["ID".to_string()],
                25,
                50,
            ),
            "SELECT \"ID\", \"NAME\" FROM (SELECT dbx_inner.*, ROWNUM AS \"__dbx_row_num\" FROM (SELECT \"ID\", \"NAME\" FROM \"APP\".\"EVENTS\" ORDER BY \"ID\" ASC) dbx_inner WHERE ROWNUM <= 75) WHERE \"__dbx_row_num\" > 50"
        );
    }

    #[test]
    fn shared_sql_dialect_helpers_build_data_compare_table_sql() {
        use crate::sql_dialect::build_count_table_sql as build_shared_count_table_sql;

        assert_eq!(
            build_shared_count_table_sql(Some(DatabaseType::Postgres), Some("public"), "users"),
            "SELECT COUNT(*) AS row_count FROM \"public\".\"users\""
        );
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Oracle,
                "APP",
                "EVENTS",
                &["ID".to_string(), "NAME".to_string()],
                &["ID".to_string()],
                25,
                0,
            ),
            "SELECT \"ID\", \"NAME\" FROM (SELECT \"ID\", \"NAME\" FROM \"APP\".\"EVENTS\" ORDER BY \"ID\" ASC) WHERE ROWNUM <= 25"
        );
    }

    #[test]
    fn builds_backend_table_select_sql_for_oracle11g_rownum_offset_pages() {
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Oracle,
                "APP",
                "EVENTS",
                &["ID".to_string(), "NAME".to_string()],
                &["ID".to_string()],
                25,
                50,
            ),
            "SELECT \"ID\", \"NAME\" FROM (SELECT dbx_inner.*, ROWNUM AS \"__dbx_row_num\" FROM (SELECT \"ID\", \"NAME\" FROM \"APP\".\"EVENTS\" ORDER BY \"ID\" ASC) dbx_inner WHERE ROWNUM <= 75) WHERE \"__dbx_row_num\" > 50"
        );
    }

    #[test]
    fn builds_oracle_rownum_pages_with_composite_key_and_long_projection() {
        let columns = ["ID".to_string(), "TENANT_ID".to_string(), "NAME".to_string(), "CREATED_AT".to_string()];
        let key_columns = ["ID".to_string(), "TENANT_ID".to_string()];

        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Oracle,
                "APP",
                "EVENTS",
                &columns,
                &key_columns,
                25,
                0,
            ),
            "SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM (SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM \"APP\".\"EVENTS\" ORDER BY \"ID\" ASC, \"TENANT_ID\" ASC) WHERE ROWNUM <= 25"
        );
        assert_eq!(
            build_data_compare_select_sql(
                DatabaseType::Oracle,
                "APP",
                "EVENTS",
                &columns,
                &key_columns,
                25,
                50,
            ),
            "SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM (SELECT dbx_inner.*, ROWNUM AS \"__dbx_row_num\" FROM (SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM \"APP\".\"EVENTS\" ORDER BY \"ID\" ASC, \"TENANT_ID\" ASC) dbx_inner WHERE ROWNUM <= 75) WHERE \"__dbx_row_num\" > 50"
        );
    }

    #[test]
    fn builds_oracle_hybrid_sampling_sql_without_limit_or_as_alias() {
        let sql = build_sampling_select_sql(
            DatabaseType::Oracle,
            "APP",
            "EVENTS",
            &["ID".to_string(), "TENANT_ID".to_string(), "NAME".to_string(), "CREATED_AT".to_string()],
            &["ID".to_string(), "TENANT_ID".to_string()],
            &SamplingStrategy::Hybrid,
            10,
        );

        assert_eq!(
            sql,
            "SELECT dbx_sample.*, '0' AS dbx_sample_branch FROM (SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM (SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM \"APP\".\"EVENTS\" ORDER BY DBMS_RANDOM.VALUE) WHERE ROWNUM <= 5) dbx_sample UNION ALL SELECT dbx_sample.*, '1' AS dbx_sample_branch FROM (SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM (SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM \"APP\".\"EVENTS\" ORDER BY \"ID\" ASC, \"TENANT_ID\" ASC) WHERE ROWNUM <= 2) dbx_sample UNION ALL SELECT dbx_sample.*, '2' AS dbx_sample_branch FROM (SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM (SELECT \"ID\", \"TENANT_ID\", \"NAME\", \"CREATED_AT\" FROM \"APP\".\"EVENTS\" ORDER BY \"ID\" DESC, \"TENANT_ID\" DESC) WHERE ROWNUM <= 3) dbx_sample"
        );
        assert!(!sql.contains(" LIMIT "));
        assert!(!sql.contains(") AS "));
    }

    #[test]
    fn builds_oracle_family_hybrid_sampling_sql_with_rownum() {
        for database_type in [DatabaseType::Oracle, DatabaseType::OceanbaseOracle, DatabaseType::Dameng] {
            let sql = build_sampling_select_sql(
                database_type,
                "APP",
                "EVENTS",
                &["ID".to_string(), "TENANT_ID".to_string()],
                &["ID".to_string(), "TENANT_ID".to_string()],
                &SamplingStrategy::Hybrid,
                10,
            );

            assert!(!sql.contains(" LIMIT "), "{database_type:?}: {sql}");
            assert!(!sql.contains(") AS "), "{database_type:?}: {sql}");
            assert_eq!(sql.matches("ROWNUM <= ").count(), 3, "{database_type:?}: {sql}");
        }
    }

    #[test]
    fn builds_sqlserver_hybrid_sampling_sql_with_top_for_cross_database_source() {
        let sql = build_sampling_select_sql(
            DatabaseType::SqlServer,
            "dbo",
            "EVENTS",
            &["id".to_string(), "tenant_id".to_string(), "name".to_string()],
            &["id".to_string(), "tenant_id".to_string()],
            &SamplingStrategy::Hybrid,
            10,
        );

        assert!(sql.contains("TABLESAMPLE (5 ROWS)"));
        assert!(sql.contains(
            "SELECT TOP (2) [id], [tenant_id], [name] FROM [dbo].[EVENTS] ORDER BY [id] ASC, [tenant_id] ASC"
        ));
        assert!(sql.contains(
            "SELECT TOP (3) [id], [tenant_id], [name] FROM [dbo].[EVENTS] ORDER BY [id] DESC, [tenant_id] DESC"
        ));
        assert!(!sql.contains(" LIMIT "));
    }

    #[test]
    fn builds_gbase8s_hybrid_sampling_sql_with_first() {
        for database_type in [DatabaseType::Informix, DatabaseType::Gbase8s] {
            let sql = build_sampling_select_sql(
                database_type,
                "gbasedbt",
                "events",
                &["id".to_string(), "name".to_string()],
                &["id".to_string()],
                &SamplingStrategy::Hybrid,
                10,
            );

            assert!(sql.contains("SELECT FIRST 5 id, name FROM"));
            assert!(sql.contains("SELECT FIRST 2 id, name FROM"));
            assert!(sql.contains("SELECT FIRST 3 id, name FROM"));
            assert!(!sql.contains(" LIMIT "));
            assert!(!sql.contains("ORDER BY RAND()"));
        }
    }

    #[test]
    fn informix_sampling_uses_separate_top_level_first_queries_without_rand_or_subqueries() {
        let branches = build_informix_sampling_branch_queries(
            DatabaseType::Informix,
            "easymis",
            "crd_ht_jkht",
            &["htbh".to_string(), "status".to_string(), "first".to_string()],
            &["htbh".to_string()],
            &SamplingStrategy::Hybrid,
            10,
            "htbh IS NOT NULL",
        );
        assert_eq!(branches.len(), 3);
        assert_eq!(
            branches[0],
            (
                5,
                "SELECT FIRST 5 htbh, crd_ht_jkht.status, crd_ht_jkht.first FROM easymis.crd_ht_jkht WHERE htbh IS NOT NULL".to_string()
            )
        );
        assert_eq!(
            branches[1],
            (
                2,
                "SELECT FIRST 2 htbh, crd_ht_jkht.status, crd_ht_jkht.first FROM easymis.crd_ht_jkht WHERE htbh IS NOT NULL ORDER BY htbh ASC".to_string()
            )
        );
        assert_eq!(
            branches[2],
            (
                3,
                "SELECT FIRST 3 htbh, crd_ht_jkht.status, crd_ht_jkht.first FROM easymis.crd_ht_jkht WHERE htbh IS NOT NULL ORDER BY htbh DESC".to_string()
            )
        );
        for (_, sql) in &branches {
            assert!(!sql.contains("RAND()"), "{sql}");
            assert!(!sql.contains("UNION ALL"), "{sql}");
            assert!(!sql.contains("FROM (SELECT"), "{sql}");
        }
    }

    #[test]
    fn informix_full_compare_qualifies_keyword_columns_without_double_quotes() {
        let sql = build_filtered_data_compare_select_sql(
            DatabaseType::Informix,
            "easymis",
            "crd_ht_jkht",
            &["htbh".to_string(), "skip".to_string(), "desc".to_string(), "khh".to_string()],
            &["htbh".to_string()],
            10_000,
            0,
            "",
        );
        assert_eq!(
            sql,
            "SELECT FIRST 10000 htbh, crd_ht_jkht.skip, crd_ht_jkht.desc, khh FROM easymis.crd_ht_jkht ORDER BY htbh ASC"
        );
        assert!(!sql.contains('"'));
    }

    #[test]
    fn degradation_chain_full_for_small_table() {
        let threshold = DegradationThreshold::default();
        let mut chain = DegradationChain::new(threshold);
        let level = chain.decide(1000, 1000, None);
        assert_eq!(level, DegradationLevel::Full);
        assert_eq!(chain.event_count(), 1);
        let last = chain.last_event().unwrap();
        assert_eq!(last.decided_level, "full");
        assert!((last.sample_rate - 1.0).abs() < f64::EPSILON);
        assert!((last.confidence - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn degradation_chain_sample_for_large_table() {
        let threshold = DegradationThreshold::default();
        let mut chain = DegradationChain::new(threshold);
        let level = chain.decide(500_000, 500_000, None);
        assert_eq!(level, DegradationLevel::Sample);
        let last = chain.last_event().unwrap();
        assert_eq!(last.decided_level, "sample");
        assert!(last.sample_rate < 1.0);
        assert!(last.confidence >= 0.5);
    }

    #[test]
    fn degradation_chain_skip_for_huge_table() {
        let threshold = DegradationThreshold::default();
        let mut chain = DegradationChain::new(threshold);
        let level = chain.decide(20_000_000, 20_000_000, None);
        assert_eq!(level, DegradationLevel::SkipWithRisk);
        let last = chain.last_event().unwrap();
        assert_eq!(last.decided_level, "skip_with_risk");
        assert!((last.sample_rate - 0.0).abs() < f64::EPSILON);
        assert!((last.confidence - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn degradation_chain_records_multiple_events() {
        let threshold = DegradationThreshold::default();
        let mut chain = DegradationChain::new(threshold);
        chain.decide(1000, 1000, None);
        chain.decide(500_000, 500_000, None);
        chain.decide(20_000_000, 20_000_000, None);
        assert_eq!(chain.event_count(), 3);
    }

    #[test]
    fn degradation_chain_with_metrics_integration() {
        let threshold = DegradationThreshold::default();
        let mut chain = DegradationChain::new(threshold);
        let metrics = crate::risk_metrics::DegradationMetrics::new();

        chain.decide(1000, 1000, Some(&metrics));
        chain.decide(500_000, 500_000, Some(&metrics));
        chain.decide(20_000_000, 20_000_000, Some(&metrics));

        let snapshot = metrics.snapshot();
        let total = snapshot.iter().find(|e| e.name == "dbx_degradation_total").unwrap();
        assert_eq!(total.value, crate::risk_metrics::MetricValue::Counter(3));
    }

    #[test]
    fn degradation_chain_auto_chain_detection() {
        let threshold = DegradationThreshold::default();
        let mut chain = DegradationChain::new(threshold);
        let metrics = crate::risk_metrics::DegradationMetrics::new();

        chain.decide(20_000_000, 20_000_000, Some(&metrics));
        chain.decide(500_000, 500_000, Some(&metrics));

        let snapshot = metrics.snapshot();
        let up = snapshot.iter().find(|e| e.name == "dbx_auto_upgrade_total").unwrap();
        assert_eq!(up.value, crate::risk_metrics::MetricValue::Counter(1));
    }

    #[test]
    fn aligned_source_column_names_keep_source_case_in_positional_order() {
        let columns = vec!["SNID".to_string(), "NAME".to_string()];
        let source_columns = vec!["snid".to_string(), "name".to_string()];

        let aligned = aligned_source_column_names(&columns, Some(&source_columns));
        assert_eq!(aligned, source_columns);

        let fallback = aligned_source_column_names(&columns, None);
        assert_eq!(fallback, columns);

        let mismatched = aligned_source_column_names(&columns, Some(&vec!["snid".to_string()]));
        assert_eq!(mismatched, columns);
    }

    #[test]
    fn aligned_source_key_columns_map_keys_by_position() {
        let columns = vec!["SNID".to_string(), "NAME".to_string()];
        let source_columns = vec!["snid".to_string(), "name".to_string()];

        let keys = aligned_source_key_columns(&columns, &source_columns, &["NAME".to_string()]);
        assert_eq!(keys, vec!["name".to_string()]);

        let unknown = aligned_source_key_columns(&columns, &source_columns, &["missing".to_string()]);
        assert_eq!(unknown, vec!["missing".to_string()]);
    }

    #[test]
    fn where_condition_reaches_count_pages_and_all_sampling_strategies() {
        let condition = normalize_where_condition(Some("STATUS = 'A' OR STATUS = 'B'")).unwrap();
        let columns = vec!["ID".to_string(), "STATUS".to_string()];
        let keys = vec!["ID".to_string()];
        for database in [DatabaseType::Db2, DatabaseType::Mysql] {
            let filter = combine_compare_filters("ID IS NOT NULL", &condition);
            let count = build_filtered_compare_count_sql(database, "APP", "USERS", &filter);
            assert!(count.contains(&format!("WHERE {filter}")));
            for offset in [0, 1000, 2000] {
                let sql = build_filtered_data_compare_select_sql(
                    database, "APP", "USERS", &columns, &keys, 1000, offset, &filter,
                );
                assert!(sql.contains("ID IS NOT NULL"), "{sql}");
                assert!(sql.contains("STATUS = 'A' OR STATUS = 'B'"), "{sql}");
                if database == DatabaseType::Db2 {
                    assert!(!sql.contains("LIMIT ") && !sql.contains("OFFSET "), "{sql}");
                }
            }
            for strategy in [SamplingStrategy::Random, SamplingStrategy::ExtremeValues, SamplingStrategy::Hybrid] {
                let sql = build_filtered_sampling_select_sql(
                    database, "APP", "USERS", &columns, &keys, &strategy, 10, &filter,
                );
                assert!(sql.contains(&format!("WHERE {filter}")), "{sql}");
                if database == DatabaseType::Db2 {
                    assert!(!sql.contains("LIMIT ") && !sql.contains("OFFSET "), "{sql}");
                }
            }
        }
    }

    #[test]
    fn where_condition_bounds_single_and_batched_sync_updates_and_deletes() {
        for count in [1, 2] {
            let source = (1..=count).map(|id| vec![json!(id), json!("new")]).collect();
            let target = (1..=count * 2).map(|id| vec![json!(id), json!("old")]).collect();
            let result = compare_data_rows(CompareDataRowsOptions {
                ignored_columns: Vec::new(),
                numeric_tolerance_columns: Vec::new(),
                null_equals_empty: false,
                trim_strings: false,
                columns: vec!["ID".into(), "STATUS".into()],
                key_columns: vec!["ID".into()],
                source_rows: source,
                target_rows: target,
            })
            .unwrap();
            let mut table = DataCompareSyncPlanTableOptions {
                where_condition: Some("STATUS = 'old' OR STATUS IS NULL".into()),
                table_name: "USERS".into(),
                schema: Some("APP".into()),
                columns: vec!["ID".into(), "STATUS".into()],
                key_columns: vec!["ID".into()],
                column_info: vec![data_compare_column("ID", "INT"), data_compare_column("STATUS", "VARCHAR")],
                diff: result,
                database_type: Some(DatabaseType::Mysql),
                pre_sync_statements: vec![],
                sync_eligible: true,
            };
            let plan = build_data_compare_sync_plan(DataCompareSyncPlanOptions { tables: vec![table.clone()] });
            assert_eq!(plan.update_count, count);
            assert_eq!(plan.delete_count, count);
            assert!(!plan.sync_statements.is_empty());
            for sql in &plan.sync_statements {
                assert!(sql.contains("AND (STATUS = 'old' OR STATUS IS NULL)"), "{sql}");
            }
            table.where_condition = Some("ID > 0; DELETE FROM APP.USERS".into());
            let invalid = build_data_compare_sync_plan(DataCompareSyncPlanOptions { tables: vec![table] });
            assert!(invalid.sync_statements.is_empty());
            assert_eq!(invalid.statement_count, 0);
        }
    }

    #[test]
    fn where_condition_is_optional_for_existing_compare_requests() {
        let mut request = json!({
            "sourceConnectionId": "source", "sourceDatabase": "APP", "sourceSchema": "APP", "sourceTable": "USERS",
            "targetConnectionId": "target", "targetDatabase": "APP", "targetSchema": "APP", "targetTable": "USERS",
            "columns": ["ID"], "keyColumns": ["ID"]
        });
        let legacy: DataCompareFromTablesOptions = serde_json::from_value(request.clone()).unwrap();
        let missing: DataCompareMissingTargetOptions = serde_json::from_value(request.clone()).unwrap();
        assert!(legacy.where_condition.is_none());
        assert!(missing.where_condition.is_none());
        assert!(serde_json::to_value(&legacy).unwrap().get("whereCondition").is_none());
        request["whereCondition"] = json!("ID > 10");
        let filtered: DataCompareFromTablesOptions = serde_json::from_value(request.clone()).unwrap();
        let missing: DataCompareMissingTargetOptions = serde_json::from_value(request).unwrap();
        assert_eq!(filtered.where_condition.as_deref(), Some("ID > 10"));
        assert_eq!(missing.where_condition.as_deref(), Some("ID > 10"));
    }
}
