mod citations;
mod filter;
mod reference_query;
mod table;
mod website;

pub(crate) use table::published_ids;

use crate::{
    backends::record_xrefs::{MAX_SCAN_BYTES, RecordXrefs, id_prefix},
    error::{ToolError, ToolResult},
    limits::{MAX_BATCH, MAX_JSON_BYTES},
    output::{Envelope, complete},
    server::FlyBaseServer,
};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeSet,
    sync::{Arc, LazyLock},
};

const CONVERT: &str = "convert_records";
const FREQUENCIES: &str = "record_frequencies";
// These website menu choices were extracted for this release. A matching
// HTML release footer verifies the response; it cannot verify a new menu.
const WEBSITE_SELECTOR_RELEASE: &str = "FB2026_04";
const MAX_CONVERTED_IDS: usize = 100_000;
const MAX_CONVERSION_PAGE: usize = 500;
const MAX_FREQUENCY_PAGE: usize = 100;
const DEFAULT_PAGE: usize = 25;
const MAX_CATEGORY_BYTES: usize = 4096;
const EMPTY_CATEGORY: &str = "NULL";

#[derive(Deserialize, Serialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ConvertRecordsParams {
    /// Up to 500 exact FlyBase IDs from a single class. Pass only the selected records.
    pub ids: Option<Vec<String>>,
    /// Target FlyBase ID prefix, for example FBtr for transcripts or FBal for alleles.
    pub target_class: Option<String>,
    /// Optional source FlyBase ID prefix. In options mode, filter the available directions by this prefix.
    pub source_class: Option<String>,
    /// List supported source and target classes without converting records.
    pub list_options: Option<bool>,
    /// Zero-based offset in the sorted target ID set. Use next_offset to continue.
    pub offset: Option<usize>,
    /// Maximum target IDs per page, from 1 to 500 (default 25).
    pub limit: Option<usize>,
}

#[derive(Deserialize, Serialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct RecordFrequenciesParams {
    /// Up to 500 exact FlyBase IDs from a single class. Pass only the selected records.
    pub ids: Option<Vec<String>>,
    /// Exact field from list_options for the input class, for example LOCATION_ARM or GO_MOLECULAR_FUNCTION.
    pub field: Option<String>,
    /// Exact category key from an earlier frequency result. Supply it to page the related record IDs. NULL identifies the empty-field category.
    pub category: Option<String>,
    /// Optional input class prefix. In options mode, filter available fields by this prefix.
    pub record_class: Option<String>,
    /// List class-specific frequency fields without analyzing records.
    pub list_options: Option<bool>,
    /// Zero-based offset in categories, or in related IDs when category is given. Use next_offset to continue.
    pub offset: Option<usize>,
    /// Maximum categories or related IDs per page, from 1 to 100 (default 25).
    pub limit: Option<usize>,
}

#[derive(Serialize)]
struct Direction {
    source_class: &'static str,
    target_class: &'static str,
    label: &'static str,
}

#[derive(Serialize)]
struct FrequencyField {
    record_class: &'static str,
    field: &'static str,
    label: &'static str,
}

fn catalog_rows(
    data: &'static str,
) -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    data.lines().skip(1).map(|line| {
        let mut cells = line.splitn(3, '\t');
        (
            cells.next().expect("class column"),
            cells.next().expect("selector column"),
            cells.next().expect("label column"),
        )
    })
}

static DIRECTIONS: LazyLock<Vec<Direction>> = LazyLock::new(|| {
    catalog_rows(include_str!("../../data/hitlist_conversions.tsv"))
        .map(|(source_class, target_class, label)| Direction {
            source_class,
            target_class,
            label,
        })
        .collect()
});
static FIELDS: LazyLock<Vec<FrequencyField>> = LazyLock::new(|| {
    catalog_rows(include_str!("../../data/hitlist_frequency_fields.tsv"))
        .map(|(record_class, field, label)| FrequencyField {
            record_class,
            field,
            label,
        })
        .collect()
});

fn invalid(tool: &'static str, arg: &'static str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidInput {
        tool,
        arg,
        message: message.into(),
    }
}

fn limit_error(tool: &'static str, message: impl Into<String>) -> ToolError {
    ToolError::LimitExceeded {
        tool,
        message: message.into(),
    }
}

fn unavailable(tool: &'static str, message: impl Into<String>) -> ToolError {
    ToolError::BackendUnavailable {
        tool,
        message: message.into(),
    }
}

fn selected_class<'a>(
    tool: &'static str,
    ids: &'a [String],
    class_arg: &'static str,
    expected: Option<&str>,
) -> ToolResult<&'a str> {
    let first = ids
        .first()
        .ok_or_else(|| invalid(tool, "ids", "select at least one FlyBase record ID"))?;
    if ids.len() > MAX_BATCH {
        return Err(limit_error(
            tool,
            format!("select up to {MAX_BATCH} IDs per call"),
        ));
    }
    let bad_id = || invalid(tool, "ids", "use exact FlyBase IDs, such as FBgn0004647");
    let class = record_id_class(first).ok_or_else(bad_id)?;
    for id in &ids[1..] {
        if record_id_class(id).ok_or_else(bad_id)? != class {
            return Err(invalid(
                tool,
                "ids",
                "select records from one FlyBase class",
            ));
        }
    }
    if expected.is_some_and(|expected| expected != class) {
        return Err(invalid(
            tool,
            class_arg,
            "must match the class of the selected IDs",
        ));
    }
    Ok(class)
}

fn record_id_class(id: &str) -> Option<&str> {
    matches!(id.len(), 11 | 14).then(|| id_prefix(id)).flatten()
}

fn page_limit(tool: &'static str, limit: Option<usize>, max: usize) -> ToolResult<usize> {
    let limit = limit.unwrap_or(DEFAULT_PAGE);
    if !(1..=max).contains(&limit) {
        return Err(invalid(
            tool,
            "limit",
            format!("must be between 1 and {max}"),
        ));
    }
    Ok(limit)
}

fn page_start(tool: &'static str, offset: usize, total: usize) -> ToolResult<()> {
    if offset >= total && offset != 0 {
        return Err(invalid(
            tool,
            "offset",
            "must identify an item in the result",
        ));
    }
    Ok(())
}

fn with_paging(env: Envelope, offset: usize, count: usize, total: usize) -> Envelope {
    let next = offset + count;
    env.field("offset", json!(offset))
        .field("has_more", json!(next < total))
        .field("next_offset", json!((next < total).then_some(next)))
}

fn convert_from_catalogs(
    catalogs: &RecordXrefs,
    ids: &BTreeSet<String>,
    target: &str,
) -> ToolResult<Vec<String>> {
    let mut union = BTreeSet::new();
    let mut scan_budget = MAX_SCAN_BYTES;
    for id in ids {
        let converted = catalogs
            .conversion_targets(id, target, &mut scan_budget)
            .map_err(|error| {
                tracing::error!(tool = CONVERT, %error, "HitList catalog read failed");
                unavailable(
                    CONVERT,
                    "the release record conversion catalogs could not be read",
                )
            })?
            .ok_or_else(|| {
                limit_error(
                    CONVERT,
                    "conversion exceeds the catalog scan limit; select fewer IDs",
                )
            })?;
        union.extend(converted);
        if union.len() > MAX_CONVERTED_IDS {
            return Err(limit_error(
                CONVERT,
                "conversion returns too many distinct IDs; select fewer inputs",
            ));
        }
    }
    Ok(union.into_iter().collect())
}

#[tool_router(router = tool_router_hitlist, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "convert_records",
        description = "Convert a selected list of FlyBase records of one class into related records of another class, as in HitList Convert. For example, find the transcripts or alleles linked to selected genes, or the genes linked to selected alleles. Use list_options=true and optionally source_class to find allowed directions. Submit exact IDs and target_class. The result is a unique target ID set in FlyBase ID order, with total and next_offset. Pass the returned ids to batch_download for export or record_frequencies for analysis. Use batch_download mode=record_cross_references when you need links grouped by individual input record, and convert_coordinates for genome coordinates."
    )]
    pub async fn convert_records(
        &self,
        Parameters(params): Parameters<ConvertRecordsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = std::time::Instant::now();
        Ok(complete(
            CONVERT,
            started,
            self.convert_records_impl(params).await,
        ))
    }

    #[tool(
        name = "record_frequencies",
        description = "Count categories of a FlyBase HitList field across selected records of one class. Use list_options=true and optionally record_class for exact fields such as gene chromosome arm, Gene Ontology or InterPro domains, allele mutagen, or reference publication year. Supply field and the exact selected IDs. Category rows give counts, proportions of submitted IDs and an explicit empty-field category when present. Use next_offset to page categories. Resubmit the same IDs and field with the exact category key to page the website's related record IDs. Each distinct ID contributes at most once per category, while repeated submissions count in the denominator. Some fields use different website normalization for the count and related IDs. The website displays at most 200 categories."
    )]
    pub async fn record_frequencies(
        &self,
        Parameters(params): Parameters<RecordFrequenciesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = std::time::Instant::now();
        Ok(complete(
            FREQUENCIES,
            started,
            self.record_frequencies_impl(params).await,
        ))
    }
}

impl FlyBaseServer {
    async fn convert_records_impl(&self, p: ConvertRecordsParams) -> ToolResult<CallToolResult> {
        let release = &self.release;
        let env = Envelope::new(CONVERT, release);
        if p.list_options.unwrap_or(false) {
            let dirs: Vec<_> = DIRECTIONS
                .iter()
                .filter(|d| {
                    p.source_class
                        .as_deref()
                        .is_none_or(|source| d.source_class == source)
                })
                .map(|d| {
                    let available = if d.target_class == "FBst" {
                        release == WEBSITE_SELECTOR_RELEASE
                    } else {
                        self.record_xrefs.is_some()
                    };
                    json!({
                        "source_class": d.source_class,
                        "target_class": d.target_class,
                        "label": d.label,
                        "available": available,
                    })
                })
                .collect();
            if dirs.is_empty() {
                return Err(invalid(
                    CONVERT,
                    "source_class",
                    "this source class has no conversion options; omit source_class to list them all",
                ));
            }
            return Ok(env
                .summary("Available HitList conversion directions.")
                .field("website_selector_release", json!(WEBSITE_SELECTOR_RELEASE))
                .field("directions", json!(dirs))
                .finish());
        }
        let submitted = p.ids.unwrap_or_default();
        let source = selected_class(
            CONVERT,
            &submitted,
            "source_class",
            p.source_class.as_deref(),
        )?
        .to_owned();
        let target = p.target_class.as_deref().ok_or_else(|| {
            invalid(
                CONVERT,
                "target_class",
                "choose a target class from list_options=true",
            )
        })?;
        if !DIRECTIONS
            .iter()
            .any(|d| d.source_class == source && d.target_class == target)
        {
            return Err(invalid(
                CONVERT,
                "target_class",
                format!(
                    "unsupported HitList conversion for {source}; list_options=true with source_class shows its directions"
                ),
            ));
        }
        let ids: BTreeSet<_> = submitted.into_iter().collect();
        let unique_count = ids.len();
        let limit = page_limit(CONVERT, p.limit, MAX_CONVERSION_PAGE)?;
        let offset = p.offset.unwrap_or(0);
        let target_class = target.to_owned();
        let converted = if target == "FBst" {
            if release != WEBSITE_SELECTOR_RELEASE {
                return Err(unavailable(
                    CONVERT,
                    "website stock conversion is unavailable for this release",
                ));
            }
            website::convert_stocks(release, &ids, &self.limits).await?
        } else {
            let catalogs = self.record_xrefs.clone().ok_or_else(|| {
                unavailable(
                    CONVERT,
                    "the release record conversion catalogs are unavailable",
                )
            })?;
            let permit = self.limits.heavy(CONVERT).await?;
            tokio::task::spawn_blocking(move || {
                // Hold the admission permit while catalog I/O continues after a disconnect.
                let _permit = permit;
                convert_from_catalogs(&catalogs, &ids, &target_class).map(Arc::new)
            })
            .await
            .map_err(|error| {
                tracing::error!(tool = CONVERT, %error, "HitList conversion worker failed");
                unavailable(
                    CONVERT,
                    "the release record conversion catalogs could not be read",
                )
            })??
        };
        let total = converted.len();
        page_start(CONVERT, offset, total)?;
        let page: Vec<_> = converted.iter().skip(offset).take(limit).collect();
        let env = env
            .summary(format!("Found {total} related {target} record(s)."))
            .field("source_class", json!(source))
            .field("target_class", json!(target))
            .field("selected_count", json!(unique_count))
            .field("total", json!(total))
            .field("ids", json!(page));
        Ok(with_paging(env, offset, page.len(), total).finish())
    }

    async fn record_frequencies_impl(
        &self,
        p: RecordFrequenciesParams,
    ) -> ToolResult<CallToolResult> {
        let release = &self.release;
        let env = Envelope::new(FREQUENCIES, release);
        if p.list_options.unwrap_or(false) {
            let fields: Vec<_> = FIELDS
                .iter()
                .filter(|f| {
                    p.record_class
                        .as_deref()
                        .is_none_or(|class| f.record_class == class)
                })
                .collect();
            if fields.is_empty() {
                return Err(invalid(
                    FREQUENCIES,
                    "record_class",
                    "this class has no frequency fields; omit record_class to list them all",
                ));
            }
            return Ok(env
                .summary("Choose a frequency field for your selected record class.")
                .field("available", json!(release == WEBSITE_SELECTOR_RELEASE))
                .field("website_selector_release", json!(WEBSITE_SELECTOR_RELEASE))
                .field("fields", json!(fields))
                .finish());
        }
        let ids = p.ids.unwrap_or_default();
        let class = selected_class(FREQUENCIES, &ids, "record_class", p.record_class.as_deref())?;
        let field = p.field.as_deref().and_then(|key| {
            FIELDS.iter().find(|f| f.record_class == class && f.field == key)
        }).ok_or_else(|| invalid(
            FREQUENCIES,
            "field",
            format!("choose a supported field for {class}; use list_options=true with record_class"),
        ))?;
        let limit = page_limit(FREQUENCIES, p.limit, MAX_FREQUENCY_PAGE)?;
        let offset = p.offset.unwrap_or(0);
        if p.category
            .as_ref()
            .is_some_and(|s| s.len() > MAX_CATEGORY_BYTES)
        {
            return Err(invalid(
                FREQUENCIES,
                "category",
                "category key is too large",
            ));
        }
        if release != WEBSITE_SELECTOR_RELEASE {
            return Err(unavailable(
                FREQUENCIES,
                "website frequency fields are unavailable for this release",
            ));
        }
        let _permit = self.limits.website(FREQUENCIES).await?;
        let unique_count = ids.iter().collect::<BTreeSet<_>>().len();
        let env = env
            .field("record_class", json!(class))
            .field("field", json!(field.field))
            .field("field_label", json!(field.label))
            .field("selected_count", json!(ids.len()))
            .field("unique_selected_count", json!(unique_count));
        if let Some(category) = &p.category {
            let members = website::frequency_members(release, &ids, field, category).await?;
            let total = members.len();
            page_start(FREQUENCIES, offset, total)?;
            let page: Vec<_> = members.into_iter().skip(offset).take(limit).collect();
            let env = env
                .summary(format!(
                    "Found {total} selected record(s) in the website refinement."
                ))
                .field("category", json!(category))
                .field("total", json!(total))
                .field("ids", json!(page));
            return Ok(with_paging(env, offset, page.len(), total).finish());
        }
        let frequencies = website::frequencies(release, &ids, field).await?;
        let total = frequencies.categories.len();
        page_start(FREQUENCIES, offset, total)?;
        let mut bytes = 4096; // Fixed fields, paging metadata, and the envelope.
        let page: Vec<_> = frequencies
            .categories
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|category| {
                let prop =
                    ((category.count as f64 / ids.len() as f64) * 10_000.0).round() / 10_000.0;
                let mut obj = serde_json::Map::new();
                obj.insert("category".into(), json!(category.key));
                if category.key == EMPTY_CATEGORY {
                    obj.insert("empty".into(), json!(true));
                }
                obj.insert("count".into(), json!(category.count));
                obj.insert("proportion".into(), json!(prop));
                serde_json::Value::Object(obj)
            })
            .take_while(|row| {
                bytes += row.to_string().len() + 1;
                bytes <= MAX_JSON_BYTES
            })
            .collect();
        if page.is_empty() && offset < total {
            return Err(limit_error(
                FREQUENCIES,
                "category exceeds the response size limit",
            ));
        }
        let summary = if frequencies.total_categories == total {
            format!("Found {total} category or categories.")
        } else {
            format!(
                "Found {} categories. The website displays {total}.",
                frequencies.total_categories
            )
        };
        let env = env
            .summary(summary)
            .field("total_categories", json!(frequencies.total_categories))
            .field("available_categories", json!(total))
            .field("categories", json!(page));
        Ok(with_paging(env, offset, page.len(), total).finish())
    }
}
