use crate::backends::cache::ResponseCache;
use crate::{
    error::{ToolError, ToolResult},
    limits::clamp_limit,
    output::{Envelope, complete, report_link},
    report::{ReportType, SectionCtx, group::Group, strip_markup},
    server::FlyBaseServer,
    tools::{
        resolve::{looks_like_fb_id, normalize_fb_prefix, resolve_ids, resolve_symbol_to_id},
        search::MAX_OFFSET,
    },
};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GroupsParams {
    /// Gene (FBgn or unambiguous Dmel symbol, synonym, or CG/CR ID) or gene group/pathway ID (FBgg).
    pub id: String,
    /// Max members for a group (default 25, max 100).
    pub limit: Option<u32>,
    /// Group members to skip (offset + limit <= 10,000).
    pub offset: Option<u32>,
}

#[tool_router(router = tool_router_groups, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "get_gene_groups_and_pathways",
        description = "For a gene (FBgn or unambiguous Dmel symbol, synonym, or CG/CR ID): its gene groups and signaling pathways. For an FBgg group/pathway: description, members, and hierarchy."
    )]
    pub async fn get_gene_groups_and_pathways(
        &self,
        Parameters(p): Parameters<GroupsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "get_gene_groups_and_pathways";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.groups_impl(p).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn groups_impl(&self, p: GroupsParams) -> ToolResult<CallToolResult> {
        const T: &str = "get_gene_groups_and_pathways";
        let raw = normalize_fb_prefix(p.id.trim()).into_owned();
        let input = if looks_like_fb_id(&raw) {
            if !(raw.starts_with("FBgn") || raw.starts_with("FBgg")) || raw.len() != 11 {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "id",
                    message: format!("'{raw}' must be a gene (FBgn) or gene group (FBgg) ID"),
                });
            }
            raw
        } else {
            match resolve_symbol_to_id(
                &self.chado,
                T,
                "id",
                &raw,
                Some("Dmel"),
                Some(&["gene", "gene_group"]),
                false,
            )
            .await?
            {
                Some(resolved) => resolved,
                None => {
                    return Err(ToolError::InvalidInput {
                        tool: T,
                        arg: "id",
                        message: format!(
                            "'{raw}' must be a gene (FBgn), gene group (FBgg), or unambiguous Dmel symbol"
                        ),
                    });
                }
            }
        };
        let st = resolve_ids(&self.chado, T, std::slice::from_ref(&input))
            .await?
            .remove(0);
        let id = match st.status {
            "current" | "updated" => st.current_ids[0].clone(),
            _ => {
                return Err(ToolError::NotFound {
                    tool: T,
                    message: format!("{input} is not a current ID; use resolve"),
                });
            }
        };
        let limit = clamp_limit(p.limit);
        let offset = i64::from(p.offset.unwrap_or(0));
        if offset + limit > MAX_OFFSET {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "offset",
                message: format!("offset + limit may not exceed {MAX_OFFSET}"),
            });
        }
        let ctx = SectionCtx {
            library_feature_class: None,
            variant_consequences: None,
            release_terms: None,
            representative_publications: None,
            expression: Default::default(),
            source: crate::report::SectionSource::Chado(self.chado.get(T).await?),
            tool: T,
            id: id.clone(),
            limit,
            fetch: limit + 1,
            offset,
            default_overview: false,
        };
        if id.starts_with("FBgg") {
            let rt = Group;
            let mut sections = Map::new();
            for name in ["identity", "members", "hierarchy"] {
                sections.insert(name.to_string(), rt.section(&ctx, name).await?);
            }
            let label = sections["identity"]["name"]
                .as_str()
                .unwrap_or("")
                .to_string();
            let kind = if sections["identity"]["is_pathway"] == true {
                "pathway"
            } else {
                "gene group"
            };
            return Ok(Envelope::new(T, &self.release)
                .summary(format!(
                    "{id} ({label}) is a {kind} with {} member(s) shown{}.",
                    sections["members"]["count_shown"],
                    if sections["members"]["has_more"] == true {
                        "; more available with offset"
                    } else {
                        ""
                    }
                ))
                .link("report", report_link(&id))
                .field("id", json!(id))
                .field("type", json!("gene_group"))
                .field("offset", json!(offset))
                .field("sections", Value::Object(sections))
                .finish());
        }
        let rows = ctx.query("groups/for_gene", &[&id]).await?;
        let all: Vec<Value> = rows
            .iter()
            .map(|r| {
                let gid: String = r.get("id");
                json!({
                    "id": gid, "symbol": r.get::<_, Option<String>>("symbol"), "name": r.get::<_, Option<String>>("name"),
                    "is_pathway": r.get::<_, Option<bool>>("is_pathway").unwrap_or(false),
                    "membership": r.get::<_, String>("membership"),
                })
            })
            .collect();
        let (pathways, groups): (Vec<Value>, Vec<Value>) =
            all.into_iter().partition(|g| g["is_pathway"] == true);
        let symbol = st.symbol.map(|s| strip_markup(&s)).unwrap_or_default();
        Ok(Envelope::new(T, &self.release)
            .summary(format!(
                "{id} ({symbol}) is in {} pathway(s) and {} gene group(s).",
                pathways.len(),
                groups.len()
            ))
            .link("report", report_link(&id))
            .field("id", json!(id))
            .field("symbol", json!(symbol))
            .field("pathways", json!(pathways))
            .field("groups", json!(groups))
            .finish())
    }
}
