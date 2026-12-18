use super::{invalid, limit_error, reference_query, table::source_class, unavailable};
use crate::{
    backends::website,
    error::ToolResult,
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
    collections::{BTreeMap, HashSet},
    sync::LazyLock,
};

pub(super) const TOOL: &str = "filter_hitlist";
const CATALOG_RELEASE: &str = "FB2026_04";
const SPECIES_LOOKUP: &str = "https://flybase.org/api/species/lookup/";
const MAX_SELECTION: usize = 5000;
const MAX_LOOKUP_BYTES: usize = 2 * 1024 * 1024;
static CLASSES: LazyLock<BTreeMap<&str, &str>> = LazyLock::new(|| {
    include_str!("../../../data/hitlist_facet_classes.tsv")
        .lines()
        .skip(1)
        .map(|line| {
            line.split_once('\t')
                .expect("HitList class selector and label")
        })
        .collect()
});

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum Facet {
    Dmel,
    Hsap,
    Dros,
    Dsim,
    Dsec,
    Dyak,
    Dere,
    Dana,
    Dpse,
    Dper,
    Dwil,
    Dmoj,
    Dvir,
    Dgri,
    OtherDros,
    Other,
}

impl Facet {
    const LABELS: [(Self, &'static str); 16] = [
        (Self::Dmel, "D. melanogaster"),
        (Self::Hsap, "H. sapiens (transgenes in flies)"),
        (Self::Dros, "Other Drosophila species"),
        (Self::Dsim, "D. simulans"),
        (Self::Dsec, "D. sechellia"),
        (Self::Dyak, "D. yakuba"),
        (Self::Dere, "D. erecta"),
        (Self::Dana, "D. ananassae"),
        (Self::Dpse, "D. pseudoobscura"),
        (Self::Dper, "D. persimilis"),
        (Self::Dwil, "D. willistoni"),
        (Self::Dmoj, "D. mojavensis"),
        (Self::Dvir, "D. virilis"),
        (Self::Dgri, "D. grimshawi"),
        (Self::OtherDros, "Other Drosophila"),
        (Self::Other, "Other species"),
    ];

    fn other_drosophila(self) -> bool {
        !matches!(self, Self::Dmel | Self::Hsap | Self::Other | Self::Dros)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HitListFilterParams {
    /// 1-5,000 exact FlyBase record or ontology IDs (deduped in input order).
    #[schemars(length(min = 1, max = 5000))]
    pub ids: Option<Vec<String>>,
    /// Class prefixes or ontology namespaces from list_options (OR-combined).
    #[schemars(length(max = 35))]
    pub classes: Option<Vec<String>>,
    /// Website species facets (use dros for all non-Dmel Drosophila).
    #[schemars(length(max = 16))]
    species: Option<Vec<Facet>>,
    /// Free-text search over exact FBrf IDs only (omit classes and species).
    #[schemars(length(min = 1, max = 256))]
    pub reference_query: Option<String>,
    /// Max matching IDs per page (default 100, max 5000).
    #[schemars(range(min = 1, max = 5000))]
    pub limit: Option<usize>,
    /// Matching IDs to skip for pagination.
    pub offset: Option<usize>,
    /// List available record classes and species facets.
    pub list_options: Option<bool>,
}

#[derive(Deserialize)]
struct NativeLookup {
    resultset: NativeResult,
}

#[derive(Deserialize)]
struct NativeResult {
    api_version: String,
    data_provider: String,
    data_version: String,
    result: Vec<Organism>,
}

#[derive(Deserialize)]
struct Organism {
    id: String,
    genus: Option<String>,
    abbreviation: Option<String>,
}

impl Organism {
    fn facet(&self) -> (Facet, bool) {
        // The browser asks lookup to omit Dmel and records without an organism.
        // Its default for either omitted row is the Dmel facet.
        let Some(abbreviation) = self
            .abbreviation
            .as_deref()
            .filter(|value| !value.is_empty())
        else {
            return (Facet::Dmel, true);
        };
        let abbreviation = abbreviation.to_ascii_lowercase();
        let genus = self.genus.as_deref().unwrap_or("Drosophila");
        let facet = if abbreviation == "dmel" {
            Facet::Dmel
        } else if genus.eq_ignore_ascii_case("Drosophila") {
            match abbreviation.as_str() {
                "dsim" => Facet::Dsim,
                "dsec" => Facet::Dsec,
                "dyak" => Facet::Dyak,
                "dere" => Facet::Dere,
                "dana" => Facet::Dana,
                "dpse" => Facet::Dpse,
                "dper" => Facet::Dper,
                "dwil" => Facet::Dwil,
                "dmoj" => Facet::Dmoj,
                "dvir" => Facet::Dvir,
                "dgri" => Facet::Dgri,
                _ => Facet::OtherDros,
            }
        } else if abbreviation == "hsap" {
            Facet::Hsap
        } else if abbreviation == "ssss" {
            Facet::Dmel
        } else {
            Facet::Other
        };
        (facet, false)
    }
}

fn selection(ids: Vec<String>) -> ToolResult<Vec<String>> {
    if !(1..=MAX_SELECTION).contains(&ids.len()) {
        return Err(invalid(
            TOOL,
            "ids",
            "submit between 1 and 5,000 exact FlyBase IDs, including repeats",
        ));
    }
    if ids
        .iter()
        .any(|id| source_class(id).is_none_or(|class| !CLASSES.contains_key(class)))
    {
        return Err(invalid(
            TOOL,
            "ids",
            "supply exact record or ontology IDs from a class in list_options",
        ));
    }
    let mut seen = HashSet::new();
    Ok(ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect())
}

fn parse_lookup(body: &str, release: &str, ids: &[String]) -> ToolResult<Vec<Organism>> {
    let invalid_response = || {
        unavailable(
            TOOL,
            "FlyBase returned an unexpected species lookup response",
        )
    };
    let native: NativeLookup = serde_json::from_str(body).map_err(|_| invalid_response())?;
    let native = native.resultset;
    if native.api_version != "1.0"
        || native.data_provider != "FlyBase"
        || native.data_version != release
    {
        return Err(unavailable(
            TOOL,
            "could not verify the FlyBase species lookup release",
        ));
    }
    if !native.result.iter().map(|row| &row.id).eq(ids) {
        return Err(invalid_response());
    }
    Ok(native.result)
}

async fn lookup(release: &str, ids: &[String]) -> ToolResult<Vec<Organism>> {
    let list = ids.join(",");
    let response = website::client(TOOL)?
        .post(SPECIES_LOOKUP)
        .form(&[("mask_dmel", "0"), ("ids", list.as_str())])
        .send()
        .await
        .map_err(|_| unavailable(TOOL, "could not reach the FlyBase species lookup"))?;
    if response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE {
        return Err(limit_error(
            TOOL,
            "select fewer records for the FlyBase species lookup",
        ));
    }
    if !response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
    {
        return Err(unavailable(
            TOOL,
            "FlyBase did not return a species lookup result",
        ));
    }
    let body = website::body(TOOL, response, MAX_LOOKUP_BYTES).await?;
    parse_lookup(&body, release, ids)
}

struct Filtered {
    ids: Vec<String>,
    class_counts: BTreeMap<&'static str, usize>,
    species_counts: BTreeMap<Facet, usize>,
    without_organism: usize,
}

fn filter(organisms: Vec<Organism>, classes: &[String], species: &[Facet]) -> Filtered {
    let mut result = Filtered {
        ids: Vec::new(),
        class_counts: CLASSES.keys().map(|&class| (class, 0)).collect(),
        species_counts: Facet::LABELS.iter().map(|&(facet, _)| (facet, 0)).collect(),
        without_organism: 0,
    };
    for record in organisms {
        let class = source_class(&record.id).expect("request-validated species lookup ID");
        let (facet, without_organism) = record.facet();
        let class_matches = classes.is_empty() || classes.iter().any(|value| value == class);
        let species_matches = species.is_empty()
            || species.contains(&facet)
            || species.contains(&Facet::Dros) && facet.other_drosophila();
        // Each facet family applies the other family, allowing users to refine iteratively.
        if class_matches {
            *result.species_counts.get_mut(&facet).unwrap() += 1;
            if facet.other_drosophila() {
                *result.species_counts.get_mut(&Facet::Dros).unwrap() += 1;
            }
        }
        if species_matches {
            *result.class_counts.get_mut(class).unwrap() += 1;
        }
        if class_matches && species_matches {
            result.without_organism += usize::from(without_organism);
            result.ids.push(record.id);
        }
    }
    result
}

#[tool_router(router = tool_router_hitlist_filter, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "filter_hitlist",
        description = "Filter up to 5,000 FlyBase record/ontology IDs by record class and/or species facets (or search text over FBrf IDs with reference_query). Pass list_options=true for valid facets; page large matches with limit/offset."
    )]
    pub async fn filter_hitlist(
        &self,
        Parameters(p): Parameters<HitListFilterParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = std::time::Instant::now();
        let result = async {
            let envelope = Envelope::new(TOOL, &self.release);
            let list_options = p.list_options.unwrap_or(false);
            let limit = p.limit.unwrap_or(100).clamp(1, MAX_SELECTION);
            let offset = p.offset.unwrap_or(0);
            if let Some(query) = p.reference_query.as_deref() {
                if list_options || p.classes.is_some() || p.species.is_some() {
                    return Err(invalid(
                        TOOL,
                        "reference_query",
                        "use with FBrf IDs and omit classes, species and list_options",
                    ));
                }
                let ids = selection(p.ids.unwrap_or_default())?;
                let query = reference_query::validate(query, &ids)?;
                let matching = {
                    let _permit = self.limits.website(TOOL).await?;
                    reference_query::lookup(&self.release, &ids, query).await?
                };
                let page_ids: Vec<String> =
                    matching.iter().skip(offset).take(limit).cloned().collect();
                let has_more = offset + page_ids.len() < matching.len();
                let mut env = envelope
                    .summary(format!(
                        "{} of {} selected references match (showing {}).",
                        matching.len(),
                        ids.len(),
                        page_ids.len()
                    ))
                    .field("total", json!(ids.len()))
                    .field("matched", json!(matching.len()))
                    .field("ids", json!(page_ids));
                if has_more || offset > 0 {
                    env = env
                        .field("offset", json!(offset))
                        .field("has_more", json!(has_more))
                        .field(
                            "next_offset",
                            json!(has_more.then_some(offset + page_ids.len())),
                        );
                }
                return Ok(env.finish());
            }
            if self.release != CATALOG_RELEASE {
                return Err(unavailable(
                    TOOL,
                    "HitList facet choices are unavailable for this release",
                ));
            }
            if list_options {
                if p.ids.is_some() || p.classes.is_some() || p.species.is_some() {
                    return Err(invalid(TOOL, "list_options", "use without IDs or filters"));
                }
                let species: Vec<_> = Facet::LABELS
                    .iter()
                    .map(|(facet, label)| json!({"facet":facet,"label":label}))
                    .collect();
                return Ok(envelope
                    .summary("Available FlyBase HitList class and species facets.")
                    .field("classes", json!(*CLASSES))
                    .field("species", json!(species))
                    .field(
                        "reference_query",
                        json!({
                            "id_prefix": "FBrf",
                            "max_ids": MAX_SELECTION,
                            "max_query_characters": reference_query::MAX_QUERY_CHARS
                        }),
                    )
                    .finish());
            }
            let ids = selection(p.ids.unwrap_or_default())?;
            let classes = p.classes.unwrap_or_default();
            if classes.len() > CLASSES.len()
                || classes
                    .iter()
                    .any(|class| !CLASSES.contains_key(class.as_str()))
            {
                return Err(invalid(
                    TOOL,
                    "classes",
                    "use class names from list_options",
                ));
            }
            let species = p.species.unwrap_or_default();
            if species.len() > Facet::LABELS.len() {
                return Err(invalid(
                    TOOL,
                    "species",
                    "use species facets from list_options",
                ));
            }
            let organisms = {
                let _permit = self.limits.website(TOOL).await?;
                lookup(&self.release, &ids).await?
            };
            let result = filter(organisms, &classes, &species);
            let page_ids: Vec<String> = result
                .ids
                .iter()
                .skip(offset)
                .take(limit)
                .cloned()
                .collect();
            let has_more = offset + page_ids.len() < result.ids.len();
            // Omit zero-count facets (~50 empty keys per response) to keep responses compact.
            let nonzero_classes: BTreeMap<&str, usize> = result
                .class_counts
                .into_iter()
                .filter(|(_, n)| *n > 0)
                .collect();
            let nonzero_species: BTreeMap<Facet, usize> = result
                .species_counts
                .into_iter()
                .filter(|(_, n)| *n > 0)
                .collect();
            let mut env = envelope
                .summary(format!(
                    "{} of {} records match the HitList filters (showing {}).",
                    result.ids.len(),
                    ids.len(),
                    page_ids.len()
                ))
                .field("total", json!(ids.len()))
                .field("matched", json!(result.ids.len()))
                .field("ids", json!(page_ids))
                .field("class_counts", json!(nonzero_classes))
                .field("species_counts", json!(nonzero_species))
                .field("without_organism", json!(result.without_organism));
            if has_more || offset > 0 {
                env = env
                    .field("offset", json!(offset))
                    .field("has_more", json!(has_more))
                    .field(
                        "next_offset",
                        json!(has_more.then_some(offset + page_ids.len())),
                    );
            }
            env.finish_with_truncation(|_| {
                Err(limit_error(
                    TOOL,
                    "select fewer records for the HitList filters",
                ))
            })
        }
        .await;
        Ok(complete(TOOL, started, result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facets_cross_filter_and_native_defaults() {
        let organisms = serde_json::from_value(json!([
            {"id":"FBgn0000001", "genus":"Drosophila", "abbreviation":"Dmel"},
            {"id":"FBgn0000002", "genus":"Drosophila", "abbreviation":"Dsim"},
            {"id":"FBgn0000003", "genus":"Drosophila", "abbreviation":"Damb"},
            {"id":"FBgn0000004", "genus":"Homo", "abbreviation":"Hsap"},
            {"id":"FBmc0000001", "genus":"synthetic", "abbreviation":"Ssss"},
            {"id":"FBrf0000001"}
        ]))
        .unwrap();
        let out = filter(
            organisms,
            &["FBgn".into(), "FBrf".into()],
            &[Facet::Dmel, Facet::Dros],
        );
        assert_eq!(
            out.ids,
            ["FBgn0000001", "FBgn0000002", "FBgn0000003", "FBrf0000001"]
        );
        assert_eq!(out.without_organism, 1);
        assert_eq!(out.species_counts[&Facet::Dros], 2);
        assert_eq!(out.species_counts[&Facet::Dmel], 2);
        assert_eq!(out.species_counts[&Facet::Hsap], 1);
        assert_eq!(out.class_counts["FBgn"], 3);
        assert_eq!(out.class_counts["FBmc"], 1);
    }

    #[test]
    fn caps_submitted_ids_before_deduplicating() {
        let ids: Vec<_> = (1..=MAX_SELECTION).map(|n| format!("FBgn{n:07}")).collect();
        assert_eq!(selection(ids.clone()).unwrap(), ids);
        let mut oversized = ids;
        oversized.push(oversized[0].clone());
        assert!(selection(oversized).is_err());
    }

    #[test]
    fn verifies_entire_release_lookup_and_actual_classes() {
        let ids = selection(vec![
            "GO:0008150".into(),
            "FBgn0000001".into(),
            "GO:0008150".into(),
        ])
        .unwrap();
        assert_eq!(ids, ["GO:0008150", "FBgn0000001"]);
        assert_eq!(CLASSES.len(), 35);
        assert!(selection(vec!["FBzz0000001".into()]).is_err());
        let mut envelope = json!({"resultset":{"api_version":"1.0", "data_provider":"FlyBase", "data_version":CATALOG_RELEASE,
            "result":[{"id":"GO:0008150"}, {"id":"FBgn0000001","abbreviation":"Dmel"}]
        }});
        assert!(parse_lookup(&envelope.to_string(), CATALOG_RELEASE, &ids).is_ok());
        assert!(parse_lookup(&envelope.to_string(), "FB9999_01", &ids).is_err());
        envelope["resultset"]["result"][0]["id"] = json!("FBgn0000001");
        assert!(parse_lookup(&envelope.to_string(), CATALOG_RELEASE, &ids).is_err());
    }
}
