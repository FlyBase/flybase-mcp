use crate::{
    backends::{
        cache::ResponseCache,
        expression_tools::{TOOL, View},
    },
    error::{ToolError, ToolResult},
    limits::clamp_limit,
    output::{Envelope, complete},
    server::FlyBaseServer,
    tools::resolve::{looks_like_fb_id, normalize_fb_prefix, resolve_ids, resolve_symbol_to_id},
};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpressionToolParams {
    /// Developmental stage term ID (FBdv).
    pub stage: Option<String>,
    /// Stage qualifier term ID (FBbt, FBdv, FBcv or DO).
    pub stage_qualifier: Option<String>,
    /// Anatomy term ID (FBbt), including anatomical context recorded in the FlyBase “of” field.
    pub anatomy: Option<String>,
    /// Anatomical qualifier, for example the FBcv term for dorsal.
    pub anatomy_qualifier: Option<String>,
    /// Subcellular expression term ID in the published pattern index (FBbt in FB2026_03).
    pub subcellular: Option<String>,
    /// Qualifier for subcellular expression.
    pub subcellular_qualifier: Option<String>,
    /// Return distinct alleles (default), observations with citations, or split_system_combinations.
    pub result_type: Option<View>,
    /// Restrict to results supported by this associated FBal ID or unambiguous Dmel allele symbol/synonym.
    pub allele_id: Option<String>,
    /// Rows per page (default 25, max 100).
    pub limit: Option<u32>,
    /// Start at this row, using next_offset from the previous page.
    pub offset: Option<u32>,
}

fn invalid(arg: &'static str, message: &str) -> ToolError {
    ToolError::InvalidInput {
        tool: TOOL,
        arg,
        message: message.into(),
    }
}

impl ExpressionToolParams {
    fn terms(&self) -> ToolResult<Vec<(u8, String)>> {
        let mut terms = Vec::new();
        for (pos, field, value) in [
            (1, "stage", &self.stage),
            (2, "stage_qualifier", &self.stage_qualifier),
            (3, "anatomy", &self.anatomy),
            (4, "anatomy_qualifier", &self.anatomy_qualifier),
            (5, "subcellular", &self.subcellular),
            (6, "subcellular_qualifier", &self.subcellular_qualifier),
        ] {
            let Some(value) = value else { continue };
            let Some((ns, acc)) = value.split_once(':') else {
                return Err(invalid(field, "supply an exact vocabulary term ID"));
            };
            let namespace_ok = match pos {
                1 => ns == "FBdv",
                3 => ns == "FBbt",
                _ => matches!(ns, "FBbt" | "FBdv" | "FBcv" | "DO"),
            };
            if !namespace_ok
                || acc.is_empty()
                || acc.len() > 10
                || !acc.bytes().all(|c| c.is_ascii_digit())
            {
                return Err(invalid(
                    field,
                    "supply a vocabulary ID appropriate to this expression field",
                ));
            }
            terms.push((pos, value.clone()));
        }
        if self.stage.is_none() && self.anatomy.is_none() && self.subcellular.is_none() {
            return Err(invalid(
                "stage",
                "supply at least one stage, anatomy, or subcellular term",
            ));
        }
        Ok(terms)
    }
}

#[tool_router(router = tool_router_expression_tools, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "find_expression_tools",
        description = "Find alleles associated with released expression patterns by stage, anatomy, subcellular location and qualifiers. Supply one or more exact vocabulary term IDs; every criterion must match the same indexed pattern, including its published ancestor terms. Use result_type=observations for the original insertion or construct, expression record and publications. Use result_type=split_system_combinations for curated combinations with matching component alleles. A component hit alone does not establish expression of the combined genotype. Page with next_offset."
    )]
    pub async fn find_expression_tools(
        &self,
        Parameters(p): Parameters<ExpressionToolParams>,
    ) -> Result<CallToolResult, ErrorData> {
        let started = std::time::Instant::now();
        let res = async {
            let terms = p.terms()?;
            let key = ResponseCache::key(TOOL, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let index = self.expression_tools.as_ref().ok_or_else(|| {
                        ToolError::BackendUnavailable {
                            tool: TOOL,
                            message: "the release expression tool index is not configured".into(),
                        }
                    })?;
                    let allele_id = match p.allele_id.as_deref() {
                        None => None,
                        Some(raw) => {
                            let trimmed = raw.trim();
                            if trimmed.is_empty() || trimmed.len() > 200 {
                                return Err(invalid(
                                    "allele_id",
                                    "supply an FBal ID or unambiguous Dmel allele symbol (1 to 200 bytes)",
                                ));
                            }
                            let norm = normalize_fb_prefix(trimmed).into_owned();
                            let is_fbal = norm.strip_prefix("FBal").is_some_and(|s| {
                                s.len() == 7 && s.bytes().all(|c| c.is_ascii_digit())
                            });
                            if is_fbal {
                                let _db_permit = self.limits.light(TOOL).await?;
                                let st = resolve_ids(&self.chado, TOOL, std::slice::from_ref(&norm))
                                    .await?
                                    .remove(0);
                                match st.status {
                                    "current" | "updated" => Some(st.current_ids[0].clone()),
                                    "split" => {
                                        return Err(ToolError::InvalidInput {
                                            tool: TOOL,
                                            arg: "allele_id",
                                            message: format!(
                                                "{norm} was split into {}; pick one",
                                                st.current_ids.join(", ")
                                            ),
                                        });
                                    }
                                    _ => Some(norm),
                                }
                            } else if looks_like_fb_id(&norm) {
                                return Err(invalid(
                                    "allele_id",
                                    "supply an FBal ID or unambiguous Dmel allele symbol",
                                ));
                            } else {
                                let _db_permit = self.limits.light(TOOL).await?;
                                match resolve_symbol_to_id(
                                    &self.chado,
                                    TOOL,
                                    "allele_id",
                                    trimmed,
                                    Some("Dmel"),
                                    Some(&["allele"]),
                                    false,
                                )
                                .await?
                                {
                                    Some(resolved) => Some(resolved),
                                    None => {
                                        return Err(invalid(
                                            "allele_id",
                                            "supply an FBal ID or unambiguous Dmel allele symbol/synonym",
                                        ));
                                    }
                                }
                            }
                        }
                    };
                    let permit = self.limits.heavy(TOOL).await?;
                    let page = index
                        .page(
                            terms,
                            p.result_type.unwrap_or_default(),
                            allele_id,
                            clamp_limit(p.limit) as usize,
                            p.offset.unwrap_or(0),
                            permit,
                        )
                        .await?;
                    let mut env = Envelope::new(TOOL, &self.release).summary(format!(
                        "{} matching record(s) on this page.",
                        page["count_shown"]
                    ));
                    for (k, v) in page.as_object().expect("page is an object") {
                        env = env.field(k, v.clone());
                    }
                    Ok(env.finish())
                })
                .await
        }
        .await;
        Ok(complete(TOOL, started, res))
    }
}
