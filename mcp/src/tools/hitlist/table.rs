use super::{
    invalid, limit_error, page_limit, page_start, record_id_class, unavailable, with_paging,
};
use crate::{
    backends::website,
    error::ToolResult,
    limits::{MAX_BATCH, MAX_JSON_BYTES},
    output::{Envelope, complete},
    server::FlyBaseServer,
};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::LazyLock,
};

const TOOL: &str = "hitlist_table";
const CATALOG_RELEASE: &str = "FB2026_04";
const FETCH: &str = "https://flybase.org/api/hitlist/fetch/";
const SORT: &str = "https://flybase.org/api/hitlist/sort/";
const UPSTREAM_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGE: usize = 100;
const GENERIC_CLASS: &str = "FBxx";

#[derive(Deserialize, Serialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct HitListTableParams {
    /// Up to 500 selected, current FlyBase record or ontology IDs. A mixed selection defaults to generic fields.
    pub ids: Option<Vec<String>>,
    /// Optional view class from list_options, such as FBgn, FBal, FBrf, or CVterm. FBxx selects generic fields.
    pub record_class: Option<String>,
    /// Displayed table fields (default) or expanded record fields.
    pub view: Option<HitListView>,
    /// Exact field names from list_options for the chosen view and class. Omit for all offered fields.
    pub fields: Option<Vec<String>>,
    /// Table column to sort by, picked from the sortable options. Omit to preserve supplied order.
    pub sort_field: Option<String>,
    /// ASC or DESC for the sort field. Default ASC.
    pub sort_order: Option<SortOrder>,
    /// List supported table classes, or add record_class to list the columns and sort options.
    pub list_options: Option<bool>,
    /// Zero-based offset in the selected table. Pass next_offset with the same inputs and options.
    pub offset: Option<usize>,
    /// Rows per page, from 1 to 100 (default 25).
    pub limit: Option<usize>,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HitListView {
    #[default]
    Table,
    Expanded,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum SortOrder {
    #[default]
    Asc,
    Desc,
}

impl SortOrder {
    fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "ASC",
            Self::Desc => "DESC",
        }
    }
}

#[derive(Serialize)]
struct Column {
    field: &'static str,
    label: &'static str,
    sortable: bool,
}

type ViewCatalog = BTreeMap<&'static str, Vec<Column>>;

fn read_catalog(source: &'static str) -> ViewCatalog {
    let mut tables = ViewCatalog::new();
    for line in source.lines().skip(1) {
        let mut cells = line.split('\t');
        let class = cells.next().expect("table class");
        tables.entry(class).or_default().push(Column {
            field: cells.next().expect("table field"),
            label: cells.next().expect("table label"),
            sortable: cells.next().expect("table sort flag") == "true",
        });
    }
    tables
}

static TABLE_FIELDS: LazyLock<ViewCatalog> =
    LazyLock::new(|| read_catalog(include_str!("../../../data/hitlist_table_fields.tsv")));
static EXPANDED_FIELDS: LazyLock<ViewCatalog> =
    LazyLock::new(|| read_catalog(include_str!("../../../data/hitlist_expanded_fields.tsv")));

fn catalog(view: HitListView) -> &'static ViewCatalog {
    match view {
        HitListView::Table => &TABLE_FIELDS,
        HitListView::Expanded => &EXPANDED_FIELDS,
    }
}

fn table_options(catalog: &'static ViewCatalog, class: &str) -> ToolResult<&'static [Column]> {
    catalog.get(class).map(Vec::as_slice).ok_or_else(|| {
        invalid(
            TOOL,
            "record_class",
            "choose a supported record class with list_options=true for this view",
        )
    })
}

pub(super) fn source_class(id: &str) -> Option<&str> {
    if let Some(class) = record_id_class(id) {
        return Some(class);
    }
    let (namespace, number) = id.split_once(':')?;
    (matches!(
        namespace,
        "CHEBI" | "DOID" | "GO" | "MI" | "SO" | "FBcv" | "FBsv" | "FBdv" | "FBbt" | "FBbi" | "FBmi"
    ) && (1..=10).contains(&number.len())
        && number.bytes().all(|byte| byte.is_ascii_digit()))
    .then_some(namespace)
}

fn view_class(class: &str) -> &str {
    match class {
        "FBmc" | "FBms" => "FBtp",
        "CHEBI" | "DOID" | "GO" | "MI" | "SO" | "FBcv" | "FBsv" | "FBdv" | "FBbt" | "FBmi" => {
            "CVterm"
        }
        _ => class,
    }
}

fn choose_class(catalog: &ViewCatalog, ids: &[String], requested: Option<&str>) -> String {
    if let Some(class) = requested {
        return view_class(class).to_owned();
    }
    let first = source_class(&ids[0]).expect("validated input ID");
    let class = view_class(first);
    if catalog.contains_key(class) && ids.iter().all(|id| source_class(id) == Some(first)) {
        class.to_owned()
    } else {
        GENERIC_CLASS.to_owned()
    }
}

fn select_ids(input: Vec<String>) -> ToolResult<Vec<String>> {
    if input.is_empty() {
        return Err(invalid(TOOL, "ids", "select at least one FlyBase ID"));
    }
    if input.len() > MAX_BATCH {
        return Err(limit_error(
            TOOL,
            format!("select up to {MAX_BATCH} IDs per call"),
        ));
    }
    if input.iter().any(|id| source_class(id).is_none()) {
        return Err(invalid(
            TOOL,
            "ids",
            "use exact FlyBase or ontology IDs, such as FBgn0004647 or GO:0007219",
        ));
    }
    // The HitList fetch and sort API keeps the last occurrence of an ID.
    let mut seen = HashSet::new();
    let mut ids: Vec<_> = input
        .into_iter()
        .rev()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    ids.reverse();
    Ok(ids)
}

#[derive(Deserialize)]
struct WebResult<T> {
    resultset: WebResultSet<T>,
}

#[derive(Deserialize)]
struct WebResultSet<T> {
    api_version: String,
    data_provider: String,
    data_version: String,
    result: Vec<T>,
}

fn parse_result<T: DeserializeOwned>(
    tool: &'static str,
    body: &str,
    release: &str,
) -> ToolResult<Vec<T>> {
    let report: WebResult<T> = serde_json::from_str(body)
        .map_err(|_| unavailable(tool, "website returned an unexpected HitList API result"))?;
    let result = report.resultset;
    if result.api_version != "1.0"
        || result.data_provider != "FlyBase"
        || result.data_version != release
    {
        return Err(unavailable(
            tool,
            "could not verify the FlyBase HitList API release",
        ));
    }
    Ok(result.result)
}

async fn native<T: DeserializeOwned>(
    tool: &'static str,
    url: &str,
    release: &str,
    fields: &[(&str, &str)],
) -> ToolResult<Vec<T>> {
    let response = website::client(tool)?
        .post(url)
        .form(fields)
        .send()
        .await
        .map_err(|_| unavailable(tool, "website HitList request failed; try again shortly"))?;
    if response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
        return Err(limit_error(
            tool,
            "website HitList response is too large; request fewer records",
        ));
    }
    if !response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(';').next() == Some("application/json"))
    {
        return Err(unavailable(
            tool,
            "website did not return a HitList API result",
        ));
    }
    let body = website::body(tool, response, UPSTREAM_BYTES).await?;
    parse_result(tool, &body, release)
}

#[derive(Deserialize)]
struct SortResult {
    field: String,
    order: SortOrder,
    ids: Vec<String>,
}

struct SortedSelection {
    ids: Vec<String>,
    found: usize,
}

async fn sort(
    release: &str,
    ids: &[String],
    field: &str,
    order: SortOrder,
) -> ToolResult<SortedSelection> {
    let input = ids.join(",");
    let response: Vec<SortResult> = native(
        TOOL,
        SORT,
        release,
        &[("ids", &input), ("field", field), ("order", order.as_str())],
    )
    .await?;
    let [result] = response
        .try_into()
        .map_err(|_| unavailable(TOOL, "unexpected website sort result"))?;
    validate_sort(result, ids, field, order)
}

fn validate_sort(
    result: SortResult,
    ids: &[String],
    field: &str,
    order: SortOrder,
) -> ToolResult<SortedSelection> {
    let bad = || unavailable(TOOL, "unexpected website sort result");
    // The native sort echoes "id" when none of the requested records exist.
    let empty_fallback = result.ids.is_empty() && result.field == "id";
    if result.order != order || (result.field != field && !empty_fallback) {
        return Err(bad());
    }
    let allowed: HashSet<_> = ids.iter().map(String::as_str).collect();
    let mut returned = HashSet::new();
    if result
        .ids
        .iter()
        .any(|id| !allowed.contains(id.as_str()) || !returned.insert(id.as_str()))
    {
        return Err(bad());
    }
    let missing = ids
        .iter()
        .filter(|id| !returned.contains(id.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    Ok(SortedSelection {
        found: result.ids.len(),
        ids: result.ids.into_iter().chain(missing).collect(),
    })
}

async fn fetch(
    tool: &'static str,
    release: &str,
    ids: &[String],
    fields: &[&str],
) -> ToolResult<BTreeMap<String, Map<String, Value>>> {
    let input = ids.join(",");
    let response = native(tool, FETCH, release, &[("ids", &input)]).await?;
    project_rows(tool, response, ids, fields)
}

pub(crate) async fn published_ids(
    tool: &'static str,
    release: &str,
    ids: &[String],
) -> ToolResult<HashSet<String>> {
    Ok(fetch(tool, release, ids, &[]).await?.into_keys().collect())
}

fn project_rows(
    tool: &'static str,
    response: Vec<Map<String, Value>>,
    ids: &[String],
    fields: &[&str],
) -> ToolResult<BTreeMap<String, Map<String, Value>>> {
    let allowed: HashSet<_> = ids.iter().map(String::as_str).collect();
    let mut rows = BTreeMap::new();
    let bad = || unavailable(tool, "website returned unexpected HitList row identifiers");
    for mut row in response {
        let id = row
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| allowed.contains(id))
            .ok_or_else(bad)?
            .to_owned();
        let projected = fields
            .iter()
            .filter(|&&field| field != "id")
            .filter_map(|&field| {
                let v = row.remove(field)?;
                if v.is_null()
                    || v.as_str().is_some_and(str::is_empty)
                    || v.as_array().is_some_and(Vec::is_empty)
                {
                    None
                } else {
                    Some((field.to_owned(), v))
                }
            })
            .collect();
        if rows.insert(id, projected).is_some() {
            return Err(bad());
        }
    }
    Ok(rows)
}

fn table_page(
    ids: &[String],
    mut data: BTreeMap<String, Map<String, Value>>,
    found_prefix: Option<usize>,
) -> ToolResult<Vec<Value>> {
    if found_prefix.is_some_and(|prefix| {
        ids.iter()
            .enumerate()
            .any(|(at, id)| (at < prefix) != data.contains_key(id))
    }) {
        return Err(unavailable(
            TOOL,
            "website sort and fetch returned different records",
        ));
    }
    let mut bytes = 4096; // Allow for the envelope, fixed selectors and paging metadata.
    let mut page = Vec::new();
    for id in ids {
        let row = json!({"id":id, "values":data.remove(id)});
        bytes += row.to_string().len() + 1;
        if bytes > MAX_JSON_BYTES {
            if page.is_empty() {
                return Err(limit_error(
                    TOOL,
                    "a table row exceeds the page limit; request fewer columns",
                ));
            }
            break;
        }
        page.push(row);
    }
    Ok(page)
}

#[tool_router(router = tool_router_hitlist_table, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "hitlist_table",
        description = "Read native FlyBase HitList values for selected record or ontology IDs. Use list_options=true, view=table or expanded, and optionally record_class to find exact class-specific fields. Table view includes supported sort columns; expanded view exposes related records, annotations, and counts; FBxx uses generic fields for mixed selections. Keeps input order unless sort_field is set (unavailable IDs last). A null values object identifies a missing ID; empty/null cells are omitted from found records. Page with next_offset."
    )]
    pub async fn hitlist_table(
        &self,
        Parameters(p): Parameters<HitListTableParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = std::time::Instant::now();
        Ok(complete(TOOL, started, self.hitlist_table_impl(p).await))
    }
}

impl FlyBaseServer {
    async fn hitlist_table_impl(&self, p: HitListTableParams) -> ToolResult<CallToolResult> {
        let release = &self.release;
        let view = p.view.unwrap_or_default();
        let catalog = catalog(view);
        let env = Envelope::new(TOOL, release).field("view", json!(view));
        if p.list_options.unwrap_or(false) {
            let env = env.field("available", json!(release == CATALOG_RELEASE));
            return Ok(match p.record_class.as_deref().map(view_class) {
                Some(class) => env
                    .field("record_class", json!(class))
                    .field("columns", json!(table_options(catalog, class)?))
                    .summary("Choose fields for the selected HitList view."),
                None => env
                    .field("record_classes", json!(catalog.keys().collect::<Vec<_>>()))
                    .summary("Choose a record class to list its HitList fields."),
            }
            .finish());
        }
        let mut ids = select_ids(p.ids.unwrap_or_default())?;
        let class = choose_class(catalog, &ids, p.record_class.as_deref());
        let options = table_options(catalog, &class)?;
        if class != GENERIC_CLASS
            && ids
                .iter()
                .any(|id| source_class(id).map(view_class) != Some(class.as_str()))
        {
            return Err(invalid(
                TOOL,
                "record_class",
                "use the matching input class or FBxx for mixed IDs",
            ));
        }
        let mut seen_fields = HashSet::new();
        let fields: Vec<_> = match p.fields.as_ref() {
            None => options.iter().map(|column| column.field).collect(),
            Some(fields) => {
                if fields.is_empty()
                    || fields.iter().any(|field| {
                        !options.iter().any(|column| column.field == field)
                            || !seen_fields.insert(field)
                    })
                {
                    return Err(invalid(
                        TOOL,
                        "fields",
                        "choose distinct columns for the selected table",
                    ));
                }
                fields.iter().map(String::as_str).collect()
            }
        };
        let order = p.sort_order.unwrap_or_default();
        if let Some(field) = &p.sort_field {
            if !options
                .iter()
                .any(|column| column.field == field && column.sortable)
            {
                return Err(invalid(
                    TOOL,
                    "sort_field",
                    "choose a sortable column for the selected table",
                ));
            }
        } else if p.sort_order.is_some() {
            return Err(invalid(TOOL, "sort_order", "requires sort_field"));
        }
        let offset = p.offset.unwrap_or(0);
        let limit = page_limit(TOOL, p.limit, MAX_PAGE)?;
        let total = ids.len();
        page_start(TOOL, offset, total)?;
        if release != CATALOG_RELEASE {
            return Err(unavailable(
                TOOL,
                "website HitList columns are unavailable for this release",
            ));
        }
        let _permit = self.limits.website(TOOL).await?;
        let found_prefix = if let Some(field) = &p.sort_field {
            let sorted = sort(release, &ids, field, order).await?;
            ids = sorted.ids;
            Some(sorted.found.saturating_sub(offset))
        } else {
            None
        };
        let requested = &ids[offset..(offset + limit).min(total)];
        let page = table_page(
            requested,
            fetch(TOOL, release, requested, &fields).await?,
            found_prefix,
        )?;
        let env = env
            .summary(format!("Returned {} selected HitList row(s).", page.len()))
            .field("record_class", json!(class))
            .field("fields", json!(fields))
            .field("sort_field", json!(p.sort_field))
            .field("sort_order", json!(p.sort_field.is_some().then_some(order)))
            .field("total", json!(total))
            .field("rows", json!(page));
        Ok(with_paging(env, offset, page.len(), total).finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids() -> Vec<String> {
        ["FBgn0004647", "FBgn0284084", "FBgn9999999", "FBgn0004647"]
            .map(str::to_owned)
            .to_vec()
    }

    #[test]
    fn current_release_and_native_cells_are_required() {
        let response = format!(
            r#"{{"resultset":{{"api_version":"1.0","data_provider":"FlyBase","data_version":"{CATALOG_RELEASE}","result":[{{"id":"FBgn0004647","symbol":"N","location":"","num_stocks":172,"extra":[{{"secret":false}}]}}]}}}}"#
        );
        assert!(parse_result::<Map<String, Value>>(TOOL, &response, "FB9999_01").is_err());
        let data = parse_result(TOOL, &response, CATALOG_RELEASE).unwrap();
        let chosen = vec!["FBgn0004647".into(), "FBgn9999999".into()];
        let data =
            project_rows(TOOL, data, &chosen, &["location", "num_stocks", "cytology"]).unwrap();
        let page = table_page(&chosen, data, Some(1)).unwrap();
        assert_eq!(
            page,
            json!([
                {"id":"FBgn0004647","values":{"num_stocks":172}},
                {"id":"FBgn9999999","values":null}
            ])
            .as_array()
            .unwrap()
            .clone()
        );
    }

    #[test]
    fn sort_retains_native_ties_and_puts_unknown_ids_last() {
        let ids = select_ids(ids()).unwrap();
        assert_eq!(ids, ["FBgn0284084", "FBgn9999999", "FBgn0004647"]);
        let sort = SortResult {
            field: "cytology".into(),
            order: SortOrder::Desc,
            ids: vec!["FBgn0004647".into(), "FBgn0284084".into()],
        };
        assert_eq!(
            validate_sort(sort, &ids, "cytology", SortOrder::Desc)
                .unwrap()
                .ids,
            ["FBgn0004647", "FBgn0284084", "FBgn9999999",]
        );
    }

    #[test]
    fn empty_sort_only_accepts_the_native_fallback_field() {
        let ids = ids();
        let empty = |field: &str| SortResult {
            field: field.into(),
            order: SortOrder::Asc,
            ids: vec![],
        };
        assert!(validate_sort(empty("unexpected"), &ids, "num_stocks", SortOrder::Asc).is_err());
        let missing = validate_sort(empty("id"), &ids, "num_stocks", SortOrder::Asc).unwrap();
        assert_eq!(missing.found, 0);
        assert_eq!(missing.ids, ids);
    }

    #[test]
    fn sorted_pages_reject_changed_membership() {
        let ids = vec![String::from("FBgn0004647"), "FBgn0284084".into()];
        let only_second_found = BTreeMap::from([(ids[1].clone(), Map::new())]);
        assert!(table_page(&ids, only_second_found, Some(1)).is_err());
        let both_found = ids.iter().map(|id| (id.clone(), Map::new())).collect();
        assert!(table_page(&ids, both_found, Some(1)).is_err());

        let ids = vec![
            String::from("FBgn0004647"),
            "FBgn0284084".into(),
            "FBgn0000055".into(),
        ];
        let mut all_found = ids
            .iter()
            .map(|id| (id.clone(), Map::new()))
            .collect::<BTreeMap<_, _>>();
        all_found
            .get_mut(&ids[1])
            .unwrap()
            .insert("name".into(), json!("x".repeat(MAX_JSON_BYTES)));
        assert!(table_page(&ids, all_found, Some(2)).is_err());
    }

    #[test]
    fn view_classes_cover_terms_and_construct_aliases() {
        let table = catalog(HitListView::Table);
        let class = |ids: &[&str], requested| {
            let ids = select_ids(ids.iter().map(|id| id.to_string()).collect()).unwrap();
            choose_class(table, &ids, requested)
        };
        assert_eq!(class(&["GO:0007219"], None), "CVterm");
        assert_eq!(class(&["FBbi:00000009"], None), "FBxx");
        assert_eq!(class(&["GO:0007219", "FBbt:00004729"], None), "FBxx");
        assert_eq!(class(&["FBms0000011"], None), "FBtp");
        assert_eq!(class(&["FBmc0000001", "FBms0000011"], Some("FBtp")), "FBtp");
        assert!(
            table_options(catalog(HitListView::Expanded), "FBpp")
                .unwrap()
                .iter()
                .any(|f| f.field == "domains" && !f.sortable)
        );
    }
}
