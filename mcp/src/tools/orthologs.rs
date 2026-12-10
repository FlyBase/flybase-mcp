use crate::backends::cache::ResponseCache;
use crate::{
    backends::{chado::Chado, diopt::parse_detail, species::normalize_species},
    error::{ToolError, ToolResult},
    limits::DEFAULT_LIMIT,
    output::{Envelope, complete, report_link},
    server::FlyBaseServer,
    tools::resolve::{looks_like_fb_id, normalize_fb_prefix, resolve_ids, resolve_symbol_to_id},
};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Most orthologs the SQL returns for one gene; the queries fetch one more to detect the cap.
const ORTHOLOG_CAP: usize = 1000;

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OrthologsParams {
    /// Fly gene (FBgn or Dmel symbol/synonym/CG ID like dpp, rut, CG9533), or human gene (symbol like NOTCH1 or HGNC:7881).
    pub id: String,
    /// Species codes to keep (Hsap, Mmus, Drer, Cele, Scer, Dsim, ...). Default: all.
    pub species: Option<Vec<String>>,
    /// Minimum DIOPT score (supporting algorithm count).
    pub min_score: Option<u32>,
    /// Keep only best matches (forward or reverse).
    pub best_only: Option<bool>,
    /// Include supporting DIOPT algorithm names per row (default false).
    pub include_methods: Option<bool>,
    /// Max orthologs per page (default 25, max 1000).
    pub limit: Option<u32>,
    /// Orthologs to skip for pagination.
    pub offset: Option<u32>,
}

struct Ortholog {
    id: String,
    symbol: Option<String>,
    species: String,
    detail: Option<String>,
    hgnc: Option<String>,
    score: Option<i32>,
    omim: Option<String>,
}

impl Ortholog {
    fn json(&self, include_methods: bool) -> Value {
        let d = parse_detail(self.detail.as_deref());
        let mut obj = serde_json::Map::new();
        obj.insert("id".into(), json!(self.id));
        if let Some(sym) = &self.symbol {
            obj.insert("symbol".into(), json!(sym));
        }
        obj.insert("species".into(), json!(self.species));
        if let Some(score) = self.score {
            obj.insert("score".into(), json!(score));
        }
        if d.best_score == Some(true) {
            obj.insert("best_score".into(), json!(true));
        }
        if d.best_score_rev == Some(true) {
            obj.insert("best_score_rev".into(), json!(true));
        }
        if include_methods && !d.methods.is_empty() {
            obj.insert("methods".into(), json!(d.methods));
        }
        if let Some(h) = &self.hgnc {
            obj.insert("hgnc_id".into(), json!(format!("HGNC:{h}")));
        }
        if let Some(omim) = &self.omim {
            obj.insert("omim_phenotypes".into(), json!(omim));
        }
        Value::Object(obj)
    }
}

#[tool_router(router = tool_router_orthologs, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "get_orthologs",
        description = "DIOPT and OrthoDB orthologs of a fly gene (FBgn or Dmel symbol, synonym, or CG/CR annotation ID) across model organisms and human, or fly orthologs of a human gene (symbol or HGNC ID) with OMIM phenotypes. Pass include_methods=true for algorithm names; use search_homologs for score/max_score fractions."
    )]
    pub async fn get_orthologs(
        &self,
        Parameters(p): Parameters<OrthologsParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "get_orthologs";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.orthologs_impl(p).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn orthologs_impl(&self, p: OrthologsParams) -> ToolResult<CallToolResult> {
        const T: &str = "get_orthologs";
        let limit = p
            .limit
            .unwrap_or(DEFAULT_LIMIT)
            .clamp(1, ORTHOLOG_CAP as u32) as usize;
        let offset = p.offset.unwrap_or(0) as usize;
        let include_methods = p.include_methods.unwrap_or(false);
        let mut species: Vec<String> = Vec::new();
        for s in p.species.unwrap_or_default() {
            species.push(normalize_species(&self.chado, T, &s).await?);
        }
        let species_filter: Option<Vec<String>> = (!species.is_empty()).then_some(species.clone());
        let input = normalize_fb_prefix(p.id.trim()).into_owned();
        if input.is_empty() || input.len() > 100 {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "id",
                message: "must be 1 to 100 characters".into(),
            });
        }
        let min_score: Option<i32> = match p.min_score {
            Some(m) if m > i32::MAX as u32 => {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "min_score",
                    message: "too large".into(),
                });
            }
            Some(m) => Some(m as i32),
            None => None,
        };
        let best_only = p.best_only.unwrap_or(false);
        let is_hgnc = input.len() > 5
            && input
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("HGNC:"));
        let mut resolved_gene = if looks_like_fb_id(&input) {
            if !input.starts_with("FBgn") {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "id",
                    message: format!("'{input}' is not a gene ID (FBgn) or human gene"),
                });
            }
            let st = resolve_ids(&self.chado, T, std::slice::from_ref(&input))
                .await?
                .remove(0);
            if !matches!(st.status, "current" | "updated") || st.feature_id.is_none() {
                return Err(ToolError::NotFound {
                    tool: T,
                    message: format!("{input} is not a current gene ID; use resolve"),
                });
            }
            Some(st)
        } else {
            None
        };
        let conn = self.chado.get(T).await?;
        let mut human_row = None;
        if resolved_gene.is_none() {
            let acc = if is_hgnc {
                input.get(5..).unwrap_or_default()
            } else {
                &input
            }
            .to_string();
            let h_rows = Chado::query_on(&conn, T, "orthologs/human_gene", &[&acc]).await?;
            if is_hgnc {
                let mut distinct_fbogs: Vec<tokio_postgres::Row> = Vec::new();
                for row in h_rows {
                    let id: &str = row.get("uniquename");
                    if !distinct_fbogs
                        .iter()
                        .any(|r| r.get::<_, &str>("uniquename") == id)
                    {
                        distinct_fbogs.push(row);
                    }
                }
                if distinct_fbogs.len() == 1 {
                    human_row = Some((distinct_fbogs.remove(0), acc));
                } else if distinct_fbogs.len() > 1 {
                    let opts: Vec<String> = distinct_fbogs
                        .iter()
                        .take(5)
                        .map(|r| {
                            let id: String = r.get("uniquename");
                            let sym: Option<String> = r.get("symbol");
                            format!("{id} ({})", sym.as_deref().unwrap_or(&input))
                        })
                        .collect();
                    return Err(ToolError::InvalidInput {
                        tool: T,
                        arg: "id",
                        message: format!(
                            "'{input}' matches multiple human ortholog records: {}",
                            opts.join(", ")
                        ),
                    });
                } else {
                    return Err(ToolError::NotFound {
                        tool: T,
                        message: format!(
                            "no human gene named '{input}' in FlyBase; use a symbol such as NOTCH1 or an HGNC ID such as HGNC:7881"
                        ),
                    });
                }
            } else {
                // Separate exact-case human symbol matches (`Hsap\<input>`) from case-insensitive
                // matches so an exact-case current Dmel symbol (e.g. `Adcy1`) is not hijacked by
                // case-insensitive human `ADCY1`, while exact-case human `ADCY1`/`TP53`/`NOTCH1`
                // still take precedence over case-insensitive or historical Dmel aliases.
                let expected_hsap = format!("Hsap\\{input}");
                let mut exact_human_rows: Vec<tokio_postgres::Row> = Vec::new();
                let mut ci_human_rows: Vec<tokio_postgres::Row> = Vec::new();
                for row in h_rows {
                    let id: &str = row.get("uniquename");
                    let is_exact = row
                        .get::<_, Option<&str>>("symbol")
                        .is_some_and(|s| s == expected_hsap);
                    if is_exact {
                        if !exact_human_rows
                            .iter()
                            .any(|r| r.get::<_, &str>("uniquename") == id)
                        {
                            exact_human_rows.push(row);
                        }
                    } else if !ci_human_rows
                        .iter()
                        .any(|r| r.get::<_, &str>("uniquename") == id)
                    {
                        ci_human_rows.push(row);
                    }
                }
                let exact_human = match exact_human_rows.len() {
                    0 => None,
                    1 => Some(exact_human_rows.remove(0)),
                    _ => {
                        let opts: Vec<String> = exact_human_rows
                            .iter()
                            .take(5)
                            .map(|r| {
                                let id: String = r.get("uniquename");
                                let sym: Option<String> = r.get("symbol");
                                format!("{id} ({})", sym.as_deref().unwrap_or(&input))
                            })
                            .collect();
                        return Err(ToolError::InvalidInput {
                            tool: T,
                            arg: "id",
                            message: format!(
                                "'{input}' matches multiple human ortholog records: {}",
                                opts.join(", ")
                            ),
                        });
                    }
                };
                // Check exact-case current Dmel gene symbol alongside the exact human lookup so
                // colliding symbols (e.g. LRP1, CTCF, AGO1, BRCA2) are never silently hijacked.
                drop(conn);
                let exact_dmel = resolve_symbol_to_id(
                    &self.chado,
                    T,
                    "id",
                    &input,
                    Some("Dmel"),
                    Some(&["gene"]),
                    true,
                )
                .await?;
                let wants_dmel_only = species_filter
                    .as_ref()
                    .is_some_and(|s| !s.is_empty() && s.iter().all(|x| x == "Dmel"));
                let wants_non_dmel_only = species_filter
                    .as_ref()
                    .is_some_and(|s| !s.is_empty() && !s.iter().any(|x| x == "Dmel"));
                match (exact_dmel, exact_human) {
                    (Some(fbgn), Some(h_row)) => {
                        if wants_dmel_only {
                            human_row = Some((h_row, acc));
                        } else if wants_non_dmel_only {
                            let st = resolve_ids(&self.chado, T, std::slice::from_ref(&fbgn))
                                .await?
                                .remove(0);
                            if matches!(st.status, "current" | "updated") && st.feature_id.is_some()
                            {
                                resolved_gene = Some(st);
                            }
                        } else {
                            let fbog: String = h_row.get("uniquename");
                            let hsym: Option<String> = h_row.get("symbol");
                            return Err(ToolError::InvalidInput {
                                tool: T,
                                arg: "id",
                                message: format!(
                                    "'{input}' matches both D. melanogaster gene {fbgn} and human gene {} ({fbog}); pass {fbgn} for fly->other orthologs, or specify species=[\"Dmel\"] or an HGNC ID for human->fly orthologs",
                                    hsym.as_deref().unwrap_or(&input)
                                ),
                            });
                        }
                    }
                    (Some(fbgn), None) => {
                        let st = resolve_ids(&self.chado, T, std::slice::from_ref(&fbgn))
                            .await?
                            .remove(0);
                        if matches!(st.status, "current" | "updated") && st.feature_id.is_some() {
                            resolved_gene = Some(st);
                        }
                    }
                    (None, Some(h_row)) => {
                        human_row = Some((h_row, acc));
                    }
                    (None, None) => {
                        // Case-insensitive human symbols (e.g. `notch1`, `tp53`) take precedence
                        // over historical/wrong-case Dmel aliases unless the caller explicitly
                        // restricted output species to non-Dmel (fly->other orthologs only).
                        if !wants_non_dmel_only && !ci_human_rows.is_empty() {
                            if ci_human_rows.len() == 1 {
                                human_row = Some((ci_human_rows.remove(0), acc));
                            } else {
                                let opts: Vec<String> = ci_human_rows
                                    .iter()
                                    .take(5)
                                    .map(|r| {
                                        let id: String = r.get("uniquename");
                                        let sym: Option<String> = r.get("symbol");
                                        format!("{id} ({})", sym.as_deref().unwrap_or(&input))
                                    })
                                    .collect();
                                return Err(ToolError::InvalidInput {
                                    tool: T,
                                    arg: "id",
                                    message: format!(
                                        "'{input}' matches multiple human ortholog records: {}",
                                        opts.join(", ")
                                    ),
                                });
                            }
                        } else if let Some(fbgn) = resolve_symbol_to_id(
                            &self.chado,
                            T,
                            "id",
                            &input,
                            Some("Dmel"),
                            Some(&["gene"]),
                            false,
                        )
                        .await?
                        {
                            let st = resolve_ids(&self.chado, T, std::slice::from_ref(&fbgn))
                                .await?
                                .remove(0);
                            if matches!(st.status, "current" | "updated") && st.feature_id.is_some()
                            {
                                resolved_gene = Some(st);
                            }
                        } else if ci_human_rows.len() == 1 {
                            // Caller passed non-Dmel species with a human-only query (e.g. `notch1`,
                            // `species=["Mmus"]`): route to human so finish_orthologs returns the
                            // directional species guidance error.
                            human_row = Some((ci_human_rows.remove(0), acc));
                        } else if ci_human_rows.len() > 1 {
                            let opts: Vec<String> = ci_human_rows
                                .iter()
                                .take(5)
                                .map(|r| {
                                    let id: String = r.get("uniquename");
                                    let sym: Option<String> = r.get("symbol");
                                    format!("{id} ({})", sym.as_deref().unwrap_or(&input))
                                })
                                .collect();
                            return Err(ToolError::InvalidInput {
                                tool: T,
                                arg: "id",
                                message: format!(
                                    "'{input}' matches multiple human ortholog records: {}",
                                    opts.join(", ")
                                ),
                            });
                        }
                    }
                }
                if resolved_gene.is_none() && human_row.is_none() {
                    return Err(ToolError::NotFound {
                        tool: T,
                        message: format!(
                            "no fly or human gene named '{input}' in FlyBase; use a fly symbol (dpp), FBgn ID, human symbol (NOTCH1), or HGNC ID (HGNC:7881)"
                        ),
                    });
                }
                let conn2 = self.chado.get(T).await?;
                return self
                    .finish_orthologs(
                        &conn2,
                        resolved_gene,
                        human_row,
                        is_hgnc,
                        species_filter,
                        min_score,
                        best_only,
                        include_methods,
                        limit,
                        offset,
                    )
                    .await;
            }
        }
        self.finish_orthologs(
            &conn,
            resolved_gene,
            human_row,
            is_hgnc,
            species_filter,
            min_score,
            best_only,
            include_methods,
            limit,
            offset,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_orthologs(
        &self,
        conn: &deadpool_postgres::Object,
        resolved_gene: Option<crate::tools::resolve::IdStatus>,
        human_row: Option<(tokio_postgres::Row, String)>,
        is_hgnc: bool,
        species_filter: Option<Vec<String>>,
        min_score: Option<i32>,
        best_only: bool,
        include_methods: bool,
        limit: usize,
        offset: usize,
    ) -> ToolResult<CallToolResult> {
        const T: &str = "get_orthologs";
        let feature_id = resolved_gene.as_ref().and_then(|st| st.feature_id);
        let metadata = Chado::query_on(conn, T, "orthologs/query_context", &[&feature_id]).await?;
        let file_loaded: bool = metadata[0].get("loaded");
        let (query, rows): (Value, Vec<Ortholog>) = if let Some(st) = resolved_gene {
            let species: Option<String> = metadata[0].get("source_species");
            let rows = Chado::query_on(
                conn,
                T,
                "orthologs/by_gene",
                &[&feature_id, &species_filter, &min_score, &best_only],
            )
            .await?;
            let list = rows
                .iter()
                .map(|r| Ortholog {
                    id: r.get("ortholog_id"),
                    symbol: r.get("symbol"),
                    species: r.get("species"),
                    detail: r.get("detail"),
                    hgnc: r.get("hgnc"),
                    score: r.get("score"),
                    omim: r.get("omim_phenotypes"),
                })
                .collect();
            (
                json!({"id": st.current_ids[0], "symbol": st.symbol, "species": species}),
                list,
            )
        } else {
            let (h, acc) = human_row.expect("human row present when resolved_gene is None");
            let fbog: String = h.get("uniquename");
            if species_filter
                .as_ref()
                .is_some_and(|s| !s.iter().any(|x| x == "Dmel"))
            {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "species",
                    message:
                        "a human query returns D. melanogaster genes; omit species or pass Dmel"
                            .into(),
                });
            }
            let rows = Chado::query_on(
                conn,
                T,
                "orthologs/by_human",
                &[&fbog, &min_score, &best_only],
            )
            .await?;
            let list = rows
                .iter()
                .map(|r| Ortholog {
                    id: r.get("gene_id"),
                    symbol: r.get("symbol"),
                    species: "Dmel".into(),
                    detail: r.get("detail"),
                    hgnc: is_hgnc.then_some(acc.clone()),
                    score: r.get("score"),
                    omim: r.get("omim_phenotypes"),
                })
                .collect();
            (
                json!({"id": fbog, "symbol": h.get::<_, Option<String>>("symbol"), "species": "Hsap"}),
                list,
            )
        };
        let capped = rows.len() > ORTHOLOG_CAP;
        let available = rows.len().min(ORTHOLOG_CAP);
        let orthologs: Vec<Value> = rows
            .iter()
            .take(ORTHOLOG_CAP)
            .skip(offset)
            .take(limit)
            .map(|o| o.json(include_methods))
            .collect();
        let has_more = offset + orthologs.len() < available;
        let next_offset = has_more.then_some(offset + orthologs.len());
        let summary = format!(
            "{}{} ortholog(s) of {} ({}){}; showing {}{}.{}",
            if capped { "more than " } else { "" },
            available,
            query["id"].as_str().unwrap_or(""),
            query["symbol"].as_str().unwrap_or(""),
            match &species_filter {
                Some(s) => format!(" in {}", s.join(", ")),
                None => String::new(),
            },
            orthologs.len(),
            if has_more { " (more with offset)" } else { "" },
            if capped {
                format!(" Only top {ORTHOLOG_CAP} available; narrow with species or min_score.")
            } else {
                String::new()
            }
        );
        let mut env = Envelope::new(T, &self.release)
            .summary(summary)
            .link("report", report_link(query["id"].as_str().unwrap_or("")))
            .field("query", query)
            .field("orthologs", json!(orthologs))
            .field("count", json!(available))
            .field("has_more", json!(has_more))
            .field("diopt_file_loaded", json!(file_loaded));
        if let Some(next) = next_offset {
            env = env.field("next_offset", json!(next));
        }
        if capped {
            env = env.field("capped", json!(true));
        }
        env.finish_with_truncation(|body| {
            let Some(arr) = body.get_mut("orthologs").and_then(Value::as_array_mut) else {
                return Ok(false);
            };
            if arr.len() <= 1 {
                return Ok(false);
            }
            let keep = arr.len() / 2;
            arr.truncate(keep);
            body["has_more"] = json!(true);
            body["next_offset"] = json!(offset + keep);
            Ok(true)
        })
    }
}
