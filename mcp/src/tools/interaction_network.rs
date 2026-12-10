use crate::{
    backends::interaction_network::{Graph, NetworkMode, TOOL},
    error::{ToolError, ToolResult},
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
use std::collections::{BTreeSet, HashSet};

const MAX_SELECTION: usize = 100;
const MAX_PAGE: usize = 500;

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InteractionNetworkParams {
    /// 1-100 FBgn gene or FBal allele IDs (or unambiguous Dmel gene/allele symbols, synonyms, or CG/CR IDs) of one class.
    #[schemars(length(min = 1, max = 100))]
    pub ids: Option<Vec<String>>,
    /// physical (FBgn only) or enhancement / suppression / enhancement_suppression (FBgn or FBal).
    pub mode: Option<NetworkMode>,
    /// Graph depth 0-2 (omit for automatic; multiple IDs use depth 0).
    #[schemars(range(max = 2))]
    pub depth: Option<u8>,
    /// Exact phenotype feature label from features map to filter expansion.
    #[schemars(length(min = 1, max = 512))]
    pub feature: Option<String>,
    /// Include full phenotype features map (default false; omitted on offset > 0).
    pub include_features: Option<bool>,
    /// Edge offset from next_offset (requires expected_release from page 1).
    pub offset: Option<usize>,
    /// Release returned on page 1 (required when offset > 0).
    pub expected_release: Option<String>,
    /// Edges per page (1-500, default 25).
    #[schemars(range(min = 1, max = 500))]
    pub limit: Option<usize>,
    /// List available modes and eligible classes.
    pub list_options: Option<bool>,
}

fn invalid(arg: &'static str, message: &str) -> ToolError {
    ToolError::InvalidInput {
        tool: TOOL,
        arg,
        message: message.into(),
    }
}

fn not_configured() -> ToolError {
    ToolError::BackendUnavailable {
        tool: TOOL,
        message: "the FlyBase interaction network index is unavailable for this release".into(),
    }
}

fn selected(ids: Vec<String>, mode: NetworkMode) -> ToolResult<Vec<String>> {
    if !(1..=MAX_SELECTION).contains(&ids.len()) {
        return Err(invalid(
            "ids",
            "submit 1 to 100 exact FlyBase record IDs including repeats",
        ));
    }
    let prefix = ids[0].get(..4).unwrap_or_default();
    if !matches!(prefix, "FBgn" | "FBal")
        || ids.iter().any(|id| {
            !id.strip_prefix(prefix)
                .is_some_and(|s| s.len() == 7 && s.bytes().all(|b| b.is_ascii_digit()))
        })
    {
        return Err(invalid("ids", "use exact FBgn or FBal IDs of one class"));
    }
    if mode == NetworkMode::Physical && prefix != "FBgn" {
        return Err(invalid(
            "mode",
            "physical interaction networks require FBgn gene IDs",
        ));
    }
    let mut seen = HashSet::new();
    Ok(ids
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect())
}

#[allow(clippy::too_many_arguments)]
fn page(
    envelope: Envelope,
    graph: Graph,
    ids: Vec<String>,
    mode: NetworkMode,
    feature: Option<String>,
    include_features: bool,
    offset: usize,
    limit: usize,
) -> ToolResult<CallToolResult> {
    let total = graph.edges.len();
    if offset > total {
        return Err(invalid(
            "offset",
            "offset exceeds the interaction edge count",
        ));
    }
    let edges: Vec<_> = graph.edges.iter().skip(offset).take(limit).collect();
    let page_ids: BTreeSet<_> = edges
        .iter()
        .flat_map(|edge| [&edge.from, &edge.to])
        .collect();
    let nodes: Vec<_> = page_ids
        .into_iter()
        .map(|id| {
            let role = if graph.query.contains(id) {
                "query"
            } else if graph.nearest.contains(id) {
                "primary"
            } else {
                "secondary"
            };
            json!({"id":id,"role":role})
        })
        .collect();
    let next = offset + edges.len();
    let has_more = next < total;
    let mut envelope = envelope
        .summary(format!(
            "{total} FlyBase interaction edges across {} network nodes.",
            graph.nodes.len()
        ))
        .link(
            "interaction_browser",
            "https://flybase.org/cgi-bin/get_interactions.pl".into(),
        )
        .field("mode", json!(mode))
        .field("record_class", json!(&ids[0][..4]))
        .field("selected_ids", json!(ids))
        .field("depth", json!(graph.depth))
        .field("node_count", json!(graph.nodes.len()))
        .field("edge_count", json!(total))
        .field("offset", json!(offset))
        .field("edges", json!(edges))
        .field("nodes", json!(nodes))
        .field("has_more", json!(has_more))
        .field("next_offset", json!(has_more.then_some(next)));
    if let Some(feature) = feature {
        envelope = envelope.field("feature", json!(feature));
    }
    if include_features {
        envelope = envelope.field("features", json!(graph.features));
    } else if offset == 0 && !graph.features.is_empty() {
        let feature_total = graph.features.len();
        let mut ranked: Vec<(String, usize)> = graph.features.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let top: serde_json::Map<String, serde_json::Value> = ranked
            .into_iter()
            .take(15)
            .map(|(k, v)| (k, json!(v)))
            .collect();
        envelope = envelope.field("features", serde_json::Value::Object(top));
        if feature_total > 15 {
            envelope = envelope.field("features_total", json!(feature_total));
        }
    }
    envelope.finish_with_truncation(|_| {
        Err(ToolError::LimitExceeded {
            tool: TOOL,
            message: "the interaction network page exceeds the response limit; request fewer edges"
                .into(),
        })
    })
}

#[tool_router(router = tool_router_interaction_network, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "interaction_network",
        description = "Build a FlyBase Interaction Browser graph from FBgn genes or FBal alleles, or unambiguous Dmel gene/allele symbols, synonyms, or CG/CR annotation IDs (physical PPI for genes; enhancement/suppression for genes or alleles). Edges carry from, to, effect (ppi/enh/sup). Use feature to restrict expansion to one phenotype label (pass include_features=true for the full label map). Use get_interactions for assay evidence and citations."
    )]
    pub async fn interaction_network(
        &self,
        Parameters(p): Parameters<InteractionNetworkParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = std::time::Instant::now();
        let result = async {
            let envelope = Envelope::new(TOOL, &self.release);
            if p.list_options.unwrap_or(false) {
                if p.ids.is_some()
                    || p.mode.is_some()
                    || p.depth.is_some()
                    || p.feature.is_some()
                    || p.offset.is_some()
                    || p.expected_release.is_some()
                    || p.limit.is_some()
                {
                    return Err(invalid(
                        "list_options",
                        "use without graph inputs or paging",
                    ));
                }
                let options: Vec<_> = NetworkMode::OPTIONS
                    .iter()
                    .map(|&mode| {
                        let classes = if mode == NetworkMode::Physical {
                            &["FBgn"][..]
                        } else {
                            &["FBgn", "FBal"][..]
                        };
                        json!({"mode":mode,"record_classes":classes})
                    })
                    .collect();
                return Ok(envelope
                    .summary("Available FlyBase interaction network modes.")
                    .field("options", json!(options))
                    .field("available", json!(self.interaction_network.is_some()))
                    .field(
                        "feature_filter_available",
                        json!(
                            self.interaction_network
                                .as_ref()
                                .is_some_and(|index| index.feature_filter_available)
                        ),
                    )
                    .finish());
            }
            let mode = p
                .mode
                .ok_or_else(|| invalid("mode", "choose a mode from list_options"))?;
            let raw_ids = p.ids.unwrap_or_default();
            if !(1..=MAX_SELECTION).contains(&raw_ids.len()) {
                return Err(invalid(
                    "ids",
                    "submit 1 to 100 FlyBase gene/allele IDs or unambiguous Dmel symbols including repeats",
                ));
            }
            if p.depth.is_some_and(|depth| depth > 2) {
                return Err(invalid("depth", "use a depth from 0 to 2"));
            }
            let depth = p.depth;
            let feature = p.feature;
            if feature.as_ref().is_some_and(|label| {
                label.trim().is_empty()
                    || label.chars().count() > 512
                    || label.chars().any(char::is_control)
            }) {
                return Err(invalid(
                    "feature",
                    "copy a phenotype feature label of up to 512 characters from the features map",
                ));
            }
            let offset = p.offset.unwrap_or(0);
            match p.expected_release.as_deref() {
                Some(release) if release != self.release => {
                    return Err(invalid(
                        "expected_release",
                        "the FlyBase release changed; restart the graph from the first page",
                    ));
                }
                None if offset > 0 => {
                    return Err(invalid(
                        "expected_release",
                        "use the release returned on the first page when continuing a graph",
                    ));
                }
                _ => {}
            }
            let limit = p.limit.unwrap_or(25);
            let include_features = p.include_features.unwrap_or(false);
            if !(1..=MAX_PAGE).contains(&limit) {
                return Err(invalid("limit", "request between 1 and 500 edges per page"));
            }
            let mut normalized = Vec::with_capacity(raw_ids.len());
            let mut fb_inputs = Vec::new();
            let mut sym_inputs = Vec::new();
            for raw in raw_ids {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.len() > 200 {
                    return Err(invalid("ids", "each ID or symbol must be 1 to 200 bytes"));
                }
                let norm = normalize_fb_prefix(trimmed).into_owned();
                if looks_like_fb_id(&norm) {
                    if !matches!(norm.get(..4), Some("FBgn" | "FBal")) || norm.len() != 11 {
                        return Err(invalid("ids", "use FBgn or FBal IDs of one class"));
                    }
                    if mode == NetworkMode::Physical && !norm.starts_with("FBgn") {
                        return Err(invalid(
                            "mode",
                            "physical interaction networks require FBgn gene IDs",
                        ));
                    }
                    fb_inputs.push(norm.clone());
                    normalized.push((norm, true));
                } else {
                    sym_inputs.push(trimmed.to_string());
                    normalized.push((trimmed.to_string(), false));
                }
            }
            let index = self
                .interaction_network
                .clone()
                .ok_or_else(not_configured)?;
            let (fb_map, sym_map) = if fb_inputs.is_empty() && sym_inputs.is_empty() {
                (
                    std::collections::HashMap::new(),
                    std::collections::HashMap::new(),
                )
            } else {
                let _db_permit = self.limits.light(TOOL).await?;
                let mut fb_map = std::collections::HashMap::new();
                if !fb_inputs.is_empty() {
                    fb_inputs.sort();
                    fb_inputs.dedup();
                    for st in resolve_ids(&self.chado, TOOL, &fb_inputs).await? {
                        match st.status {
                            "current" | "updated" => {
                                fb_map.insert(st.input, st.current_ids[0].clone());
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
                let sym_map = if sym_inputs.is_empty() {
                    std::collections::HashMap::new()
                } else {
                    let allowed: &[&str] = if mode == NetworkMode::Physical {
                        &["gene"]
                    } else {
                        &["gene", "allele"]
                    };
                    resolve_symbols_batch(
                        &self.chado,
                        TOOL,
                        "ids",
                        &sym_inputs,
                        Some("Dmel"),
                        Some(allowed),
                        false,
                    )
                    .await?
                };
                (fb_map, sym_map)
            };
            let mut resolved_ids = Vec::with_capacity(normalized.len());
            for (item, is_fb) in normalized {
                if is_fb {
                    resolved_ids.push(fb_map.get(&item).cloned().unwrap_or(item));
                } else {
                    let resolved = sym_map.get(&item).cloned().ok_or_else(|| {
                        ToolError::InvalidInput {
                            tool: TOOL,
                            arg: "ids",
                            message: format!(
                                "'{item}' is not a known FBgn/FBal ID or unambiguous Dmel symbol; use resolve or search"
                            ),
                        }
                    })?;
                    resolved_ids.push(resolved);
                }
            }
            let ids = selected(resolved_ids, mode)?;
            let permit = self.limits.interaction_network(TOOL).await?;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let graph = index.graph(&ids, mode, depth, feature.as_deref())?;
                page(
                    envelope,
                    graph,
                    ids,
                    mode,
                    feature,
                    include_features,
                    offset,
                    limit,
                )
            })
            .await
            .map_err(|e| {
                tracing::error!(tool = TOOL, %e, "interaction network worker failed");
                not_configured()
            })?
        }
        .await;
        Ok(complete(TOOL, started, result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{backends::interaction_network::NetworkEdge, limits::MAX_JSON_BYTES};

    #[test]
    fn rejects_mixed_inputs_and_bounds_submissions_before_deduplication() {
        let first = "FBgn0000001".to_string();
        let second = "FBgn0000002".to_string();
        let allele = "FBal0000001".to_string();
        assert!(
            selected(
                vec![first.clone(); MAX_SELECTION + 1],
                NetworkMode::Physical
            )
            .is_err()
        );
        assert!(
            selected(
                vec![first.clone(), allele.clone()],
                NetworkMode::Enhancement
            )
            .is_err()
        );
        assert!(selected(vec![allele], NetworkMode::Physical).is_err());
        assert_eq!(
            selected(
                vec![second.clone(), first.clone(), second.clone()],
                NetworkMode::Physical
            )
            .unwrap(),
            [second, first]
        );
    }

    #[test]
    fn maximal_edge_page_and_feature_counts_fit_the_envelope() {
        let ids: Vec<_> = (0..MAX_SELECTION).map(|i| format!("FBgn{i:07}")).collect();
        let mut graph = Graph {
            query: ids.iter().cloned().collect(),
            ..Graph::default()
        };
        for i in 0..=MAX_PAGE {
            let from = format!("FBgn{:07}", 2 * i);
            let to = format!("FBgn{:07}", 2 * i + 1);
            graph.nodes.extend([from.clone(), to.clone()]);
            graph.edges.insert(NetworkEdge {
                from,
                to,
                effect: "ppi",
            });
        }
        graph.features.insert("x".repeat(65_520), 99_999_999);
        let result = page(
            Envelope::new(TOOL, "FB2026_03"),
            graph,
            ids,
            NetworkMode::Physical,
            None,
            true,
            0,
            MAX_PAGE,
        )
        .unwrap();
        let body = crate::output::result_json(&result).unwrap();
        assert_eq!(body["edges"].as_array().unwrap().len(), MAX_PAGE);
        assert_eq!(body["nodes"].as_array().unwrap().len(), 2 * MAX_PAGE);
        assert_eq!(body["next_offset"], MAX_PAGE);
        assert_eq!(body["truncated"], false);
        assert!(serde_json::to_vec(&body).unwrap().len() < MAX_JSON_BYTES);
    }
}
