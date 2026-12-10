mod annotations;
mod go_evidence;

use crate::backends::{cache::ResponseCache, release_terms::ReleaseTerms};
use crate::{
    error::{ToolError, ToolResult},
    output::{Envelope, complete, cv_term_link},
    report::{
        ReportType,
        cvterm::{CvTerm, canonical_term_id},
        section_error,
    },
    server::FlyBaseServer,
    tools::{resolve::like_escape, search::MAX_OFFSET},
};
use annotations::AnnotationView;
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Vocabulary {
    // Gene Ontology: biological process, molecular function, cellular component.
    Go,
    // FlyBase anatomy (FBbt).
    Anatomy,
    // FlyBase developmental stages (FBdv).
    Development,
    // Disease Ontology (DOID).
    Disease,
    // Sequence Ontology (SO).
    Sequence,
    // FlyBase miscellaneous CV (FBcv): phenotypic classes, experimental assays, and so on.
    Misc,
    // PSI-MI interaction detection methods and roles.
    PsiMi,
    // FlyBase stock vocabulary (FBsv).
    Stock,
    // FlyBase release slice of ChEBI Application and Biological Role terms.
    Chebi,
    // Imaging Methods (FBbi) terms in this FlyBase release.
    Fbbi,
}

impl Vocabulary {
    pub const ALL: &[Vocabulary] = &[
        Self::Go,
        Self::Anatomy,
        Self::Development,
        Self::Disease,
        Self::Sequence,
        Self::Misc,
        Self::PsiMi,
        Self::Stock,
        Self::Chebi,
        Self::Fbbi,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Go => "go",
            Self::Anatomy => "anatomy",
            Self::Development => "development",
            Self::Disease => "disease",
            Self::Sequence => "sequence",
            Self::Misc => "misc",
            Self::PsiMi => "psi_mi",
            Self::Stock => "stock",
            Self::Chebi => "chebi",
            Self::Fbbi => "fbbi",
        }
    }
    fn projected(self) -> bool {
        matches!(self, Self::Chebi | Self::Fbbi)
    }
    /// Release vocabulary labels, or the corresponding Chado cv.name values.
    pub fn cv_names(self) -> &'static [&'static str] {
        match self {
            Self::Go => &[
                "biological_process",
                "molecular_function",
                "cellular_component",
            ],
            Self::Anatomy => &["FlyBase anatomy CV"],
            Self::Development => &["FlyBase development CV"],
            Self::Disease => &["disease_ontology"],
            Self::Sequence => &["SO"],
            Self::Misc => &["FlyBase miscellaneous CV"],
            Self::PsiMi => &["PSI-MI"],
            Self::Chebi => &["Application and Biological Role"],
            Self::Fbbi => &["Imaging Methods"],
            Self::Stock => &[
                "FlyBase_stock_CV",
                "stock_breeding_history",
                "stock_collection",
                "stock_feature",
                "stock_predefined_set",
                "stock_state",
            ],
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchVocabularyParams {
    /// Free text (>=2 chars; matches term names and synonyms).
    #[serde(default)]
    pub query: String,
    /// Vocabularies to search (default all; use list_options=true to see choices).
    pub vocabularies: Option<Vec<Vocabulary>>,
    /// Terms to return (default 10, max 100).
    pub limit: Option<u32>,
    /// List available vocabulary names.
    pub list_options: Option<bool>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GetTermParams {
    /// Vocabulary term ID (e.g. GO:0007219, FBbt:00004729, FBcv:0000013, DOID:1289, SO:0000704, CHEBI:50906).
    pub term_id: String,
    /// Rows to skip (pages children in term report, or rows in annotation_view).
    pub offset: Option<u32>,
    /// Exact-term view: direct_fields, statements, records, or go_evidence. Omit for term report.
    annotation_view: Option<AnnotationView>,
    /// Exact annotation_key from direct_fields/statements (required for records view).
    annotation_key: Option<String>,
    /// FlyBase class code (e.g. FBgn, FBal, FBig, FBst; required for records view).
    record_class: Option<String>,
    /// Page size (default 20 children in term report; default 25 in annotation_view; max 100).
    limit: Option<u32>,
    /// Optional FBgn ID or unambiguous Dmel gene symbol, synonym, or CG/CR ID filter for go_evidence view.
    gene_id: Option<String>,
    /// Optional Chado GO qualifier (e.g. involved_in, enables) for go_evidence view.
    go_qualifier: Option<String>,
    /// Optional NOT filter for go_evidence view.
    negated: Option<bool>,
}

#[derive(Serialize)]
struct TermHit {
    id: String,
    name: String,
    vocabulary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    definition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    synonyms: Option<String>,
    match_kind: String,
}

impl TermHit {
    fn order(&self) -> (u8, usize, &str, &str) {
        let rank = match self.match_kind.as_str() {
            "exact" => 0,
            "prefix" => 1,
            _ => 2,
        };
        (rank, self.name.chars().count(), &self.name, &self.id)
    }
}

fn release_hits(catalog: &ReleaseTerms, selected: &[Vocabulary], query: &str) -> Vec<TermHit> {
    let query = query.to_lowercase();
    catalog
        .terms()
        .filter_map(|(id, term)| {
            let vocab = if id.starts_with("CHEBI:") {
                Vocabulary::Chebi
            } else {
                Vocabulary::Fbbi
            };
            if term.is_obsolete || !selected.contains(&vocab) {
                return None;
            }
            let name = term.name.to_lowercase();
            let kind = if name == query {
                "exact"
            } else if name.starts_with(&query) {
                "prefix"
            } else if name.contains(&query)
                || term
                    .synonyms
                    .iter()
                    .any(|s| s.name.to_lowercase().contains(&query))
            {
                "substring"
            } else {
                return None;
            };
            let synonyms = (!term.synonyms.is_empty()).then(|| {
                term.synonyms
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join("; ")
            });
            Some(TermHit {
                id: id.to_owned(),
                name: term.name.clone(),
                vocabulary: vocab.cv_names()[0].into(),
                definition: term.definition.clone(),
                synonyms,
                match_kind: kind.into(),
            })
        })
        .collect()
}

#[tool_router(router = tool_router_vocabulary, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "search_vocabulary",
        description = "Search FlyBase controlled vocabularies (GO, FBbt, FBdv, DOID, SO, FBcv, PSI-MI, FBsv, ChEBI, FBbi) by name or synonym to get term IDs for get_term or entities_for_term."
    )]
    pub async fn search_vocabulary(
        &self,
        Parameters(p): Parameters<SearchVocabularyParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "search_vocabulary";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.search_vocabulary_impl(p).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn search_vocabulary_impl(
        &self,
        p: SearchVocabularyParams,
    ) -> ToolResult<CallToolResult> {
        const T: &str = "search_vocabulary";
        if p.list_options.unwrap_or(false) {
            let vocabs: Vec<Value> = Vocabulary::ALL
                .iter()
                .filter(|v| !v.projected() || self.release_terms.is_some())
                .map(|v| json!({"name": v.name(), "cv_names": v.cv_names()}))
                .collect();
            return Ok(Envelope::new(T, &self.release)
                .summary("Vocabularies you can pass in `vocabularies`.")
                .field("vocabularies", json!(vocabs))
                .finish());
        }
        let q = p.query.trim().to_string();
        if q.chars().count() < 2 || q.len() > 200 {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "query",
                message: "must be 2 to 200 characters".into(),
            });
        }
        let limit = i64::from(p.limit.unwrap_or(10).clamp(1, 100));
        let filter = p.vocabularies.as_deref().filter(|v| !v.is_empty());
        let selected = filter.unwrap_or(Vocabulary::ALL);
        let use_release = selected.iter().any(|v| v.projected());
        if use_release && filter.is_some() && self.release_terms.is_none() {
            return Err(ToolError::BackendUnavailable {
                tool: T,
                message: format!(
                    "release vocabulary terms are unavailable for {}",
                    self.release
                ),
            });
        }
        let mut terms = Vec::new();
        if q.chars().any(char::is_alphanumeric) {
            if selected.iter().any(|v| !v.projected()) {
                // A missing filter preserves the original unrestricted Chado vocabulary search.
                let cvs: Option<Vec<&str>> = filter.map(|v| {
                    v.iter()
                        .filter(|v| !v.projected())
                        .flat_map(|v| v.cv_names().iter().copied())
                        .collect()
                });
                let rows = self
                    .chado
                    .query(
                        T,
                        "vocab/search",
                        &[
                            &q,
                            &like_escape(&q),
                            &cvs,
                            &(limit + 1),
                            &self.release_terms.is_some(),
                        ],
                    )
                    .await?;
                terms.extend(rows.iter().map(|r| {
                    let id: String = r.get("term_id");
                    TermHit {
                        id,
                        name: r.get("name"),
                        vocabulary: r.get("vocabulary"),
                        definition: r.get("definition"),
                        synonyms: r.get("synonyms"),
                        match_kind: r.get("match_kind"),
                    }
                }));
            }
            if use_release && let Some(catalog) = &self.release_terms {
                terms.extend(release_hits(catalog, selected, &q));
                terms.sort_by(|a, b| a.order().cmp(&b.order()));
            }
        }
        let has_more = terms.len() > limit as usize;
        terms.truncate(limit as usize);
        let summary = match terms.first() {
            None => format!("No vocabulary terms match '{q}'."),
            Some(t) => format!(
                "{} term(s) for '{q}'{}; first: {} ({}).",
                terms.len(),
                if has_more {
                    ", more available with a narrower query"
                } else {
                    ""
                },
                t.id,
                t.name
            ),
        };
        let mut env = Envelope::new(T, &self.release)
            .summary(summary)
            .field("terms", json!(terms))
            .field("has_more", json!(has_more));
        if let Some(t) = terms.first() {
            env = env.link("first_term", cv_term_link(&t.id));
        }
        Ok(env.finish())
    }

    #[tool(
        name = "get_term",
        description = "Full report for a vocabulary term ID (GO, FBbt, FBcv, FBdv, FBsv, DOID, SO, MI, FBbi, CHEBI): definition, synonyms, parents, paged children (default 20; pass limit/offset), annotation counts, ontology history, and external references. Use annotation_view (direct_fields, statements, records, go_evidence) for exact-term postings and GO evidence; use entities_for_term for descendant membership."
    )]
    pub async fn get_term(
        &self,
        Parameters(p): Parameters<GetTermParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "get_term";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let permit = self.limits.light(T).await?;
                    self.get_term_impl(p, permit).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    /// Chado-backed sections share one connection and a single fetch of the term row.
    async fn get_term_impl(
        &self,
        p: GetTermParams,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> ToolResult<CallToolResult> {
        const T: &str = "get_term";
        let input = p.term_id.trim();
        let history = self
            .release_terms
            .as_ref()
            .and_then(|catalog| catalog.ontology_history());
        let id = canonical_term_id(input)
            .or_else(|| {
                history
                    .filter(|h| !h.alternates(input).is_empty())
                    .map(|_| input.to_owned())
            })
            .ok_or_else(|| ToolError::InvalidInput {
                tool: T,
                arg: "term_id",
                message: format!(
                    "'{input}' is not a vocabulary term ID such as GO:0007219 or FBbt:00004729"
                ),
            })?;
        let lookup_id = match history
            .map(|history| history.alternates(&id))
            .unwrap_or_default()
        {
            [] => &id,
            [owner] => owner,
            owners => {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "term_id",
                    message: format!(
                        "{id} is an alternate ID for multiple terms: {}",
                        owners.join(", ")
                    ),
                });
            }
        };
        if !matches!(p.annotation_view, Some(AnnotationView::GoEvidence))
            && (p.gene_id.is_some() || p.go_qualifier.is_some() || p.negated.is_some())
        {
            return Err(annotations::invalid(
                "annotation_view",
                "gene_id, go_qualifier and negated apply to the go_evidence view",
            ));
        }
        if let Some(view) = p.annotation_view {
            let term = lookup_id.clone();
            let resolved_from = (id != term).then_some(id);
            if matches!(view, AnnotationView::GoEvidence) {
                if p.annotation_key.is_some() || p.record_class.is_some() {
                    return Err(annotations::invalid(
                        "annotation_view",
                        "annotation_key and record_class apply to the records view",
                    ));
                }
                let _permit = permit;
                return go_evidence::view(self, p, term, resolved_from).await;
            }
            return annotations::view(self, p, term, resolved_from, view, permit).await;
        }
        let _permit = permit;
        if p.annotation_key.is_some() || p.record_class.is_some() {
            return Err(annotations::invalid(
                "annotation_view",
                "annotation_key and record_class require an annotation_view",
            ));
        }
        let child_limit = i64::from(p.limit.unwrap_or(20).clamp(1, 100));
        let offset = i64::from(p.offset.unwrap_or(0));
        if offset + child_limit > MAX_OFFSET {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "offset",
                message: format!("offset + limit may not exceed {MAX_OFFSET}"),
            });
        }
        let ctx = self
            .report_context(T, lookup_id.clone(), child_limit, offset)
            .await?;
        let rt = CvTerm::for_id(&ctx.id);
        let names: Vec<&str> = rt
            .default_sections()
            .iter()
            .chain(rt.optional_sections())
            .copied()
            .collect();
        let results = futures::future::join_all(names.iter().map(|n| rt.section(&ctx, n))).await;
        // Same policy as get_report: NotFound (the term does not exist) aborts; any other section failure becomes an
        // error object so a slow annotation_counts cannot sink the definition.
        let mut sections = Map::new();
        let mut section_errors: Vec<String> = Vec::new();
        for (name, res) in names.iter().zip(results) {
            match res {
                Ok(v) => {
                    sections.insert(name.to_string(), v);
                }
                Err(e @ ToolError::NotFound { .. }) | Err(e @ ToolError::InvalidInput { .. }) => {
                    return Err(e);
                }
                Err(e) => {
                    tracing::warn!(tool = T, id = %id, section = name, error = %e, "section failed");
                    sections.insert(name.to_string(), section_error(&e));
                    section_errors.push(name.to_string());
                }
            }
        }
        if let Some((history_index, (history, file))) =
            history.and_then(|index| index.get(&ctx.id).map(|term| (index, term)))
        {
            let source_url = format!(
                "https://s3ftp.flybase.org/releases/{}/precomputed_files/ontologies/{file}",
                self.release,
            );
            if let Some(references) = history_index.external_references(&ctx.id, &source_url) {
                sections.insert("external_references".into(), references);
            }
            sections.insert(
                "ontology_history".into(),
                history.report_metadata(&source_url),
            );
        }
        let label = sections["definition"]["name"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let failed = if section_errors.is_empty() {
            String::new()
        } else {
            format!(" Failed sections: {}.", section_errors.join(", "))
        };
        let mut env = Envelope::new(T, &self.release)
            .summary(format!(
                "{} ({label}): {}.{failed}",
                ctx.id,
                names
                    .join(", ")
                    .replace("annotation_counts", "annotation counts"),
            ))
            .link("report", cv_term_link(&ctx.id))
            .field("id", json!(ctx.id))
            .field("type", json!("cv_term"))
            .field("offset", json!(offset))
            .field("sections", Value::Object(sections));
        if !section_errors.is_empty() {
            env = env.field("section_errors", json!(section_errors));
        }
        if id != ctx.id {
            env = env.field("resolved_from", json!(id));
        }
        Ok(env.finish())
    }
}
