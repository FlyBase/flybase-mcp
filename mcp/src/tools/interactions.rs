use crate::backends::cache::ResponseCache;
use crate::{
    backends::chado::Chado,
    error::{ToolError, ToolResult},
    limits::clamp_limit,
    output::{Envelope, complete, report_link},
    report::strip_markup,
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
use serde_json::{Value, json};

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Physical,
    Genetic,
    #[default]
    Both,
}

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum InteractionDetail {
    #[default]
    Summary,
    Full,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InteractionsParams {
    /// Gene (FBgn) or allele (FBal) ID, or unambiguous Dmel symbol, synonym, or CG/CR ID (e.g. dpp, rut, Notch).
    pub id: String,
    /// physical, genetic, or both (default both).
    pub kind: Option<Kind>,
    /// summary (default: partner-grouped counts/refs) or full (per-assay rows with detection/comments).
    pub detail: Option<InteractionDetail>,
    /// Items per page for each kind (default 10 when kind=both, 25 otherwise; max 100).
    pub limit: Option<u32>,
    /// Items to skip in each list.
    pub offset: Option<u32>,
}

fn opt_str(r: &tokio_postgres::Row, col: &str) -> Option<String> {
    r.get::<_, Option<String>>(col).map(|s| strip_markup(&s))
}

#[tool_router(router = tool_router_interactions, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "get_interactions",
        description = "Physical (protein-protein) and genetic interactions for a gene or allele (ID or unambiguous Dmel symbol, synonym, or CG/CR ID). Default detail=summary groups repeated assays by partner; pass detail=full for per-assay detection methods and curator comments. One hop only."
    )]
    pub async fn get_interactions(
        &self,
        Parameters(p): Parameters<InteractionsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "get_interactions";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.interactions_impl(p).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn interactions_impl(&self, p: InteractionsParams) -> ToolResult<CallToolResult> {
        const T: &str = "get_interactions";
        let raw = normalize_fb_prefix(p.id.trim()).into_owned();
        let input = if looks_like_fb_id(&raw) {
            if !(raw.starts_with("FBgn") || raw.starts_with("FBal")) || raw.len() != 11 {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "id",
                    message: format!("'{raw}' must be a gene (FBgn) or allele (FBal) ID"),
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
                Some(&["gene", "allele"]),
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
                            "'{raw}' must be a gene (FBgn), allele (FBal), or unambiguous Dmel symbol"
                        ),
                    });
                }
            }
        };
        let kind = p.kind.unwrap_or_default();
        let detail = p.detail.unwrap_or_default();
        let default_lim = if kind == Kind::Both { 10 } else { 25 };
        let limit = match p.limit {
            Some(l) => clamp_limit(Some(l)),
            None => default_lim,
        };
        let offset = i64::from(p.offset.unwrap_or(0));
        if offset + limit > MAX_OFFSET {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "offset",
                message: format!("offset + limit may not exceed {MAX_OFFSET}"),
            });
        }
        let st = resolve_ids(&self.chado, T, std::slice::from_ref(&input))
            .await?
            .remove(0);
        let id = match st.status {
            "current" | "updated" => st.current_ids[0].clone(),
            _ => {
                return Err(ToolError::NotFound {
                    tool: T,
                    message: format!("{input} is not a current gene or allele ID; use resolve"),
                });
            }
        };
        let is_allele = id.starts_with("FBal");
        let fetch = limit + 1;
        let conn = self.chado.get(T).await?;
        let (gene_id, gene_symbol, allele_symbol) = if is_allele {
            let r = Chado::query_on(&conn, T, "report/allele/gene", &[&id]).await?;
            let r = r.first().ok_or_else(|| ToolError::NotFound {
                tool: T,
                message: format!("{id} has no gene"),
            })?;
            (
                r.get::<_, String>("id"),
                r.get::<_, Option<String>>("symbol"),
                st.symbol.clone(),
            )
        } else {
            (id.clone(), st.symbol.clone(), None)
        };
        let mut env = Envelope::new(T, &self.release)
            .link("report", report_link(&id))
            .field("id", json!(id))
            .field("gene", json!({"id": gene_id, "symbol": gene_symbol}))
            .field("offset", json!(offset));
        let mut parts: Vec<String> = Vec::new();
        if matches!(kind, Kind::Physical | Kind::Both) {
            let query = if detail == InteractionDetail::Summary {
                "interactions/physical_summary"
            } else {
                "interactions/physical"
            };
            let rows = Chado::query_on(&conn, T, query, &[&gene_id, &fetch, &offset]).await?;
            let has_more = rows.len() as i64 > limit;
            let items: Vec<Value> = if detail == InteractionDetail::Summary {
                rows.iter()
                    .take(limit as usize)
                    .map(|r| {
                        let mut obj = serde_json::Map::new();
                        obj.insert("partner_id".into(), json!(r.get::<_, String>("partner_id")));
                        if let Some(s) = opt_str(r, "partner_symbol") {
                            obj.insert("partner_symbol".into(), json!(s));
                        }
                        obj.insert("assays".into(), json!(r.get::<_, i64>("assays")));
                        obj.insert("types".into(), json!(r.get::<_, Vec<String>>("types")));
                        let refs: Vec<String> = r.get("refs");
                        if !refs.is_empty() {
                            let total_refs = refs.len();
                            obj.insert("references".into(), json!(&refs[..total_refs.min(5)]));
                            if total_refs > 5 {
                                obj.insert("reference_count".into(), json!(total_refs));
                            }
                        }
                        Value::Object(obj)
                    })
                    .collect()
            } else {
                rows.iter()
                    .take(limit as usize)
                    .map(|r| {
                        let mut obj = serde_json::Map::new();
                        obj.insert(
                            "interaction".into(),
                            json!(r.get::<_, String>("interaction")),
                        );
                        obj.insert("type".into(), json!(r.get::<_, String>("type")));
                        obj.insert("partner_id".into(), json!(r.get::<_, String>("partner_id")));
                        if let Some(s) = opt_str(r, "partner_symbol") {
                            obj.insert("partner_symbol".into(), json!(s));
                        }
                        if let Some(s) = opt_str(r, "role") {
                            obj.insert("role".into(), json!(s));
                        }
                        if let Some(s) = opt_str(r, "partner_role") {
                            obj.insert("partner_role".into(), json!(s));
                        }
                        if let Some(s) = opt_str(r, "detection") {
                            obj.insert("detection".into(), json!(s));
                        }
                        if let Some(s) = opt_str(r, "refs") {
                            obj.insert("references".into(), json!(s));
                        }
                        if let Some(s) = opt_str(r, "comment") {
                            obj.insert("comment".into(), json!(s));
                        }
                        Value::Object(obj)
                    })
                    .collect()
            };
            let next_offset = has_more.then_some(offset + items.len() as i64);
            parts.push(format!(
                "{} physical {}{}",
                items.len(),
                if detail == InteractionDetail::Summary {
                    "partner(s)"
                } else {
                    "interaction(s)"
                },
                if has_more { " (more with offset)" } else { "" }
            ));
            env = env.field(
                "physical",
                json!({"items": items, "has_more": has_more, "next_offset": next_offset}),
            );
            if is_allele {
                env = env.field(
                    "note",
                    json!(format!(
                        "physical interactions are recorded at gene level; showing {gene_id}"
                    )),
                );
            }
        }
        if matches!(kind, Kind::Genetic | Kind::Both) {
            let (query, label) = if is_allele {
                (
                    "interactions/genetic_allele",
                    "allele-level genetic comparison(s)",
                )
            } else if detail == InteractionDetail::Summary {
                ("interactions/genetic_gene_summary", "genetic partner(s)")
            } else {
                ("interactions/genetic_gene", "genetic interaction(s)")
            };
            let rows = Chado::query_on(&conn, T, query, &[&id, &fetch, &offset]).await?;
            let has_more = rows.len() as i64 > limit;
            let items: Vec<Value> = if !is_allele && detail == InteractionDetail::Summary {
                rows.iter()
                    .take(limit as usize)
                    .map(|r| {
                        let mut obj = serde_json::Map::new();
                        obj.insert("partner_id".into(), json!(r.get::<_, String>("partner_id")));
                        if let Some(s) = opt_str(r, "partner_symbol") {
                            obj.insert("partner_symbol".into(), json!(s));
                        }
                        obj.insert("records".into(), json!(r.get::<_, i64>("records")));
                        obj.insert(
                            "directions".into(),
                            json!(r.get::<_, Vec<String>>("directions")),
                        );
                        let refs: Vec<String> = r.get("refs");
                        if !refs.is_empty() {
                            let total_refs = refs.len();
                            obj.insert("references".into(), json!(&refs[..total_refs.min(5)]));
                            if total_refs > 5 {
                                obj.insert("reference_count".into(), json!(total_refs));
                            }
                        }
                        Value::Object(obj)
                    })
                    .collect()
            } else {
                rows.iter()
                    .take(limit as usize)
                    .map(|r| {
                        let mut obj = serde_json::Map::new();
                        if is_allele {
                            if let Some(s) = opt_str(r, "genotype") {
                                obj.insert("genotype".into(), json!(s));
                            }
                            if let Some(s) = opt_str(r, "compared_with") {
                                obj.insert("compared_with".into(), json!(s));
                            }
                            obj.insert("side".into(), json!(r.get::<_, String>("side")));
                            if let Some(s) = opt_str(r, "phenotype") {
                                obj.insert("phenotype".into(), json!(s));
                            }
                            if let Some(s) = opt_str(r, "outcome") {
                                obj.insert("outcome".into(), json!(s));
                            }
                            obj.insert("reference".into(), json!(r.get::<_, String>("reference")));
                            if let Some(s) = r.get::<_, Option<String>>("miniref") {
                                obj.insert("citation".into(), json!(s));
                            }
                        } else {
                            obj.insert(
                                "partner_id".into(),
                                json!(r.get::<_, String>("partner_id")),
                            );
                            if let Some(s) = opt_str(r, "partner_symbol") {
                                obj.insert("partner_symbol".into(), json!(s));
                            }
                            obj.insert("direction".into(), json!(r.get::<_, String>("direction")));
                            if let Some(s) = opt_str(r, "allele") {
                                obj.insert("allele".into(), json!(s));
                            }
                            if let Some(s) = opt_str(r, "refs") {
                                obj.insert("references".into(), json!(s));
                            }
                        }
                        Value::Object(obj)
                    })
                    .collect()
            };
            let next_offset = has_more.then_some(offset + items.len() as i64);
            parts.push(format!(
                "{} {label}{}",
                items.len(),
                if has_more { " (more with offset)" } else { "" }
            ));
            env = env.field(
                "genetic",
                json!({"items": items, "has_more": has_more, "next_offset": next_offset}),
            );
        }
        let label = allele_symbol
            .or(st.symbol)
            .map(|s| format!(" ({})", strip_markup(&s)))
            .unwrap_or_default();
        env.summary(format!("{id}{label}: {}.", parts.join("; ")))
            .finish_with_truncation(|body| {
                // Shrink whole rows from the larger interaction list and keep next_offset accurate.
                let phys_len = body
                    .get("physical")
                    .and_then(|v| v.get("items"))
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let gen_len = body
                    .get("genetic")
                    .and_then(|v| v.get("items"))
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                let key = if phys_len >= gen_len {
                    "physical"
                } else {
                    "genetic"
                };
                let max_len = phys_len.max(gen_len);
                if max_len <= 1 {
                    return Err(ToolError::LimitExceeded {
                        tool: T,
                        message: "interaction page exceeds the response size limit; retry with a smaller limit".into(),
                    });
                }
                let section = body
                    .get_mut(key)
                    .and_then(Value::as_object_mut)
                    .expect("selected interaction section");
                let arr = section
                    .get_mut("items")
                    .and_then(Value::as_array_mut)
                    .expect("interaction items");
                let keep = arr.len() / 2;
                arr.truncate(keep);
                section.insert("has_more".into(), json!(true));
                section.insert("next_offset".into(), json!(offset + keep as i64));
                Ok(true)
            })
    }
}
