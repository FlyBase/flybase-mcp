mod doi;

use crate::backends::cache::ResponseCache;
use crate::{
    backends::{chado::Chado, species::normalize_species},
    error::{ToolError, ToolResult},
    output::{Envelope, complete, report_link},
    server::FlyBaseServer,
};
use regex::Regex;
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum DataClass {
    Gene,
    Allele,
    Insertion,
    Construct,
    Aberration,
    Balancer,
    GeneGroup,
    DiseaseModel,
    Stock,
    Ortholog,
    SplitSystemCombination,
    CellLine,
    Library,
    Strain,
    // FlyBase publication reference (FBrf).
    Reference,
}

impl DataClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gene => "gene",
            Self::Allele => "allele",
            Self::Insertion => "insertion",
            Self::Construct => "construct",
            Self::Aberration => "aberration",
            Self::Balancer => "balancer",
            Self::GeneGroup => "gene_group",
            Self::DiseaseModel => "disease_model",
            Self::Stock => "stock",
            Self::Ortholog => "ortholog",
            Self::SplitSystemCombination => "split_system_combination",
            Self::CellLine => "cell_line",
            Self::Library => "library",
            Self::Strain => "strain",
            Self::Reference => "reference",
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveParams {
    /// Symbol (N, dpp, w[1118]), full name (Notch), synonym (rut, err), annotation ID (CG9533), FlyBase ID (incl. obsolete/secondary), DOI, or VFB image ID (VFB_...).
    pub query: String,
    /// Species code (e.g. Dmel, Hsap). Default: any.
    pub species: Option<String>,
    /// Restrict to one data class.
    pub data_class: Option<DataClass>,
    /// Max matches (default 10, max 100).
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub id: String,
    pub data_class: String,
    pub species: String,
    pub symbol: Option<String>,
    pub matched: String,
    pub name_kind: String,
    pub is_current: bool,
    pub sim: f32,
    pub score: i32,
}

#[derive(Debug, Serialize)]
pub struct IdStatus {
    pub input: String,
    pub current_ids: Vec<String>,
    pub symbol: Option<String>,
    pub status: &'static str,
    /// The owning Chado feature for a single current or updated ID, when feature-backed.
    #[serde(skip)]
    pub feature_id: Option<i32>,
}

/// FBxx + 7 digits, or 10 digits for ortholog features, physical interactions and sequence features.
/// Also passed as a POSIX regular expression with C collation to the external ID query.
pub(crate) const FLYBASE_ID_PATTERN: &str = "^FB([a-z]{2}[0-9]{7}|(og|ig|sf)[0-9]{10})$";

pub fn looks_like_fb_id(q: &str) -> bool {
    static PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(FLYBASE_ID_PATTERN).expect("FlyBase ID pattern"));
    PATTERN.is_match(q)
}

/// Canonicalize the prefix of FB-ID-shaped input ("fbgn0004647", "FBGN0004647" -> "FBgn0004647").
/// Anything that is not shaped like an ID is returned unchanged.
pub fn normalize_fb_prefix(q: &str) -> Cow<'_, str> {
    let b = q.as_bytes();
    let shaped = (b.len() == 11 || b.len() == 14)
        && b[..2].eq_ignore_ascii_case(b"FB")
        && b[2..4].iter().all(u8::is_ascii_alphabetic)
        && b[4..].iter().all(u8::is_ascii_digit);
    if !shaped {
        return Cow::Borrowed(q);
    }
    let canonical = format!("FB{}{}", q[2..4].to_ascii_lowercase(), &q[4..]);
    if canonical == q {
        Cow::Borrowed(q)
    } else {
        Cow::Owned(canonical)
    }
}

/// Escape LIKE wildcards (backslash, percent, underscore) so the query matches literally with `escape '\'`.
pub(crate) fn like_escape(q: &str) -> String {
    let mut out = String::with_capacity(q.len());
    for ch in q.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

pub fn class_of(id: &str) -> &'static str {
    match id.get(..4).unwrap_or("") {
        "FBgn" => "gene",
        "FBig" => "physical_interaction",
        "FBal" => "allele",
        "FBti" => "insertion",
        "FBtp" => "construct",
        "FBto" => "experimental_tool",
        "FBab" => "aberration",
        "FBba" => "balancer",
        "FBst" => "stock",
        "FBrf" => "reference",
        "FBgg" => "gene_group",
        "FBhh" => "disease_model",
        "FBtr" => "transcript",
        "FBpp" => "polypeptide",
        "FBog" => "ortholog",
        "FBtc" => "cell_line",
        "FBsn" => "strain",
        "FBlc" => "library",
        "FBco" => "split_system_combination",
        "FBmc" => "engineered_plasmid",
        "FBms" => "molecular_segment",
        "FBsf" => "sequence_feature",
        "FBte" => "transposable_element",
        "FBcl" => "clone",
        "FBch" => "chemical",
        "FBcv" | "FBbt" | "FBdv" => "cv_term",
        _ => "unknown",
    }
}

/// Tie-break order on equal score: genes first, then the classes a name most often also belongs to.
fn class_rank(class: &str) -> u8 {
    match class {
        "gene" => 0,
        "allele" => 1,
        "transcript" => 2,
        "polypeptide" => 3,
        "insertion" => 4,
        "construct" => 5,
        "aberration" => 6,
        "balancer" => 7,
        _ => 8,
    }
}

/// Rank: exact symbol > exact name of any kind > symbol prefix > other prefix > trigram similarity; a current name outranks any stale one; Dmel preferred when species unspecified.
/// Equal scores order by data class (gene first, see `class_rank`), then ID.
/// One entry per ID (best score wins, ties broken by matched name).
pub fn rank(query: &str, mut c: Vec<Candidate>, species: Option<&str>) -> Vec<Candidate> {
    let q = query.to_lowercase();
    for x in &mut c {
        let m = x.matched.to_lowercase();
        let mut s = if m == q && x.name_kind == "symbol" {
            1000
        } else if m == q {
            800
        } else if m.starts_with(&q) && x.name_kind == "symbol" {
            450
        } else if m.starts_with(&q) {
            400
        } else {
            (x.sim * 300.0) as i32
        };
        if x.is_current {
            s += 500;
        }
        if species.is_none() && x.species == "Dmel" {
            s += 50;
        }
        x.score = s;
    }
    c.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(class_rank(&a.data_class).cmp(&class_rank(&b.data_class)))
            .then(a.id.cmp(&b.id))
            .then(a.matched.cmp(&b.matched))
    });
    let mut seen = HashSet::new();
    c.retain(|x| seen.insert(x.id.clone()));
    c
}

struct ExactRow {
    id: String,
    data_class: String,
    species: String,
    matched: String,
    name_kind: String,
    is_current: bool,
    symbol: Option<String>,
}

fn is_symbol_like(kind: &str) -> bool {
    matches!(kind, "symbol" | "nickname" | "synonym")
}

/// Strip a leading `Dmel\` species prefix (case-insensitive) when followed by a non-empty name.
pub(crate) fn strip_dmel_prefix(q: &str) -> &str {
    if q.len() > 5 && q.as_bytes()[..5].eq_ignore_ascii_case(b"dmel\\") && !q[5..].trim().is_empty()
    {
        q[5..].trim()
    } else {
        q
    }
}

fn dedup_exact_rows<'a>(rows: impl IntoIterator<Item = &'a ExactRow>) -> Vec<&'a ExactRow> {
    let mut unique: Vec<&'a ExactRow> = Vec::new();
    for c in rows {
        if let Some(existing) = unique.iter_mut().find(|u| u.id == c.id) {
            // Keep a primary `symbol` row over `nickname`/`synonym` regardless of SQL row order.
            if existing.name_kind != "symbol" && c.name_kind == "symbol" {
                *existing = c;
            }
        } else {
            unique.push(c);
        }
    }
    unique
}

/// Prefer `symbol` over `nickname`/`synonym` within a single symbol-like tier when both match.
fn prefer_primary_symbol_kind(rows: Vec<&ExactRow>) -> Vec<&ExactRow> {
    let primary: Vec<&ExactRow> = rows
        .iter()
        .copied()
        .filter(|c| c.name_kind == "symbol")
        .collect();
    if !primary.is_empty() { primary } else { rows }
}

/// Select the highest-priority candidate tier for direct symbol resolution (Jump-to-Gene style).
///
/// - Tier 0: Current `FlyBase Annotation IDs` (`CG`/`CR`/`GA`, skipped when `require_exact_case_symbol`).
/// - Tier 1: Exact-case current primary `symbol`, preferring `gene` on cross-class collisions
///   (e.g. `D`, `AQP`) while preserving exact-case non-gene symbols (`TM1`, `CUT`, `CyO`).
///   Stops here if `require_exact_case_symbol` is true.
/// - Tier 2: Exact-case current `gene` `fullname` (e.g. `Notch`, `wingless`, `cut`, `pale`, `cherub`).
/// - Tier 2b: Exact-case current `nickname`/`synonym` (preferring `gene` over non-gene so non-gene
///   nicknames never hijack a gene's current fullname).
/// - Tier 3: Exact-case non-current `gene` symbol-like (e.g. `err` -> `erratic`, `rut` -> `Adcy1`).
/// - Tier 4: Case-insensitive current `gene` symbol-like (e.g. `dPp`, `tm1`, `PALE`, `Err` -> `ERR`).
/// - Tier 5: Case-insensitive current `gene` `fullname` (e.g. `notch`, `WINGLESS`, `Cut`).
/// - Tier 6: Exact-case non-current `gene` `fullname` (e.g. `rutabaga` -> `Adcy1`).
/// - Tier 7: Case-insensitive non-current `gene` symbol-like (e.g. `RUT`, `Rut` -> `Adcy1`).
/// - Tier 8: Case-insensitive non-current `gene` `fullname` (e.g. `Rutabaga`).
/// - Tiers 9-13: Non-gene fallbacks (exact-case current fullname, case-insensitive current
///   symbol-like/fullname, exact-case non-current symbol-like, and remaining rows).
fn select_direct_symbol_tier<'a>(
    q: &str,
    cands: &'a [ExactRow],
    require_exact_case_symbol: bool,
) -> Vec<&'a ExactRow> {
    if !require_exact_case_symbol {
        let ann = dedup_exact_rows(
            cands
                .iter()
                .filter(|c| c.is_current && c.name_kind == "annotation_id"),
        );
        if !ann.is_empty() {
            let ann_genes: Vec<&ExactRow> = ann
                .iter()
                .copied()
                .filter(|c| c.data_class == "gene")
                .collect();
            return if !ann_genes.is_empty() {
                ann_genes
            } else {
                ann
            };
        }
    }

    let exact_case_cur_sym = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| c.is_current && c.name_kind == "symbol" && c.matched == q),
    );
    if !exact_case_cur_sym.is_empty() {
        let exact_genes: Vec<&ExactRow> = exact_case_cur_sym
            .iter()
            .copied()
            .filter(|c| c.data_class == "gene")
            .collect();
        return if !exact_genes.is_empty() {
            exact_genes
        } else {
            exact_case_cur_sym
        };
    }
    if require_exact_case_symbol {
        return Vec::new();
    }

    let exact_cur_gene_fn = dedup_exact_rows(cands.iter().filter(|c| {
        c.is_current && c.data_class == "gene" && c.name_kind == "fullname" && c.matched == q
    }));
    if !exact_cur_gene_fn.is_empty() {
        return exact_cur_gene_fn;
    }

    let exact_cur_nick = dedup_exact_rows(cands.iter().filter(|c| {
        c.is_current && matches!(c.name_kind.as_str(), "nickname" | "synonym") && c.matched == q
    }));
    if !exact_cur_nick.is_empty() {
        let exact_genes: Vec<&ExactRow> = exact_cur_nick
            .iter()
            .copied()
            .filter(|c| c.data_class == "gene")
            .collect();
        return if !exact_genes.is_empty() {
            exact_genes
        } else {
            exact_cur_nick
        };
    }

    let exact_stale_gene_sym = dedup_exact_rows(cands.iter().filter(|c| {
        !c.is_current && c.data_class == "gene" && is_symbol_like(&c.name_kind) && c.matched == q
    }));
    if !exact_stale_gene_sym.is_empty() {
        return prefer_primary_symbol_kind(exact_stale_gene_sym);
    }

    let ci_cur_gene_sym = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| c.is_current && c.data_class == "gene" && is_symbol_like(&c.name_kind)),
    );
    if !ci_cur_gene_sym.is_empty() {
        return prefer_primary_symbol_kind(ci_cur_gene_sym);
    }

    let ci_cur_gene_fn = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| c.is_current && c.data_class == "gene" && c.name_kind == "fullname"),
    );
    if !ci_cur_gene_fn.is_empty() {
        return ci_cur_gene_fn;
    }

    let exact_stale_gene_fn = dedup_exact_rows(cands.iter().filter(|c| {
        !c.is_current && c.data_class == "gene" && c.name_kind == "fullname" && c.matched == q
    }));
    if !exact_stale_gene_fn.is_empty() {
        return exact_stale_gene_fn;
    }

    let ci_stale_gene_sym = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| !c.is_current && c.data_class == "gene" && is_symbol_like(&c.name_kind)),
    );
    if !ci_stale_gene_sym.is_empty() {
        return prefer_primary_symbol_kind(ci_stale_gene_sym);
    }

    let ci_stale_gene_fn = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| !c.is_current && c.data_class == "gene" && c.name_kind == "fullname"),
    );
    if !ci_stale_gene_fn.is_empty() {
        return ci_stale_gene_fn;
    }

    let exact_cur_other_fn = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| c.is_current && c.name_kind == "fullname" && c.matched == q),
    );
    if !exact_cur_other_fn.is_empty() {
        return exact_cur_other_fn;
    }

    let ci_cur_other_sym = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| c.is_current && is_symbol_like(&c.name_kind)),
    );
    if !ci_cur_other_sym.is_empty() {
        return prefer_primary_symbol_kind(ci_cur_other_sym);
    }

    let ci_cur_other_fn = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| c.is_current && c.name_kind == "fullname"),
    );
    if !ci_cur_other_fn.is_empty() {
        return ci_cur_other_fn;
    }

    let exact_stale_other_sym = dedup_exact_rows(
        cands
            .iter()
            .filter(|c| !c.is_current && is_symbol_like(&c.name_kind) && c.matched == q),
    );
    if !exact_stale_other_sym.is_empty() {
        return prefer_primary_symbol_kind(exact_stale_other_sym);
    }

    dedup_exact_rows(cands.iter())
}

/// Resolve a batch of non-FB-ID symbols, names, synonyms, or CG/CR/GA annotation IDs to
/// unambiguous FlyBase IDs in one indexed SQL query.
///
/// Uses Jump-to-Gene-style precedence via [`select_direct_symbol_tier`]: annotation IDs and
/// exact-case current symbols first (preferring `gene` on cross-class exact-case collisions),
/// then exact-case current `gene` fullnames, exact-case historical `gene` symbols (e.g. `err`,
/// `rut`), case-insensitive current `gene` symbols/fullnames, historical `gene` fullnames and
/// case-insensitive historical `gene` synonyms, and finally non-gene symbols/fullnames.
///
/// Within the highest non-empty tier, if multiple distinct entities survive (for example two
/// colliding Dmel genes such as `cherub` or `dL`), returns `ToolError::InvalidInput` listing the
/// top candidates. Unmatched inputs are omitted from the map.
pub async fn resolve_symbols_batch(
    chado: &Chado,
    tool: &'static str,
    arg: &'static str,
    inputs: &[String],
    species: Option<&str>,
    allowed_classes: Option<&[&str]>,
    require_exact_case_symbol: bool,
) -> ToolResult<HashMap<String, String>> {
    let mut distinct: Vec<String> = inputs
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && s.len() <= 200)
        .map(str::to_owned)
        .collect();
    distinct.sort();
    distinct.dedup();
    if distinct.is_empty() {
        return Ok(HashMap::new());
    }
    let lookup_of = |q: &str| -> String {
        if species == Some("Dmel") {
            strip_dmel_prefix(q).to_owned()
        } else {
            q.to_owned()
        }
    };
    let mut query_terms: Vec<String> = distinct.iter().map(|q| lookup_of(q)).collect();
    query_terms.sort();
    query_terms.dedup();
    let classes_vec: Option<Vec<String>> =
        allowed_classes.map(|cs| cs.iter().map(|c| (*c).to_string()).collect());
    let rows = chado
        .query(
            tool,
            "resolve/exact_symbols",
            &[&query_terms, &species, &classes_vec],
        )
        .await?;

    let mut by_input: HashMap<String, Vec<ExactRow>> = HashMap::new();
    for r in rows {
        let inp: String = r.get("input");
        by_input.entry(inp).or_default().push(ExactRow {
            id: r.get("entity_id"),
            data_class: r.get("data_class"),
            species: r.get::<_, Option<String>>("species").unwrap_or_default(),
            matched: r.get("matched"),
            name_kind: r.get("name_kind"),
            is_current: r.get("is_current"),
            symbol: r.get("current_symbol"),
        });
    }

    let mut resolved = HashMap::new();
    for orig in &distinct {
        let lookup = lookup_of(orig);
        let Some(cands) = by_input.get(&lookup) else {
            continue;
        };
        let mut unique = select_direct_symbol_tier(&lookup, cands, require_exact_case_symbol);
        if unique.is_empty() {
            continue;
        }
        if unique.len() == 1 {
            resolved.insert(orig.clone(), unique[0].id.clone());
        } else {
            unique.sort_by_key(|c| class_rank(&c.data_class));
            let opts: Vec<String> = unique
                .iter()
                .take(5)
                .map(|c| {
                    let sp = if c.species.is_empty() {
                        c.data_class.clone()
                    } else {
                        format!("{} {}", c.species, c.data_class)
                    };
                    format!(
                        "{} ({}, {sp})",
                        c.id,
                        c.symbol.as_deref().unwrap_or(&c.matched)
                    )
                })
                .collect();
            return Err(ToolError::InvalidInput {
                tool,
                arg,
                message: format!(
                    "'{orig}' is ambiguous; pass an exact FlyBase ID: {}",
                    opts.join(", ")
                ),
            });
        }
    }
    Ok(resolved)
}

/// Resolve a single non-FB-ID symbol or name (e.g. "dpp", "Notch", "CyO") to an unambiguous
/// FlyBase ID via indexed exact matching.
pub async fn resolve_symbol_to_id(
    chado: &Chado,
    tool: &'static str,
    arg: &'static str,
    input: &str,
    species: Option<&str>,
    allowed_classes: Option<&[&str]>,
    require_exact_case_symbol: bool,
) -> ToolResult<Option<String>> {
    let q = input.trim();
    if q.is_empty() || q.len() > 200 {
        return Ok(None);
    }
    let map = resolve_symbols_batch(
        chado,
        tool,
        arg,
        &[q.to_owned()],
        species,
        allowed_classes,
        require_exact_case_symbol,
    )
    .await?;
    Ok(map.into_values().next())
}

/// Status of each ID in one batched query (`= any($1)`); one entry per input, in input order (a duplicated
/// input gets two entries).
pub async fn resolve_ids(
    chado: &Chado,
    tool: &'static str,
    ids: &[String],
) -> ToolResult<Vec<IdStatus>> {
    let rows = chado.query(tool, "resolve/id_status", &[&ids]).await?;
    let mut by_input = HashMap::<&str, Vec<_>>::new();
    for row in &rows {
        by_input.entry(row.get("input")).or_default().push(row);
    }
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        let matches = by_input
            .get(id.as_str())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let pick = |status: &str| -> Vec<(String, Option<String>, Option<i32>)> {
            matches
                .iter()
                .filter(|r| r.get::<_, &str>("status") == status)
                .map(|r| (r.get("uniquename"), r.get("name"), r.get("feature_id")))
                .collect()
        };
        let current = pick("current");
        let secondary = pick("secondary");
        let obsolete = matches
            .iter()
            .any(|r| r.get::<_, &str>("status") == "obsolete");
        let (status, list) = if !current.is_empty() {
            ("current", current)
        } else if secondary.len() == 1 {
            ("updated", secondary)
        } else if secondary.len() > 1 {
            ("split", secondary)
        } else if obsolete {
            ("obsolete", vec![])
        } else {
            ("unknown", vec![])
        };
        let feature_id = match list.as_slice() {
            [(_, _, feature_id)] => *feature_id,
            _ => None,
        };
        out.push(IdStatus {
            input: id.clone(),
            feature_id,
            symbol: list.first().and_then(|x| x.1.clone()),
            current_ids: list.into_iter().map(|x| x.0).collect(),
            status,
        });
    }
    Ok(out)
}

#[tool_router(router = tool_router_resolve, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "resolve",
        description = "Resolve a FlyBase symbol, full name, synonym, CG/CR/GA annotation ID, stock number, secondary/obsolete ID, publication DOI, or Virtual Fly Brain image ID (VFB_...) to current FlyBase ID(s). Use `search` for free text or `validate_ids` for batches."
    )]
    pub async fn resolve(
        &self,
        Parameters(p): Parameters<ResolveParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "resolve";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.resolve_impl(p).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn resolve_impl(&self, p: ResolveParams) -> ToolResult<CallToolResult> {
        const T: &str = "resolve";
        let q = p.query.trim();
        if q.len() <= 2048
            && let Some(doi) = doi::identifier(q)?
        {
            return doi::resolve(self, &p, &doi).await;
        }
        if q.is_empty() || q.len() > 200 {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "query",
                message: "must be 1 to 200 characters".into(),
            });
        }
        let q = normalize_fb_prefix(q);
        let q = q.as_ref();
        if p.data_class == Some(DataClass::Reference)
            && !(q.starts_with("FBrf") && looks_like_fb_id(q))
        {
            return Err(ToolError::InvalidInput {
                tool: T, arg: "query", message: "for reference lookup supply an exact DOI or an FBrf ID; use search for publication text".into(),
            });
        }
        let species = match &p.species {
            Some(s) => Some(normalize_species(&self.chado, T, s).await?),
            None => None,
        };
        if let Some(suffix) = q.strip_prefix("VFB_")
            && suffix.len() == 8
            && suffix
                .bytes()
                .all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        {
            if p.data_class
                .is_some_and(|class| class != DataClass::Construct)
            {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "data_class",
                    message: "Virtual Fly Brain expression images link to recombinant constructs"
                        .into(),
                });
            }
            let rows = self
                .chado
                .query(T, "resolve/vfb_image", &[&q, &species])
                .await?;
            if rows.is_empty() {
                return Err(ToolError::NotFound {
                    tool: T,
                    message: format!(
                        "no current FlyBase construct matches image '{q}' with the supplied filters"
                    ),
                });
            }
            let matches: Vec<_> = rows
                .iter()
                .take(p.limit.unwrap_or(10).clamp(1, 100) as usize)
                .map(|r| {
                    let id: &str = r.get("id");
                    json!({"id":id, "data_class":"construct", "matched":q, "match_kind":"vfb_expression_image",
                        "species":r.get::<_, &str>("species"),
                        "symbol":r.get::<_, Option<&str>>("symbol").map(crate::report::strip_markup)})
                })
                .collect();
            let mut env = Envelope::new(T, &self.release)
                .summary(format!(
                    "Virtual Fly Brain expression image {q} is linked to {} construct(s).",
                    rows.len()
                ))
                .field("total_matches", json!(rows.len()))
                .field("ambiguous", json!(rows.len() > 1))
                .field("matches", json!(matches));
            if rows.len() == 1 {
                env = env.link("report", report_link(rows[0].get("id")));
            }
            return Ok(env.finish());
        }
        let explicit_limit = p.limit.is_some();
        let limit = p.limit.unwrap_or(10).clamp(1, 100) as usize;
        let mut matches = Vec::new();
        if looks_like_fb_id(q) {
            let st = resolve_ids(&self.chado, T, &[q.to_string()])
                .await?
                .remove(0);
            match st.status {
                "unknown" => return Err(ToolError::NotFound { tool: T, message: format!("{q} is not a current, secondary, or obsolete FlyBase ID") }),
                "current" => matches.push(json!({"id": st.current_ids[0], "symbol": st.symbol, "status": "current", "data_class": class_of(&st.current_ids[0])})),
                "obsolete" => matches.push(json!({"id": q, "status": "obsolete", "replaced_by": [], "data_class": class_of(q)})),
                _ => matches.push(json!({"id": q, "status": st.status, "replaced_by": st.current_ids, "symbol": st.symbol, "data_class": class_of(q)})),
            }
        } else {
            let stripped = strip_dmel_prefix(q);
            let (lookup_q, species_opt) =
                if stripped != q && (species.is_none() || species.as_deref() == Some("Dmel")) {
                    (stripped, Some("Dmel"))
                } else {
                    (q, species.as_deref())
                };
            let class = p.data_class.map(DataClass::as_str);
            let escaped = like_escape(lookup_q);
            let classes_vec: Option<Vec<String>> = class.map(|c| vec![c.to_string()]);
            let query_arr = vec![lookup_q.to_owned()];
            let conn = self.chado.get(T).await?;
            let cand_params: [&(dyn tokio_postgres::types::ToSql + Sync); 4] =
                [&lookup_q, &species_opt, &class, &escaped];
            let exact_params: [&(dyn tokio_postgres::types::ToSql + Sync); 3] =
                [&query_arr, &species_opt, &classes_vec];
            let (rows, exact_rows) = futures::try_join!(
                Chado::query_on(&conn, T, "resolve/candidates", &cand_params),
                Chado::query_on(&conn, T, "resolve/exact_symbols", &exact_params),
            )?;
            drop(conn);
            let mut cands: Vec<Candidate> = rows
                .iter()
                .map(|r| Candidate {
                    id: r.get("entity_id"),
                    data_class: r.get("data_class"),
                    // Some names (e.g. cell lines) carry no organism; a NULL species reads as "".
                    species: r.get::<_, Option<String>>("species").unwrap_or_default(),
                    symbol: r.get("current_symbol"),
                    matched: r.get("name"),
                    name_kind: r.get("name_kind"),
                    is_current: r.get("is_current"),
                    sim: r.get("sim"),
                    score: 0,
                })
                .collect();
            let exact_pool: Vec<ExactRow> = exact_rows
                .into_iter()
                .map(|r| ExactRow {
                    id: r.get("entity_id"),
                    data_class: r.get("data_class"),
                    species: r.get::<_, Option<String>>("species").unwrap_or_default(),
                    matched: r.get("matched"),
                    name_kind: r.get("name_kind"),
                    is_current: r.get("is_current"),
                    symbol: r.get("current_symbol"),
                })
                .collect();
            // Select the winning exact tier across the full pool first, then apply Dmel preference
            // only *within* that winning tier so a stale Dmel synonym never displaces a current
            // non-Dmel / disease_model / NULL-species exact symbol.
            let mut j2g_winners = select_direct_symbol_tier(lookup_q, &exact_pool, false);
            if species_opt.is_none() && j2g_winners.len() > 1 {
                let dmel_winners: Vec<&ExactRow> = j2g_winners
                    .iter()
                    .copied()
                    .filter(|r| r.species == "Dmel")
                    .collect();
                if !dmel_winners.is_empty() {
                    j2g_winners = dmel_winners;
                }
            }
            // Merge winning exact rows (including CG/CR/GA annotation IDs and any exact rows that
            // fell past `candidates.sql`'s LIMIT 200) before ranking.
            for er in &j2g_winners {
                if er.name_kind == "annotation_id"
                    || !cands.iter().any(|c| {
                        c.id == er.id && c.matched == er.matched && c.name_kind == er.name_kind
                    })
                {
                    cands.push(Candidate {
                        id: er.id.clone(),
                        data_class: er.data_class.clone(),
                        species: er.species.clone(),
                        symbol: er.symbol.clone(),
                        matched: er.matched.clone(),
                        name_kind: er.name_kind.clone(),
                        is_current: er.is_current,
                        sim: 1.0,
                        score: 0,
                    });
                }
            }
            if cands.is_empty() {
                return Err(ToolError::NotFound {
                    tool: T,
                    message: format!("no FlyBase entity matches '{q}'; try search for free text"),
                });
            }
            let mut ranked = rank(lookup_q, cands, species_opt);
            // Promote the winning Jump-to-Gene tier ahead of fuzzy / wrong-case matches (e.g.
            // `err` -> erratic over case-insensitive `ERR`, `dl` -> dorsal over `Dl`, `CG9533` ->
            // Adcy1), without letting a historical synonym displace a current exact-case match
            // already ranked #1 (such as a current stock number like `6353`).
            let top_is_current_exact_case = ranked[0].is_current && ranked[0].matched == lookup_q;
            let winners_are_current_or_ann = j2g_winners
                .iter()
                .any(|r| r.is_current || r.name_kind == "annotation_id");
            if !j2g_winners.is_empty() && (winners_are_current_or_ann || !top_is_current_exact_case)
            {
                let winner_ids: HashSet<&str> = j2g_winners.iter().map(|r| r.id.as_str()).collect();
                let mut promoted = Vec::with_capacity(ranked.len());
                let mut rest = Vec::with_capacity(ranked.len());
                for item in ranked {
                    if winner_ids.contains(item.id.as_str()) {
                        promoted.push(item);
                    } else {
                        rest.push(item);
                    }
                }
                promoted.extend(rest);
                ranked = promoted;
            }
            let take_n = if !explicit_limit && ranked[0].score >= 1300 {
                let exact_cnt = ranked.iter().take_while(|c| c.score >= 1300).count();
                (exact_cnt + 3).min(limit)
            } else {
                limit
            };
            for c in ranked.into_iter().take(take_n) {
                let mut obj = serde_json::Map::new();
                obj.insert("id".into(), json!(c.id));
                if let Some(sym) = &c.symbol {
                    obj.insert("symbol".into(), json!(sym));
                }
                obj.insert("data_class".into(), json!(c.data_class));
                if !c.species.is_empty() {
                    obj.insert("species".into(), json!(c.species));
                }
                if c.symbol.as_deref() != Some(c.matched.as_str()) {
                    obj.insert("matched".into(), json!(c.matched));
                }
                if c.name_kind != "symbol" {
                    obj.insert("match_kind".into(), json!(c.name_kind));
                }
                matches.push(serde_json::Value::Object(obj));
            }
        }
        let top = &matches[0];
        let replaced: Vec<&str> = top["replaced_by"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        // Link the current entity: the replacement for an updated or split ID, else the match itself.
        let top_id = replaced
            .first()
            .copied()
            .or(top["id"].as_str())
            .unwrap_or("?")
            .to_string();
        let class = top["data_class"].as_str().unwrap_or("?");
        let symbol_note = top["symbol"]
            .as_str()
            .map(|s| format!(", symbol {s}"))
            .unwrap_or_default();
        let summary = match top["status"].as_str() {
            Some("updated") => {
                format!(
                    "'{q}' is a secondary ID; it was replaced by {top_id} ({class}{symbol_note})."
                )
            }
            Some("split") => format!(
                "'{q}' was split into {}. Linked the first; check each before use.",
                replaced.join(", ")
            ),
            Some("obsolete") => {
                format!("'{q}' is an obsolete FlyBase ID with no current replacement.")
            }
            _ => format!(
                "'{q}' resolves to {top_id} ({class}{symbol_note}). {} match(es).",
                matches.len()
            ),
        };
        Ok(Envelope::new(T, &self.release)
            .summary(summary)
            .link("report", report_link(&top_id))
            .field("matches", json!(matches))
            .finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn c(id: &str, matched: &str, kind: &str, species: &str, current: bool, sim: f32) -> Candidate {
        Candidate {
            id: id.into(),
            data_class: "gene".into(),
            species: species.into(),
            symbol: None,
            matched: matched.into(),
            name_kind: kind.into(),
            is_current: current,
            sim,
            score: 0,
        }
    }
    #[test]
    fn current_fullname_beats_stale_symbol() {
        let r = rank(
            "notch",
            vec![
                c("FBgn_stale", "notch", "symbol", "Dmel", false, 1.0),
                c("FBgn_cur", "Notch", "fullname", "Dmel", true, 1.0),
            ],
            None,
        );
        assert_eq!(r[0].id, "FBgn_cur");
        assert_eq!(r[0].score, 1350);
        assert_eq!(r[1].score, 1050);
    }
    #[test]
    fn kept_candidate_per_id_is_deterministic() {
        let a = c("FBgn1", "Notch", "fullname", "Dmel", true, 1.0);
        let b = c("FBgn1", "notch", "fullname", "Dmel", true, 1.0);
        let x = rank("notch", vec![a.clone(), b.clone()], None);
        let y = rank("notch", vec![b, a], None);
        assert_eq!(x.len(), 1);
        assert_eq!(x[0].matched, y[0].matched);
        assert_eq!(x[0].matched, "Notch");
    }
    #[test]
    fn gene_beats_alleles_on_equal_score() {
        let mut ct = c("FBal0002094", "notch", "synonym", "Dmel", true, 1.0);
        ct.data_class = "allele".into();
        let mut vg = c("FBal0017897", "Notch", "synonym", "Dmel", true, 1.0);
        vg.data_class = "allele".into();
        let mut tr = c("FBtr0000001", "Notch", "synonym", "Dmel", true, 1.0);
        tr.data_class = "transcript".into();
        let n = c("FBgn0004647", "Notch", "fullname", "Dmel", true, 1.0);
        let r = rank("Notch", vec![tr, ct, vg, n], Some("Dmel"));
        assert!(r.iter().all(|x| x.score == 1300));
        let ids: Vec<&str> = r.iter().map(|x| x.id.as_str()).collect();
        assert_eq!(
            ids,
            ["FBgn0004647", "FBal0002094", "FBal0017897", "FBtr0000001"]
        );
    }
    #[test]
    fn like_escape_quotes_wildcards() {
        assert_eq!(like_escape("w[1118]"), "w[1118]");
        assert_eq!(like_escape("50%_a\\b"), "50\\%\\_a\\\\b");
    }
    #[test]
    fn exact_symbol_beats_fullname_and_prefix() {
        let r = rank(
            "N",
            vec![
                c("FBgn0001", "Notch", "fullname", "Dmel", true, 0.3),
                c("FBgn0004647", "N", "symbol", "Dmel", true, 1.0),
                c("FBgn0002", "Nup", "symbol", "Dmel", true, 0.5),
            ],
            None,
        );
        assert_eq!(r[0].id, "FBgn0004647");
        assert_eq!(r[1].id, "FBgn0002");
    }
    #[test]
    fn dmel_bonus_only_when_species_unspecified() {
        let a = rank(
            "N",
            vec![
                c("FBgn_sim", "N", "symbol", "Dsim", true, 1.0),
                c("FBgn_mel", "N", "symbol", "Dmel", true, 1.0),
            ],
            None,
        );
        assert_eq!(a[0].id, "FBgn_mel");
        let b = rank(
            "N",
            vec![
                c("FBgn_sim", "N", "symbol", "Dsim", true, 1.0),
                c("FBgn_mel", "N", "symbol", "Dmel", true, 1.0),
            ],
            Some("Dsim"),
        );
        assert_eq!(b[0].score, b[1].score);
    }
    #[test]
    fn same_id_appears_once_with_best_score() {
        let r = rank(
            "notch",
            vec![
                c("FBgn0004647", "Notch", "fullname", "Dmel", true, 1.0),
                c("FBgn0004647", "N", "symbol", "Dmel", true, 0.2),
            ],
            None,
        );
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].score, 1350);
    }
    #[test]
    fn fb_prefix_is_canonicalized_only_for_id_shaped_input() {
        assert_eq!(normalize_fb_prefix("fbgn0004647"), "FBgn0004647");
        assert_eq!(normalize_fb_prefix("FBGN0004647"), "FBgn0004647");
        assert_eq!(normalize_fb_prefix("FBog0000012345"), "FBog0000012345");
        assert!(matches!(
            normalize_fb_prefix("FBgn0004647"),
            Cow::Borrowed(_)
        ));
        assert_eq!(normalize_fb_prefix("fbgn004647"), "fbgn004647");
        assert_eq!(normalize_fb_prefix("Notch"), "Notch");
        assert_eq!(normalize_fb_prefix("fb1n0004647"), "fb1n0004647");
        assert!(looks_like_fb_id(&normalize_fb_prefix("FBAL0012701")));
    }
    #[test]
    fn fb_id_detection_and_class() {
        assert!(looks_like_fb_id("FBgn0004647"));
        assert!(looks_like_fb_id("FBog0000012345"));
        assert!(!looks_like_fb_id("FBgn004647"));
        assert!(!looks_like_fb_id("Notch"));
        assert_eq!(class_of("é"), "unknown");
        assert_eq!(class_of("FB"), "unknown");
        assert_eq!(class_of("FBal0012701"), "allele");
    }

    fn er(
        id: &str,
        data_class: &str,
        matched: &str,
        name_kind: &str,
        sym: Option<&str>,
    ) -> ExactRow {
        er_cur(id, data_class, matched, name_kind, true, sym)
    }

    fn er_cur(
        id: &str,
        data_class: &str,
        matched: &str,
        name_kind: &str,
        is_current: bool,
        sym: Option<&str>,
    ) -> ExactRow {
        ExactRow {
            id: id.into(),
            data_class: data_class.into(),
            species: "Dmel".into(),
            matched: matched.into(),
            name_kind: name_kind.into(),
            is_current,
            symbol: sym.map(str::to_owned),
        }
    }

    #[test]
    fn direct_symbol_tier_resolves_notch_and_wingless_to_gene_over_alleles() {
        let notch = vec![
            er("FBgn0004647", "gene", "Notch", "fullname", Some("N")),
            er(
                "FBal0017897",
                "allele",
                "Notch",
                "fullname",
                Some("vg[No1]"),
            ),
            er("FBal0002094", "allele", "notch", "fullname", Some("ct[n]")),
        ];
        let hit = select_direct_symbol_tier("Notch", &notch, false);
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].id, "FBgn0004647");

        // Lowercase "notch" still resolves to the Notch gene, not allele ct[n].
        let lower = select_direct_symbol_tier("notch", &notch, false);
        assert_eq!(lower.len(), 1);
        assert_eq!(lower[0].id, "FBgn0004647");

        // Exact-case-symbol-only mode stops when only fullnames exist.
        assert!(select_direct_symbol_tier("Notch", &notch, true).is_empty());
    }

    #[test]
    fn direct_symbol_tier_prefers_gene_on_cross_class_exact_symbol_and_preserves_distinct_case() {
        // Exact-case symbol collision across classes: gene wins over cell_line / gene_group.
        let d_cands = vec![
            er("FBgn0000411", "gene", "D", "symbol", Some("D")),
            er("FBtc0000013", "cell_line", "D", "symbol", None),
        ];
        assert_eq!(
            select_direct_symbol_tier("D", &d_cands, false)[0].id,
            "FBgn0000411"
        );

        let aqp_cands = vec![
            er("FBgn0033807", "gene", "AQP", "symbol", Some("AQP")),
            er("FBgg0000645", "gene_group", "AQP", "symbol", None),
        ];
        assert_eq!(
            select_direct_symbol_tier("AQP", &aqp_cands, false)[0].id,
            "FBgn0033807"
        );

        // Distinct case preserves balancer / gene_group exact-case symbols while letting gene win on its case or lowercase.
        let cut_cands = vec![
            er("FBgn0004198", "gene", "cut", "fullname", Some("ct")),
            er("FBgg0000741", "gene_group", "CUT", "symbol", None),
        ];
        assert_eq!(
            select_direct_symbol_tier("cut", &cut_cands, false)[0].id,
            "FBgn0004198"
        );
        assert_eq!(
            select_direct_symbol_tier("Cut", &cut_cands, false)[0].id,
            "FBgn0004198"
        );
        assert_eq!(
            select_direct_symbol_tier("CUT", &cut_cands, false)[0].id,
            "FBgg0000741"
        );

        let tm1_cands = vec![
            er("FBgn0003721", "gene", "Tm1", "symbol", Some("Tm1")),
            er("FBba0000042", "balancer", "TM1", "symbol", Some("TM1")),
        ];
        assert_eq!(
            select_direct_symbol_tier("Tm1", &tm1_cands, false)[0].id,
            "FBgn0003721"
        );
        assert_eq!(
            select_direct_symbol_tier("TM1", &tm1_cands, false)[0].id,
            "FBba0000042"
        );
        assert_eq!(
            select_direct_symbol_tier("tm1", &tm1_cands, false)[0].id,
            "FBgn0003721"
        );

        // Non-gene-only case-insensitive symbol still resolves cleanly.
        let cyo_cands = vec![er("FBba0000025", "balancer", "CyO", "symbol", Some("CyO"))];
        assert_eq!(
            select_direct_symbol_tier("cyo", &cyo_cands, false)[0].id,
            "FBba0000025"
        );
    }

    #[test]
    fn direct_symbol_tier_keeps_true_gene_collisions_ambiguous() {
        // Two Dmel genes sharing the same exact-case fullname stay ambiguous.
        let cherub = vec![
            er("FBgn0000306", "gene", "cherub", "fullname", Some("che")),
            er(
                "FBgn0262972",
                "gene",
                "cherub",
                "fullname",
                Some("lncRNA:cherub"),
            ),
        ];
        assert_eq!(select_direct_symbol_tier("cherub", &cherub, false).len(), 2);

        // Two case-distinct Dmel gene symbols stay unambiguous on exact case, ambiguous on wrong case.
        let dl = vec![
            er("FBgn0260632", "gene", "dl", "symbol", Some("dl")),
            er("FBgn0000463", "gene", "Dl", "symbol", Some("Dl")),
        ];
        assert_eq!(
            select_direct_symbol_tier("dl", &dl, false)[0].id,
            "FBgn0260632"
        );
        assert_eq!(
            select_direct_symbol_tier("Dl", &dl, false)[0].id,
            "FBgn0000463"
        );
        assert_eq!(select_direct_symbol_tier("dL", &dl, false).len(), 2);

        // Exact-case gene fullname `pale` beats case-insensitive gene symbol `Pale`, while `Pale` keeps its symbol match.
        let pale = vec![
            er("FBgn0005327", "gene", "Pale", "symbol", Some("Pale")),
            er("FBgn0005327", "gene", "Pale", "fullname", Some("Pale")),
            er("FBgn0005626", "gene", "pale", "fullname", Some("ple")),
        ];
        assert_eq!(
            select_direct_symbol_tier("Pale", &pale, false)[0].id,
            "FBgn0005327"
        );
        assert_eq!(
            select_direct_symbol_tier("pale", &pale, false)[0].id,
            "FBgn0005626"
        );
        assert_eq!(
            select_direct_symbol_tier("PALE", &pale, false)[0].id,
            "FBgn0005327"
        );
    }

    #[test]
    fn direct_symbol_tier_matches_jump_to_gene_synonyms_and_annotation_ids() {
        // Renamed gene `rut` / `RUT` / `rutabaga` / `CG9533` -> FBgn0003301 (Adcy1).
        let rut = vec![
            er_cur("FBgn0003301", "gene", "rut", "symbol", false, Some("Adcy1")),
            er_cur("FBgn0003301", "gene", "Rut", "symbol", false, Some("Adcy1")),
            er_cur("FBgn0003301", "gene", "RUT", "symbol", false, Some("Adcy1")),
            er_cur(
                "FBgn0003301",
                "gene",
                "rutabaga",
                "fullname",
                false,
                Some("Adcy1"),
            ),
        ];
        assert_eq!(
            select_direct_symbol_tier("rut", &rut, false)[0].id,
            "FBgn0003301"
        );
        assert_eq!(
            select_direct_symbol_tier("rUt", &rut, false)[0].id,
            "FBgn0003301"
        );
        assert_eq!(
            select_direct_symbol_tier("rutabaga", &rut, false)[0].id,
            "FBgn0003301"
        );
        assert_eq!(
            select_direct_symbol_tier("RUTABAGA", &rut, false)[0].id,
            "FBgn0003301"
        );
        // Strict exact-case-current mode ignores non-current synonyms (protects orthologs like TP53).
        assert!(select_direct_symbol_tier("rut", &rut, true).is_empty());

        // Exact-case historical gene symbol `err` beats case-insensitive current gene symbol `ERR`.
        let err = vec![
            er_cur("FBgn0035849", "gene", "ERR", "symbol", true, Some("ERR")),
            er_cur(
                "FBgn0000585",
                "gene",
                "err",
                "symbol",
                false,
                Some("erratic"),
            ),
        ];
        assert_eq!(
            select_direct_symbol_tier("err", &err, false)[0].id,
            "FBgn0000585"
        );
        assert_eq!(
            select_direct_symbol_tier("ERR", &err, false)[0].id,
            "FBgn0035849"
        );
        assert_eq!(
            select_direct_symbol_tier("Err", &err, false)[0].id,
            "FBgn0035849"
        );
        assert!(select_direct_symbol_tier("err", &err, true).is_empty());
        assert_eq!(
            select_direct_symbol_tier("ERR", &err, true)[0].id,
            "FBgn0035849"
        );

        // Current `cherub` fullname ambiguity is preserved even when one gene also has a stale `cherub` symbol.
        let cherub = vec![
            er_cur(
                "FBgn0000306",
                "gene",
                "cherub",
                "fullname",
                true,
                Some("che"),
            ),
            er_cur(
                "FBgn0262972",
                "gene",
                "cherub",
                "fullname",
                true,
                Some("lncRNA:cherub"),
            ),
            er_cur(
                "FBgn0262972",
                "gene",
                "cherub",
                "symbol",
                false,
                Some("lncRNA:cherub"),
            ),
        ];
        assert_eq!(select_direct_symbol_tier("cherub", &cherub, false).len(), 2);

        // Authoritative annotation ID beats stale synonym on another gene.
        let cg = vec![
            er_cur(
                "FBgn0003301",
                "gene",
                "CG9533",
                "annotation_id",
                true,
                Some("Adcy1"),
            ),
            er_cur(
                "FBgn9999999",
                "gene",
                "CG9533",
                "symbol",
                false,
                Some("other"),
            ),
        ];
        assert_eq!(
            select_direct_symbol_tier("cg9533", &cg, false)[0].id,
            "FBgn0003301"
        );
        assert!(select_direct_symbol_tier("CG9533", &cg, true).is_empty());

        // Ambiguous stale gene synonyms stay ambiguous (never guess).
        let amb_stale = vec![
            er_cur("FBgn0000001", "gene", "foo", "symbol", false, Some("geneA")),
            er_cur("FBgn0000002", "gene", "foo", "symbol", false, Some("geneB")),
        ];
        assert_eq!(select_direct_symbol_tier("foo", &amb_stale, false).len(), 2);

        // Balancer nickname (e.g. CyO) resolves at current nickname tier and ignores stale allele/aberration synonyms,
        // while never hijacking a gene's exact-case current fullname or strict symbol-only probes.
        let cyo = vec![
            er_cur(
                "FBba0000025",
                "balancer",
                "CyO",
                "nickname",
                true,
                Some("CyO"),
            ),
            er_cur(
                "FBab0004786",
                "aberration",
                "CyO",
                "symbol",
                false,
                Some("In(2LR)CyO"),
            ),
        ];
        assert_eq!(
            select_direct_symbol_tier("CyO", &cyo, false)[0].id,
            "FBba0000025"
        );
        assert!(select_direct_symbol_tier("CyO", &cyo, true).is_empty());

        let nick_vs_gene_fn = vec![
            er_cur("FBab0000001", "aberration", "Notch", "nickname", true, None),
            er_cur("FBgn0004647", "gene", "Notch", "fullname", true, Some("N")),
        ];
        assert_eq!(
            select_direct_symbol_tier("Notch", &nick_vs_gene_fn, false)[0].id,
            "FBgn0004647"
        );

        // Dedup prefers primary `symbol` over `nickname` regardless of SQL row order.
        let reversed_order = vec![
            er_cur(
                "FBgn0000001",
                "gene",
                "foo",
                "nickname",
                false,
                Some("geneA"),
            ),
            er_cur("FBgn0000001", "gene", "foo", "symbol", false, Some("geneA")),
            er_cur("FBgn0000002", "gene", "foo", "symbol", false, Some("geneB")),
        ];
        assert_eq!(
            select_direct_symbol_tier("foo", &reversed_order, false).len(),
            2
        );

        // Dmel\ prefix helper.
        assert_eq!(strip_dmel_prefix("Dmel\\rut"), "rut");
        assert_eq!(strip_dmel_prefix("dmel\\Adcy1"), "Adcy1");
        assert_eq!(strip_dmel_prefix("Dmel\\"), "Dmel\\");
        assert_eq!(strip_dmel_prefix("Hsap\\ADCY1"), "Hsap\\ADCY1");
    }
}
