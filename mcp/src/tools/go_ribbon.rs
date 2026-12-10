use crate::{
    backends::website::{self, unavailable},
    error::{ToolError, ToolResult},
    limits::{Limits, MAX_JSON_BYTES},
    output::{Envelope, complete},
    server::FlyBaseServer,
    tools::resolve::{looks_like_fb_id, normalize_fb_prefix, resolve_ids, resolve_symbols_batch},
};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, LazyLock},
    time::Duration,
};

const TOOL: &str = "go_ribbon";
const URL: &str = "https://flybase.org/cgi-bin/getRibbonJSON_agr-like.pl";
const MAX_IDS: usize = 100;
const MAX_WEBSITE_BYTES: usize = 4 * 1024 * 1024;
const ASPECTS: [(&str, &str); 3] = [
    ("GO:0003674", "molecular_function"),
    ("GO:0008150", "biological_process"),
    ("GO:0005575", "cellular_component"),
];

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoRibbonParams {
    /// 1–100 FlyBase gene IDs (FBgn) or unambiguous Dmel gene symbols, synonyms, or CG/CR annotation IDs.
    #[schemars(length(min = 1, max = 100))]
    pub ids: Vec<String>,
    /// Unique genes to skip (follow next_offset with the same ids).
    #[schemars(range(max = 100))]
    pub offset: Option<usize>,
    /// Max genes per page (default 10, max 100).
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<usize>,
}

#[derive(Deserialize)]
struct NativeRibbon {
    api_version: String,
    data_provider: String,
    data_version: String,
    categories: Vec<Category>,
    subjects: Option<Vec<Subject>>,
    error: Option<String>,
}

struct Ribbon {
    categories: Vec<Category>,
    subjects: Vec<Subject>,
    response_bytes: usize,
}

#[derive(Deserialize, Serialize)]
struct Category {
    id: String,
    label: String,
    groups: Vec<Group>,
}

#[derive(Deserialize, Serialize)]
struct Group {
    id: String,
    label: String,
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize, Serialize)]
struct Subject {
    id: String,
    label: String,
    groups: BTreeMap<String, Cell>,
}

#[derive(Deserialize, Serialize)]
struct Cell {
    #[serde(rename = "ALL")]
    all: AnnotationSummary,
}

#[derive(Deserialize, Serialize)]
struct AnnotationSummary {
    nb_classes: u32,
    nb_annotations: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    terms: Option<Vec<Option<String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    termnames: Option<Vec<Option<String>>>,
}

impl AnnotationSummary {
    fn is_valid(&self) -> bool {
        match (&self.terms, &self.termnames) {
            (None, None) => self.nb_classes == 0 && self.nb_annotations == 0,
            (Some(terms), Some(names)) => {
                self.nb_classes == 1 && !terms.is_empty() && terms.len() == names.len()
            }
            _ => false,
        }
    }
}

fn invalid(arg: &'static str, message: &str) -> ToolError {
    ToolError::InvalidInput {
        tool: TOOL,
        arg,
        message: message.into(),
    }
}

fn bad_response() -> ToolError {
    unavailable(TOOL, "FlyBase returned an unexpected GO ribbon response")
}

fn selection(ids: Vec<String>) -> ToolResult<Vec<String>> {
    if ids.is_empty() || ids.len() > MAX_IDS {
        return Err(invalid("ids", "choose between 1 and 100 FlyBase gene IDs"));
    }
    if ids.iter().any(|id| {
        !id.strip_prefix("FBgn")
            .is_some_and(|digits| digits.len() == 7 && digits.bytes().all(|b| b.is_ascii_digit()))
    }) {
        return Err(invalid(
            "ids",
            "each ID must be FBgn followed by seven digits",
        ));
    }
    let mut seen = HashSet::new();
    Ok(ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect())
}

fn missing_gene<'a>(message: &'a str, ids: &[String]) -> Option<&'a str> {
    let (aspect, id) = message
        .strip_prefix("ERROR: /go/")?
        .strip_suffix(" is not in ribbon data")?
        .split_once('/')?;
    (ASPECTS.iter().any(|&(_, key)| key == aspect) && ids.iter().any(|input| input == id))
        .then_some(id)
}

fn parse_ribbon(body: &str, release: &str, ids: &[String]) -> ToolResult<Ribbon> {
    let native: NativeRibbon = serde_json::from_str(body).map_err(|_| bad_response())?;
    if native.data_version != release
        || native.data_provider != "FlyBase"
        || native.api_version != "1.0"
    {
        return Err(unavailable(
            TOOL,
            "could not verify the FlyBase GO ribbon release",
        ));
    }
    if let Some(error) = native.error {
        if native.subjects.is_none()
            && let Some(id) = missing_gene(&error, ids)
        {
            return Err(ToolError::NotFound {
                tool: TOOL,
                message: format!(
                    "{id} is absent from the FlyBase GO ribbon index; check the FlyBase gene ID"
                ),
            });
        }
        return Err(bad_response());
    }
    let subjects = native.subjects.ok_or_else(bad_response)?;
    let mut groups = HashSet::new();
    if !native
        .categories
        .iter()
        .map(|category| category.id.as_str())
        .eq(ASPECTS.map(|(id, _)| id))
        || native.categories.iter().any(|category| {
            category.groups.is_empty()
                || category
                    .groups
                    .iter()
                    .any(|group| group.kind != "Term" || !groups.insert(group.id.as_str()))
        })
        || !subjects.iter().map(|subject| &subject.id).eq(ids)
        || subjects.iter().any(|subject| {
            subject.groups.len() != groups.len()
                || subject
                    .groups
                    .iter()
                    .any(|(id, cell)| !groups.contains(id.as_str()) || !cell.all.is_valid())
        })
    {
        return Err(bad_response());
    }
    Ok(Ribbon {
        categories: native.categories,
        subjects,
        response_bytes: body.len(),
    })
}

// A continuation uses the same ordered gene set and reuses its checked website response.
type RibbonCache = moka::future::Cache<(String, Vec<String>), Arc<Ribbon>>;
static CACHE: LazyLock<RibbonCache> = LazyLock::new(|| {
    RibbonCache::builder()
        .max_capacity(32 * 1024 * 1024)
        .weigher(|(release, ids), ribbon| {
            (release.len() + ids.len() * 40 + 4096 + ribbon.response_bytes * 5) as u32
        })
        .time_to_live(Duration::from_secs(120))
        .build()
});

async fn ribbon_data(release: &str, ids: Vec<String>, limits: &Limits) -> ToolResult<Arc<Ribbon>> {
    CACHE
        .try_get_with((release.to_owned(), ids.clone()), async {
            let _permit = limits.website(TOOL).await?;
            let response = website::client(TOOL)?
                .post(URL)
                .json(&json!({"subset":"goslim_flybase", "subject":ids}))
                .send()
                .await
                .map_err(|_| unavailable(TOOL, "could not reach the FlyBase GO ribbon service"))?;
            let media = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.split(';').next())
                .unwrap_or_default();
            if !media.trim().eq_ignore_ascii_case("application/json") {
                return Err(bad_response());
            }
            let body = website::body(TOOL, response, MAX_WEBSITE_BYTES).await?;
            parse_ribbon(&body, release, &ids).map(Arc::new)
        })
        .await
        .map_err(|error| (*error).clone())
}

fn ribbon_page(ribbon: &Ribbon, offset: usize, limit: usize) -> ToolResult<&[Subject]> {
    // Account for the category definitions and leave room for the other envelope fields.
    let mut bytes = 4096
        + serde_json::to_vec(&ribbon.categories)
            .map_err(|_| bad_response())?
            .len();
    let rows = &ribbon.subjects[offset..];
    let mut included = 0;
    for row in rows.iter().take(limit) {
        bytes += 1 + serde_json::to_vec(row).map_err(|_| bad_response())?.len();
        if bytes > MAX_JSON_BYTES {
            if included == 0 {
                return Err(ToolError::LimitExceeded {
                    tool: TOOL,
                    message: "one FlyBase GO ribbon row exceeds the response limit".into(),
                });
            }
            break;
        }
        included += 1;
    }
    Ok(&rows[..included])
}

#[tool_router(router = tool_router_go_ribbon, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "go_ribbon",
        description = "Compare 1–100 genes using the FlyBase GO Ribbon Stack (FBgn IDs or unambiguous Dmel gene symbols, synonyms, or CG/CR annotation IDs). Returns goslim_flybase categories (MF/BP/CC) and per-gene annotation counts; page with next_offset. For individual GO annotation evidence, use get_report(sections=[\"go_full\"])."
    )]
    pub async fn go_ribbon(
        &self,
        Parameters(p): Parameters<GoRibbonParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = std::time::Instant::now();
        let result = async {
            if p.ids.is_empty() || p.ids.len() > MAX_IDS {
                return Err(invalid("ids", "choose between 1 and 100 FlyBase gene IDs"));
            }
            let limit = p.limit.unwrap_or(10);
            if !(1..=MAX_IDS).contains(&limit) {
                return Err(invalid("limit", "limit must be between 1 and 100"));
            }
            let mut normalized = Vec::with_capacity(p.ids.len());
            let mut fbgn_inputs = Vec::new();
            let mut to_resolve = Vec::new();
            for raw in p.ids {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.len() > 200 {
                    return Err(invalid(
                        "ids",
                        "each ID or symbol must be 1 to 200 bytes",
                    ));
                }
                let norm = normalize_fb_prefix(trimmed).into_owned();
                let is_valid_fbgn = norm
                    .strip_prefix("FBgn")
                    .is_some_and(|d| d.len() == 7 && d.bytes().all(|b| b.is_ascii_digit()));
                if is_valid_fbgn {
                    fbgn_inputs.push(norm.clone());
                    normalized.push((norm, true));
                } else if looks_like_fb_id(&norm) {
                    return Err(invalid(
                        "ids",
                        "each ID must be FBgn followed by seven digits",
                    ));
                } else {
                    to_resolve.push(trimmed.to_string());
                    normalized.push((trimmed.to_string(), false));
                }
            }
            let (fbgn_map, symbol_map) = if fbgn_inputs.is_empty() && to_resolve.is_empty() {
                (
                    std::collections::HashMap::new(),
                    std::collections::HashMap::new(),
                )
            } else {
                let _db_permit = self.limits.light(TOOL).await?;
                let mut fbgn_map = std::collections::HashMap::new();
                if !fbgn_inputs.is_empty() {
                    fbgn_inputs.sort();
                    fbgn_inputs.dedup();
                    for st in resolve_ids(&self.chado, TOOL, &fbgn_inputs).await? {
                        match st.status {
                            "current" | "updated" => {
                                fbgn_map.insert(st.input, st.current_ids[0].clone());
                            }
                            "split" => {
                                return Err(ToolError::InvalidInput {
                                    tool: TOOL,
                                    arg: "ids",
                                    message: format!(
                                        "{} was split into {}; pick one",
                                        st.input,
                                        st.current_ids.join(", ")
                                    ),
                                });
                            }
                            _ => {}
                        }
                    }
                }
                let symbol_map = if to_resolve.is_empty() {
                    std::collections::HashMap::new()
                } else {
                    resolve_symbols_batch(
                        &self.chado,
                        TOOL,
                        "ids",
                        &to_resolve,
                        Some("Dmel"),
                        Some(&["gene"]),
                        false,
                    )
                    .await?
                };
                (fbgn_map, symbol_map)
            };
            let mut resolved_ids = Vec::with_capacity(normalized.len());
            for (item, is_fbgn) in normalized {
                if is_fbgn {
                    resolved_ids.push(fbgn_map.get(&item).cloned().unwrap_or(item));
                } else {
                    let fbgn = symbol_map.get(&item).cloned().ok_or_else(|| {
                        ToolError::NotFound {
                            tool: TOOL,
                            message: format!(
                                "no unique D. melanogaster gene matched '{item}'; pass an FBgn ID or resolve first"
                            ),
                        }
                    })?;
                    resolved_ids.push(fbgn);
                }
            }
            let ids = selection(resolved_ids)?;
            let offset = p.offset.unwrap_or(0);
            if offset > ids.len() {
                return Err(invalid(
                    "offset",
                    "offset may not exceed the number of unique gene IDs",
                ));
            }
            let ribbon = ribbon_data(&self.release, ids, &self.limits).await?;
            let page = ribbon_page(&ribbon, offset, limit)?;
            let next = offset + page.len();
            let more = next < ribbon.subjects.len();
            Envelope::new(TOOL, &self.release)
                .summary(format!(
                    "GO ribbon data for {} of {} selected genes.",
                    page.len(),
                    ribbon.subjects.len()
                ))
                .link("go_ribbon_stack", "https://flybase.org/ribbonstack".into())
                .field("subset", json!("goslim_flybase"))
                .field("categories", json!(ribbon.categories))
                .field("subjects", json!(page))
                .field("total", json!(ribbon.subjects.len()))
                .field("offset", json!(offset))
                .field("has_more", json!(more))
                .field("next_offset", json!(more.then_some(next)))
                .finish_with_truncation(|_| {
                    Err(ToolError::LimitExceeded {
                        tool: TOOL,
                        message: "GO ribbon page exceeds the response limit".into(),
                    })
                })
        }
        .await;
        Ok(complete(TOOL, started, result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const RELEASE: &str = "FB2026_03";
    const DPP: &str = "FBgn0000490";
    const NOTCH: &str = "FBgn0004647";

    fn ribbon_fixture(ids: &[String]) -> Value {
        json!({
            "api_version":"1.0", "data_provider":"FlyBase", "data_version":RELEASE,
            "categories": ASPECTS.map(|(root, label)| json!({"id":root,"label":label,
                "groups":[{"id":format!("{root}-other"),"label":"other","type":"Term"}]})),
            "subjects": ids.iter().map(|id| json!({"id":id,"label":"gene",
                "groups": ASPECTS.iter().map(|(root, _)| (format!("{root}-other"), json!({
                    "ALL":{"nb_classes":0,"nb_annotations":0}
                }))).collect::<BTreeMap<_,_>>()
            })).collect::<Vec<_>>()
        })
    }

    #[test]
    fn validates_inputs_before_preserving_first_occurrences() {
        let selected = selection(vec![NOTCH.into(), DPP.into(), NOTCH.into()]).unwrap();
        assert_eq!(selected, [NOTCH, DPP]);
        assert!(selection(vec![DPP.into(); 101]).is_err());
        assert!(selection(vec![]).is_err());
        assert!(selection(vec!["FBal0000490".into()]).is_err());
        assert!(selection(vec!["FBgn000049０".into()]).is_err());
    }

    #[test]
    fn verifies_release_order_and_complete_gene_cells() {
        let ids = vec![DPP.into(), NOTCH.into()];
        let fixture = ribbon_fixture(&ids);
        let decoded = parse_ribbon(&fixture.to_string(), RELEASE, &ids).unwrap();
        assert_eq!(json!(decoded.subjects), fixture["subjects"]);
        assert_eq!(json!(decoded.categories), fixture["categories"]);
        assert!(parse_ribbon(&fixture.to_string(), "FB2026_04", &ids).is_err());
        let mut reversed = ids.clone();
        reversed.reverse();
        assert!(parse_ribbon(&fixture.to_string(), RELEASE, &reversed).is_err());
        let mut wrong = fixture;
        wrong["subjects"][0]["groups"]["GO:0008150-other"]["ALL"]["terms"] = json!(["GO:0000000"]);
        assert!(parse_ribbon(&wrong.to_string(), RELEASE, &ids).is_err());
        wrong["subjects"][0]["groups"]["GO:0008150-other"]["ALL"] = json!({
            "nb_classes": 1, "nb_annotations": 2,
        });
        assert!(parse_ribbon(&wrong.to_string(), RELEASE, &ids).is_err());
        wrong["subjects"][0]["groups"] = json!({});
        assert!(parse_ribbon(&wrong.to_string(), RELEASE, &ids).is_err());
    }

    #[test]
    fn recognizes_only_a_versioned_missing_input_id() {
        let ids = vec![DPP.into(), NOTCH.into()];
        let mut fixture = ribbon_fixture(&ids);
        fixture.as_object_mut().unwrap().remove("subjects");
        fixture["error"] = json!(format!(
            "ERROR: /go/molecular_function/{NOTCH} is not in ribbon data"
        ));
        assert!(matches!(
            parse_ribbon(&fixture.to_string(), RELEASE, &ids),
            Err(ToolError::NotFound { .. })
        ));
        assert!(matches!(
            parse_ribbon(&fixture.to_string(), "FB2026_04", &ids),
            Err(ToolError::BackendUnavailable { .. })
        ));
        fixture["error"] = json!("ERROR: /go/molecular_function/FBgn9999999 is not in ribbon data");
        assert!(matches!(
            parse_ribbon(&fixture.to_string(), RELEASE, &ids),
            Err(ToolError::BackendUnavailable { .. })
        ));
    }

    #[test]
    fn preserves_summary_placeholders_in_populated_terms() {
        let ids = vec![DPP.into()];
        let mut fixture = ribbon_fixture(&ids);
        let cell = &mut fixture["subjects"][0]["groups"]["GO:0008150-other"]["ALL"];
        *cell = json!({
            "nb_classes": 1, "nb_annotations": 3,
            "terms": [null, "GO:0008150"], "termnames": ["3 total", "biological process"],
        });
        let ribbon = parse_ribbon(&fixture.to_string(), RELEASE, &ids).unwrap();
        assert_eq!(json!(ribbon.subjects), fixture["subjects"]);
    }

    #[test]
    fn byte_limited_pages_keep_whole_genes() {
        let ids = vec![DPP.into(), NOTCH.into()];
        let mut fixture = ribbon_fixture(&ids);
        for row in fixture["subjects"].as_array_mut().unwrap() {
            row["groups"]["GO:0008150-other"]["ALL"] = json!({
                "nb_classes": 1, "nb_annotations": 1,
                "terms": ["GO:0000000"], "termnames": ["x".repeat(MAX_JSON_BYTES * 2 / 3)],
            });
        }
        let ribbon = parse_ribbon(&fixture.to_string(), RELEASE, &ids).unwrap();
        let page = ribbon_page(&ribbon, 0, 2).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, DPP);
        assert_eq!(ribbon_page(&ribbon, 1, 2).unwrap()[0].id, NOTCH);
        assert!(ribbon_page(&ribbon, 2, 2).unwrap().is_empty());
    }
}
