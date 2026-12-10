mod bin_search;
use crate::backends::cache::ResponseCache;
use crate::{
    backends::{chado::Chado, species::normalize_species},
    error::{ToolError, ToolResult},
    limits::clamp_limit,
    output::{Envelope, complete, report_link},
    server::FlyBaseServer,
    tools::search::MAX_OFFSET,
};
use bin_search::BinCondition;
use deadpool_postgres::Object;
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_CONDITIONS: usize = 10;

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Operator {
    Gt,
    Gte,
    Lt,
    Lte,
    Eq,
}

impl Operator {
    fn as_str(self) -> &'static str {
        match self {
            Self::Gt => "gt",
            Self::Gte => "gte",
            Self::Lt => "lt",
            Self::Lte => "lte",
            Self::Eq => "eq",
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Condition {
    /// Dataset (FlyAtlas2, modENCODE_development, modENCODE_tissues, modENCODE_treatments, modENCODE_cell_lines).
    pub dataset: String,
    /// Sample name from list_options=true (e.g. Adult_Male_Testis).
    pub sample: String,
    /// Comparison operator.
    pub operator: Operator,
    /// RPKM threshold (stored as whole numbers; prefer gte/lte for ranges).
    pub value: f32,
}

#[derive(Deserialize, Serialize, JsonSchema, Default)]
#[serde(deny_unknown_fields)]
pub struct ProfileSearchParams {
    /// 1–10 RPKM conditions in the same dataset (all must match).
    pub conditions: Option<Vec<Condition>>,
    /// Published modENCODE bin thresholds (1–8); use instead of conditions.
    pub bin_conditions: Option<Vec<BinCondition>>,
    /// Species (Dmel only).
    pub species: Option<String>,
    /// Page size (default 25, max 100).
    pub limit: Option<u32>,
    /// Pagination offset (offset + limit <= 10,000 for RPKM search).
    pub offset: Option<u32>,
    /// List datasets, samples, and expression bin groups.
    pub list_options: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct Dataset {
    pub dataset: String,
    pub project_id: String,
    pub project_name: String,
    pub samples: Vec<String>,
    pub gene_count: i32,
    pub value_type: String,
}

/// The dataset catalog (five rows) on the caller's connection.
pub async fn datasets(conn: &Object, tool: &'static str) -> ToolResult<Vec<Dataset>> {
    let rows = Chado::query_on(conn, tool, "rnaseq/datasets", &[]).await?;
    Ok(rows
        .iter()
        .map(|r| Dataset {
            dataset: r.get("dataset"),
            project_id: r.get("project_id"),
            project_name: r.get("project_name"),
            samples: r.get("samples"),
            gene_count: r.get("gene_count"),
            value_type: r.get("value_type"),
        })
        .collect())
}

pub fn dataset_json(d: &Dataset) -> Value {
    json!({"dataset": d.dataset, "project_id": d.project_id, "project_name": d.project_name, "samples": d.samples,
           "gene_count": d.gene_count, "value_type": d.value_type, "link": report_link(&d.project_id)})
}

/// Find a dataset by name (case-insensitive) or explain which exist.
pub fn find_dataset<'a>(
    all: &'a [Dataset],
    name: &str,
    tool: &'static str,
) -> ToolResult<&'a Dataset> {
    all.iter()
        .find(|d| d.dataset.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| ToolError::InvalidInput {
            tool,
            arg: "dataset",
            message: format!(
                "unknown dataset '{name}'; datasets: {} (call with list_options=true for samples)",
                all.iter()
                    .map(|d| d.dataset.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        })
}

/// The threshold as the caller wrote it: f32 to f64 widening would echo 4.1 as 4.099999904632568.
fn echo_value(v: f32) -> Value {
    v.to_string()
        .parse::<f64>()
        .map(|f| json!(f))
        .unwrap_or_else(|_| json!(v))
}

/// Only Dmel has profiles; anything else is invalid input, and an absent species means Dmel.
async fn require_dmel(chado: &Chado, tool: &'static str, species: Option<&str>) -> ToolResult<()> {
    if let Some(s) = species {
        let canon = normalize_species(chado, tool, s).await?;
        if canon != "Dmel" {
            return Err(ToolError::InvalidInput {
                tool,
                arg: "species",
                message: format!("RNA-seq profiles exist for Dmel only, not {canon}"),
            });
        }
    }
    Ok(())
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SimilarityMethod {
    #[default]
    LogRpkm,
    ExpressionBins,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SimilarGenesParams {
    /// log_rpkm (default) or expression_bins (modENCODE levels 1–8).
    pub method: Option<SimilarityMethod>,
    /// expression_bins: >=2 distinct 1-based positions in expression_bin_samples.
    pub sample_indices: Option<Vec<usize>>,
    /// Gene ID (FBgn) or unambiguous Dmel gene symbol, synonym, or CG/CR annotation ID (required unless list_options=true).
    pub id: Option<String>,
    /// Dataset from list_options=true (required unless list_options=true).
    pub dataset: Option<String>,
    /// Genes to return (default 25, max 100).
    pub limit: Option<u32>,
    /// Minimum Pearson correlation (e.g. 0.9).
    pub min_correlation: Option<f64>,
    /// List datasets and samples.
    pub list_options: Option<bool>,
}

#[tool_router(router = tool_router_rnaseq, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "rnaseq_profile_search",
        description = "Find D. melanogaster genes matching RNA-seq RPKM conditions (FlyAtlas2 or modENCODE) or published modENCODE bin_conditions (1–8). Ordered by first condition descending. Use list_options=true for datasets and samples. For one gene's RPKM expression values, use get_report(sections=[\"flyatlas2\"]) or modencode_* sections."
    )]
    pub async fn rnaseq_profile_search(
        &self,
        Parameters(p): Parameters<ProfileSearchParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "rnaseq_profile_search";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.rnaseq_profile_search_impl(p).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn rnaseq_profile_search_impl(
        &self,
        p: ProfileSearchParams,
    ) -> ToolResult<CallToolResult> {
        const T: &str = "rnaseq_profile_search";
        require_dmel(&self.chado, T, p.species.as_deref()).await?;
        if let Some(conditions) = p.bin_conditions.as_deref() {
            if p.conditions.is_some() || p.list_options.unwrap_or(false) {
                return Err(bin_search::invalid(
                    T,
                    "bin_conditions",
                    "use bin_conditions alone with optional species and paging",
                ));
            }
            return self.bin_profile_search(conditions, p.offset, p.limit).await;
        }
        let conn = self.chado.get(T).await?;
        let all = datasets(&conn, T).await?;
        if p.list_options.unwrap_or(false) {
            return Ok(Envelope::new(T, &self.release)
                .summary(format!("{} RNA-seq datasets: {}. Each condition names a dataset and one of its samples.", all.len(), all.iter().map(|d| d.dataset.as_str()).collect::<Vec<_>>().join(", ")))
                .field("datasets", json!(all.iter().map(|d| {
                    let mut option = dataset_json(d);
                    if let Some(bins) = self.expression_bins.as_ref().and_then(|b| b.dataset(&d.dataset)) {
                        option["expression_bin_samples"] = json!(bins.samples);
                        option["expression_bin_groups"] = json!(bins.groups);
                    }
                    option
                }).collect::<Vec<_>>()))
                .finish());
        }
        let conds = p.conditions.unwrap_or_default();
        if conds.is_empty() {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "conditions",
                message:
                    "give at least one condition, or list_options=true to see datasets and samples"
                        .into(),
            });
        }
        if conds.len() > MAX_CONDITIONS {
            return Err(ToolError::LimitExceeded {
                tool: T,
                message: format!("{MAX_CONDITIONS} conditions max per call"),
            });
        }
        let ds = find_dataset(&all, &conds[0].dataset, T)?;
        if conds
            .iter()
            .any(|c| !c.dataset.trim().eq_ignore_ascii_case(&ds.dataset))
        {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "conditions",
                message: "all conditions must use the same dataset; run one call per dataset"
                    .into(),
            });
        }
        let mut samples = Vec::with_capacity(conds.len());
        for c in &conds {
            let s = ds.samples.iter().find(|s| s.eq_ignore_ascii_case(c.sample.trim())).ok_or_else(|| ToolError::InvalidInput {
                tool: T,
                arg: "conditions",
                message: format!("'{}' is not a sample of {}; call with list_options=true for the {} sample names", c.sample, ds.dataset, ds.samples.len()),
            })?;
            if !c.value.is_finite() || c.value < 0.0 {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "conditions",
                    message: "value must be a non-negative number".into(),
                });
            }
            samples.push(s.clone());
        }
        let ops: Vec<String> = conds
            .iter()
            .map(|c| c.operator.as_str().to_string())
            .collect();
        let values: Vec<f32> = conds.iter().map(|c| c.value).collect();
        let limit = clamp_limit(p.limit);
        let offset = i64::from(p.offset.unwrap_or(0));
        if offset + limit > MAX_OFFSET {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "offset",
                message: format!("offset + limit may not exceed {MAX_OFFSET}"),
            });
        }
        let fetch = limit + 1;
        let dataset = ds.dataset.clone();
        let rows = Chado::query_on(
            &conn,
            T,
            "rnaseq/search",
            &[&dataset, &samples, &ops, &values, &fetch, &offset],
        )
        .await?;
        // The query always returns at least one row carrying the total; an empty page is one row with a NULL gene_id.
        let total = rows.first().map(|r| r.get::<_, i64>("total")).unwrap_or(0);
        let page: Vec<_> = rows
            .iter()
            .filter(|r| r.get::<_, Option<String>>("gene_id").is_some())
            .collect();
        let has_more = page.len() as i64 > limit;
        let genes: Vec<Value> = page
            .iter()
            .take(limit as usize)
            .map(|r| {
                let id: String = r.get("gene_id");
                let values: Value = r
                    .get::<_, Option<String>>("values")
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or(Value::Null);
                json!({"id": id, "symbol": r.get::<_, Option<String>>("symbol"), "values": values})
            })
            .collect();
        let echo: Vec<Value> = conds.iter().zip(&samples).map(|(c, s)| json!({"dataset": &dataset, "sample": s, "operator": c.operator.as_str(), "value": echo_value(c.value)})).collect();
        let summary = if total == 0 {
            format!("No {dataset} genes meet all {} condition(s).", conds.len())
        } else if genes.is_empty() {
            format!(
                "{total} {dataset} gene(s) meet all {} condition(s); this page is empty (offset {offset}).",
                conds.len()
            )
        } else {
            format!(
                "{} of {total} {dataset} gene(s) meeting all {} condition(s){}; first: {} ({}).",
                genes.len(),
                conds.len(),
                if has_more { ", more with offset" } else { "" },
                genes[0]["id"].as_str().unwrap_or(""),
                genes[0]["symbol"].as_str().unwrap_or("")
            )
        };
        let mut env = Envelope::new(T, &self.release)
            .summary(summary)
            .field("dataset", json!(dataset))
            .field("conditions", json!(echo))
            .field("genes", json!(genes))
            .field("total", json!(total))
            .field("has_more", json!(has_more))
            .field("offset", json!(offset))
            .link("dataset_report", report_link(&ds.project_id));
        if let Some(first) = genes.first().and_then(|g| g["link"].as_str()) {
            env = env.link("first_report", first.to_string());
        }
        Ok(env.finish())
    }

    #[tool(
        name = "rnaseq_similar_genes",
        description = "Rank D. melanogaster genes by Pearson correlation across a dataset. With expression_bins, sample_indices can select a subset. Default log_rpkm uses log2(RPKM + 1) and excludes constant profiles. Choose expression_bins for the modENCODE website similarity ranking on published levels 1–8, where constant profiles score zero. Both methods exclude the seed, return r on [-1,1], and break equal scores by gene ID. The website displays 100 times r and considers the seed. Use when you want co-expressed genes; use rnaseq_profile_search for threshold conditions on named samples."
    )]
    pub async fn rnaseq_similar_genes(
        &self,
        Parameters(p): Parameters<SimilarGenesParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "rnaseq_similar_genes";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.rnaseq_similar_genes_impl(p).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn rnaseq_similar_genes_impl(&self, p: SimilarGenesParams) -> ToolResult<CallToolResult> {
        const T: &str = "rnaseq_similar_genes";
        use crate::backends::cache::{Matrix, MatrixRow};
        use crate::tools::resolve::normalize_fb_prefix;
        let all = {
            let conn = self.chado.get(T).await?;
            datasets(&conn, T).await?
        };
        if p.list_options.unwrap_or(false) {
            return Ok(Envelope::new(T, &self.release)
                .summary(format!("{} RNA-seq datasets.", all.len()))
                .field(
                    "datasets",
                    json!(
                        all.iter()
                            .map(|ds| {
                                let mut entry = dataset_json(ds);
                                entry["methods"] = json!(["log_rpkm"]);
                                if let Some(bins) = self
                                    .expression_bins
                                    .as_ref()
                                    .and_then(|b| b.dataset(&ds.dataset))
                                {
                                    entry["methods"] = json!(["log_rpkm", "expression_bins"]);
                                    entry["expression_bin_samples"] = json!(bins.samples);
                                    entry["expression_bin_groups"] = json!(bins.groups);
                                    entry["expression_bin_gene_count"] = json!(bins.count());
                                }
                                entry
                            })
                            .collect::<Vec<_>>()
                    ),
                )
                .finish());
        }
        let raw_id = p.id.as_deref().unwrap_or("").trim();
        let norm = normalize_fb_prefix(raw_id).into_owned();
        let id = if norm.starts_with("FBgn")
            && norm.len() == 11
            && norm[4..].bytes().all(|b| b.is_ascii_digit())
        {
            let st =
                crate::tools::resolve::resolve_ids(&self.chado, T, std::slice::from_ref(&norm))
                    .await?
                    .remove(0);
            match st.status {
                "current" | "updated" => st.current_ids[0].clone(),
                "split" => {
                    return Err(ToolError::InvalidInput {
                        tool: T,
                        arg: "id",
                        message: format!(
                            "{norm} was split into {}; pick one",
                            st.current_ids.join(", ")
                        ),
                    });
                }
                _ => norm,
            }
        } else {
            match crate::tools::resolve::resolve_symbol_to_id(
                &self.chado,
                T,
                "id",
                &norm,
                Some("Dmel"),
                Some(&["gene"]),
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
                            "'{raw_id}' is not a gene ID (FBgn + 7 digits) or unambiguous Dmel symbol; use resolve first"
                        ),
                    });
                }
            }
        };
        let ds = find_dataset(&all, p.dataset.as_deref().unwrap_or(""), T)?;
        let conn = self.chado.get(T).await?;
        let dataset = ds.dataset.clone();
        let limit = clamp_limit(p.limit) as usize;
        let min_r = p.min_correlation.unwrap_or(-1.0);
        if !(-1.0..=1.0).contains(&min_r) {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "min_correlation",
                message: "must be between -1 and 1".into(),
            });
        }
        let method = p.method.unwrap_or_default();
        if p.sample_indices.is_some() && method != SimilarityMethod::ExpressionBins {
            return Err(bin_search::invalid(
                T,
                "sample_indices",
                "select method=expression_bins to choose samples",
            ));
        }
        let mut selected_labels = None;
        let (scored, n_samples, genes_compared) = if method == SimilarityMethod::ExpressionBins {
            if ds.dataset == "FlyAtlas2" {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "dataset",
                    message: "expression_bins supports the four modENCODE series".into(),
                });
            }
            let bins =
                self.expression_bins
                    .as_ref()
                    .ok_or_else(|| ToolError::BackendUnavailable {
                        tool: T,
                        message: format!(
                            "release expression bins unavailable for {}",
                            self.release
                        ),
                    })?;
            let data = bins
                .dataset(&dataset)
                .ok_or_else(|| ToolError::InvalidInput {
                    tool: T,
                    arg: "dataset",
                    message: format!("expression_bins is unavailable for {dataset}"),
                })?;
            let indices =
                bin_search::selected_indices(p.sample_indices.as_deref(), data.samples.len())?;
            if p.sample_indices.is_some() {
                selected_labels = Some(
                    indices
                        .iter()
                        .map(|&i| data.samples[i].clone())
                        .collect::<Vec<_>>(),
                );
            }
            let scores =
                data.rank(&id, min_r, limit, &indices)
                    .ok_or_else(|| ToolError::NotFound {
                        tool: T,
                        message: format!("{id} has no binned profile in {dataset}"),
                    })?;
            (scores, indices.len(), data.count() - 1)
        } else {
            let n_samples = ds.samples.len();
            // The loader borrows this call's one connection; later calls never run it.
            let loader_conn = &conn;
            let matrix_dataset = dataset.clone();
            let matrix = self
                .caches
                .matrix
                .get_or_load(&ds.dataset, || async move {
                    let rows = Chado::query_on(loader_conn, T, "rnaseq/matrix", &[&matrix_dataset])
                        .await?;
                    let rows: Vec<MatrixRow> = rows
                        .iter()
                        .map(|r| MatrixRow {
                            gene_id: r.get("gene_id"),
                            vector: r.get("vector"),
                        })
                        .collect();
                    Ok(Matrix::from_rows(&matrix_dataset, n_samples, rows))
                })
                .await?;
            let Some(qi) = matrix.index_of(&id) else {
                let probe =
                    Chado::query_on(&conn, T, "rnaseq/gene_vector", &[&matrix.dataset, &id])
                        .await?;
                return Err(match probe.first() {
                    Some(_) => ToolError::InvalidInput {
                        tool: T,
                        arg: "id",
                        message: format!(
                            "{id} shows no variation across the {} samples of {} (every value is equal), so it cannot be correlated",
                            n_samples, matrix.dataset
                        ),
                    },
                    None => ToolError::NotFound {
                        tool: T,
                        message: format!(
                            "{id} has no complete expression profile in {}; check the ID with resolve",
                            matrix.dataset
                        ),
                    },
                });
            };
            let mut scored = matrix.correlate(qi);
            scored.retain(|(j, r)| *j != qi && *r >= min_r as f32);
            scored.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| matrix.genes[a.0].cmp(&matrix.genes[b.0]))
            });
            scored.truncate(limit);
            let scores = scored
                .into_iter()
                .map(|(j, r)| (matrix.genes[j].clone(), f64::from(r)))
                .collect();
            (scores, n_samples, matrix.genes.len() - 1)
        };
        let mut ids: Vec<String> = scored.iter().map(|(gene, _)| gene.clone()).collect();
        ids.push(id.clone());
        let sym_rows = Chado::query_on(&conn, T, "rnaseq/symbols", &[&ids]).await?;
        let symbols: std::collections::HashMap<String, Option<String>> = sym_rows
            .iter()
            .map(|r| (r.get("uniquename"), r.get("name")))
            .collect();
        let similar: Vec<Value> = scored
            .iter()
            .map(|(g, r)| {
                json!({"id": g, "symbol": symbols.get(g).cloned().flatten(), "correlation": (*r * 10_000.0).round() / 10_000.0})
            })
            .collect();
        let query_symbol = symbols.get(&id).cloned().flatten();
        let summary = match similar.first() {
            Some(top) => format!(
                "{} gene(s) most similar to {id} ({}) across {} {} samples; top: {} ({}) r = {}.",
                similar.len(),
                query_symbol.as_deref().unwrap_or("?"),
                n_samples,
                dataset,
                top["id"].as_str().unwrap_or(""),
                top["symbol"].as_str().unwrap_or(""),
                top["correlation"]
            ),
            None => format!(
                "No gene correlates with {id} at or above {min_r} in {}.",
                dataset
            ),
        };
        let mut query = json!({"id": id, "symbol": query_symbol, "dataset": dataset, "n_samples": n_samples, "genes_compared": genes_compared, "method": method, "seed_included": false});
        if let Some(indices) = &p.sample_indices {
            query["sample_indices"] = json!(indices);
            query["samples"] = json!(selected_labels);
        }
        Ok(Envelope::new(T, &self.release)
            .summary(summary)
            .field("query", query)
            .field("similar", json!(similar))
            .link("report", report_link(&id))
            .link("dataset_report", report_link(&ds.project_id))
            .finish())
    }
}
