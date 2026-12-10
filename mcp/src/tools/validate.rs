mod website;

use crate::backends::cache::ResponseCache;
use crate::{
    backends::{chado::Chado, species::normalize_species},
    error::{ToolError, ToolResult},
    limits::MAX_JSON_BYTES,
    output::{Envelope, complete},
    server::FlyBaseServer,
    tools::resolve::{
        DataClass, FLYBASE_ID_PATTERN, class_of, looks_like_fb_id, normalize_fb_prefix, resolve_ids,
    },
};
use deadpool_postgres::Object;
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, btree_map::Entry};
use tokio_postgres::{Row, types::ToSql};

const MAX_VALIDATE_IDS: usize = 50_000;
const DEFAULT_PAGE_ROWS: usize = 50;
const MAX_PAGE_ROWS: usize = 1_000;
const MAX_CANDIDATE_ROWS: i64 = 25_000;

#[derive(Deserialize, Serialize, JsonSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum ValidationMode {
    #[default]
    Standard,
    Website,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValidateParams {
    /// standard (default) or website (FlyBase website ID Validator).
    #[serde(default)]
    pub mode: ValidationMode,
    /// Website mode: include synonyms and secondary IDs (default true).
    pub include_synonyms: Option<bool>,
    /// Website mode: include non-Dmel matches (default false).
    pub include_non_dmel: Option<bool>,
    /// Website mode: report_id from page 1 (required when offset > 0).
    #[schemars(length(min = 32, max = 32))]
    pub report_id: Option<String>,
    /// IDs, exact symbols/full names/synonyms, annotation IDs (CG/CR/GA), or external IDs (up to 50,000 standard; 1,000 website).
    #[schemars(length(min = 1, max = 50000))]
    pub ids: Vec<String>,
    /// Standard mode: restrict matches to one data class (e.g. gene).
    pub target_class: Option<DataClass>,
    /// Standard mode: species code for symbol matching (default any).
    pub species: Option<String>,
    /// Zero-based index of first input to return.
    pub offset: Option<usize>,
    /// Max results per page (1-1,000; default 50 standard, 100 website).
    #[schemars(range(min = 1, max = 1000))]
    pub limit: Option<usize>,
}

#[derive(Serialize)]
struct ValidatePage<'a> {
    inputs: &'a [String],
    target_class: Option<DataClass>,
    species: Option<&'a str>,
    offset: usize,
    total: usize,
    paged: bool,
}

impl ValidatePage<'_> {
    fn input_limit(&self, tool: &'static str, reason: &str) -> ToolError {
        let mut message = format!("input at offset {} {reason}", self.offset);
        let next = self.offset + 1;
        if next < self.total {
            message.push_str(&format!(
                ". Use offset={next} to continue with later inputs"
            ));
        }
        ToolError::LimitExceeded { tool, message }
    }
}

impl ValidateParams {
    fn page(&self, tool: &'static str) -> ToolResult<ValidatePage<'_>> {
        let total = self.ids.len();
        if total == 0 {
            return Err(ToolError::InvalidInput {
                tool,
                arg: "ids",
                message: "provide at least one identifier".into(),
            });
        }
        if total > MAX_VALIDATE_IDS {
            return Err(ToolError::LimitExceeded {
                tool,
                message: format!(
                    "{MAX_VALIDATE_IDS} IDs max per call ({total} given); split the list"
                ),
            });
        }
        let offset = self.offset.unwrap_or(0);
        let limit = self.limit.unwrap_or(DEFAULT_PAGE_ROWS);
        if offset >= total {
            return Err(ToolError::InvalidInput {
                tool,
                arg: "offset",
                message: "must identify a row in the input list".into(),
            });
        }
        if !(1..=MAX_PAGE_ROWS).contains(&limit) {
            return Err(ToolError::InvalidInput {
                tool,
                arg: "limit",
                message: format!("must be between 1 and {MAX_PAGE_ROWS}"),
            });
        }
        Ok(ValidatePage {
            inputs: &self.ids[offset..(offset + limit).min(total)],
            target_class: self.target_class,
            species: self.species.as_deref(),
            offset,
            total,
            paged: total > limit || self.offset.is_some() || self.limit.is_some(),
        })
    }
}

#[derive(Default)]
struct Hit {
    ids: Vec<String>,
    /// Symbol per matched ID, so the reported symbol is the one of the first ID left after the class filter.
    symbols: BTreeMap<String, Option<String>>,
    status: &'static str,
    matched_by: &'static str,
    note: Option<String>,
}

impl Hit {
    fn push(&mut self, id: String, symbol: impl FnOnce() -> Option<String>) {
        if let Entry::Vacant(entry) = self.symbols.entry(id.clone()) {
            entry.insert(symbol());
            self.ids.push(id);
        }
    }

    fn resolve_for_class(
        &self,
        target_class: Option<DataClass>,
    ) -> (Vec<&String>, &'static str, Option<String>) {
        let ids: Vec<&String> = self
            .ids
            .iter()
            .filter(|id| target_class.is_none_or(|c| class_of(id) == c.as_str()))
            .collect();
        // The class filter can empty a hit or narrow an ambiguous one to a single match; status and note follow.
        let narrowed = ids.len() < self.ids.len();
        let (status, note) = if ids.is_empty() && !self.ids.is_empty() {
            (
                "unknown",
                Some(format!(
                    "matches exist but none of class {}",
                    target_class.map(|c| c.as_str()).unwrap_or("")
                )),
            )
        } else if self.status == "ambiguous" && ids.len() == 1 {
            let narrowed_status = if self.matched_by == "synonym" {
                "updated"
            } else {
                "matched"
            };
            (
                narrowed_status,
                Some(format!(
                    "{} entities matched; target_class kept one",
                    self.ids.len()
                )),
            )
        } else if narrowed && self.status == "ambiguous" {
            (
                "ambiguous",
                Some(format!(
                    "{} entities match after the class filter; pick one",
                    ids.len()
                )),
            )
        } else {
            (self.status, self.note.clone())
        };
        (ids, status, note)
    }
}

async fn lookup_candidates(
    conn: &Object,
    tool: &'static str,
    query: &str,
    params: &[&(dyn ToSql + Sync)],
    page: &ValidatePage<'_>,
) -> ToolResult<Vec<Row>> {
    let fetch = MAX_CANDIDATE_ROWS + 1;
    let mut params = params.to_vec();
    params.push(&fetch);
    let rows = Chado::query_on(conn, tool, query, &params).await?;
    if rows.len() as i64 > MAX_CANDIDATE_ROWS {
        if page.inputs.len() == 1 {
            return Err(page.input_limit(tool, "has too many candidate matches to return"));
        }
        return Err(ToolError::LimitExceeded {
            tool,
            message: format!(
                "too many candidate matches for this page. Retry at offset={} with a smaller limit",
                page.offset
            ),
        });
    }
    Ok(rows)
}

#[tool_router(router = tool_router_validate, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "validate_ids",
        description = "Validate and update up to 50,000 identifiers: FlyBase IDs (including 10-digit sequence feature IDs, secondary, split, and obsolete IDs), symbols, full names, synonyms (exact-case preferred), FlyBase annotation IDs (CG/CR/GA), and external IDs (UniProt, GenBank, RefSeq, Entrez Gene, HGNC:n, PubMed). Secondary IDs are known for feature classes such as FBgn and FBal only, not FBgg or FBhh. Returns one result per input in order, including duplicates. Lists over 50 inputs are paged by default (up to 1,000 per page). Repeat with the same arguments and offset=next_offset until next_offset is null. Counts cover the returned page. Use mode=website for the FlyBase ID Validator’s ordered report, with up to 1,000 ID or symbol tokens and its synonyms and non-melanogaster options. In website mode, begin at offset 0 and continue with report_id within two minutes. Use resolve for one fuzzy name."
    )]
    pub async fn validate_ids(
        &self,
        Parameters(p): Parameters<ValidateParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "validate_ids";
        let started = std::time::Instant::now();
        let res = async {
            if matches!(p.mode, ValidationMode::Website) {
                return website::validate(self, p).await;
            }
            if p.include_synonyms.is_some() || p.include_non_dmel.is_some() || p.report_id.is_some()
            {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "include_synonyms/include_non_dmel/report_id",
                    message: "these options require mode=website".into(),
                });
            }
            let page = p.page(T)?;
            let key = ResponseCache::key(T, &page);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.validate_impl(page).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn validate_impl(&self, page: ValidatePage<'_>) -> ToolResult<CallToolResult> {
        const T: &str = "validate_ids";
        let species = match page.species {
            Some(s) => Some(normalize_species(&self.chado, T, s).await?),
            None => None,
        };
        // One result per input, in input order; empty or over-long inputs are kept with status "invalid".
        let inputs: Vec<String> = page.inputs.iter().map(|s| s.trim().to_string()).collect();
        let usable = |s: &String| !s.is_empty() && s.len() <= 200;
        // Partition: FlyBase-ID-shaped inputs go to resolve_ids; everything else is tried as a symbol, stock number, and external ID.
        let mut fb: Vec<String> = inputs
            .iter()
            .filter(|s| usable(s) && looks_like_fb_id(&normalize_fb_prefix(s)))
            .map(|s| normalize_fb_prefix(s).into_owned())
            .collect();
        fb.sort();
        fb.dedup();
        let mut other: Vec<String> = inputs
            .iter()
            .filter(|s| usable(s) && !looks_like_fb_id(&normalize_fb_prefix(s)))
            .cloned()
            .collect();
        other.sort();
        other.dedup();
        let mut hits: BTreeMap<String, Hit> = BTreeMap::new();
        if !fb.is_empty() {
            for st in resolve_ids(&self.chado, T, &fb).await? {
                let note = match st.status {
                    "updated" => Some("secondary ID; use the replacement".to_string()),
                    "split" => Some("split into several current IDs".to_string()),
                    "obsolete" => Some("obsolete with no replacement".to_string()),
                    _ => None,
                };
                hits.insert(
                    st.input.clone(),
                    Hit {
                        symbols: st
                            .current_ids
                            .first()
                            .map(|id| (id.clone(), st.symbol.clone()))
                            .into_iter()
                            .collect(),
                        ids: st.current_ids,
                        status: st.status,
                        matched_by: if st.status == "unknown" {
                            "none"
                        } else {
                            "flybase_id"
                        },
                        note,
                    },
                );
            }
        }
        if !other.is_empty() {
            let conn = self.chado.get(T).await?;
            self.lookup_names(&conn, T, &other, species.as_deref(), &mut hits, &page)
                .await?;
        }
        let rows = inputs
            .iter()
            .map(|input| {
                if !usable(input) {
                    return ("invalid", json!({"input": input, "current_ids": [], "symbol": Value::Null, "data_class": Value::Null, "status": "invalid", "matched_by": "none", "note": "empty or longer than 200 characters"}));
                }
                let key = normalize_fb_prefix(input).into_owned();
                // Hits are looked up, not removed, so a duplicated input gets the same answer twice.
                let empty = Hit { status: "unknown", matched_by: "none", ..Hit::default() };
                let h = hits.get(&key).or_else(|| hits.get(input)).unwrap_or(&empty);
                let (ids, status, note) = h.resolve_for_class(page.target_class);
                let symbol = ids.first().and_then(|id| h.symbols.get(*id).cloned().flatten());
                let mut obj = serde_json::Map::new();
                obj.insert("input".into(), json!(input));
                obj.insert("current_ids".into(), json!(ids));
                if let Some(sym) = symbol {
                    obj.insert("symbol".into(), json!(sym));
                }
                if let Some(cls) = ids.first().map(|id| class_of(id)) {
                    obj.insert("data_class".into(), json!(cls));
                }
                obj.insert("status".into(), json!(status));
                obj.insert(
                    "matched_by".into(),
                    json!(if ids.is_empty() { "none" } else { h.matched_by }),
                );
                if let Some(n) = note {
                    obj.insert("note".into(), json!(n));
                }
                let row = Value::Object(obj);
                (status, row)
            });
        // Leave room for envelope and page metadata. A result always stays together with all its candidates.
        let byte_budget =
            MAX_JSON_BYTES.saturating_sub(1_024 + json!(self.release).to_string().len());
        let mut bytes = 0;
        let mut results = Vec::with_capacity(inputs.len());
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (index, (status, mut row)) in rows.enumerate() {
            let mut row_bytes = row.to_string().len() + 1;
            if row_bytes > byte_budget && status == "invalid" {
                // Keep an oversized invalid input in the result stream without echoing its entire text.
                let prefix: String = inputs[index].chars().take(200).collect();
                row["input"] = json!(prefix);
                row["input_truncated"] = json!(true);
                row["input_bytes"] = json!(page.inputs[index].len());
                row_bytes = row.to_string().len() + 1;
            }
            bytes += row_bytes;
            if bytes > byte_budget {
                if results.is_empty() {
                    return Err(
                        page.input_limit(T, "has a result exceeding the response size limit")
                    );
                }
                break;
            }
            results.push(row);
            *counts.entry(status).or_default() += 1;
        }
        let summary = format!(
            "{} input(s): {}.",
            results.len(),
            counts
                .iter()
                .map(|(k, v)| format!("{v} {k}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let next = page.offset + results.len();
        let mut env = Envelope::new(T, &self.release)
            .summary(summary)
            .field("results", Value::Array(results))
            .field("counts", json!(counts));
        if page.paged || next < page.total {
            env = env
                .field("total", json!(page.total))
                .field("offset", json!(page.offset))
                .field("next_offset", json!((next < page.total).then_some(next)));
        }
        Ok(env.finish())
    }

    /// Symbols and names through the name index, external accessions through feature_dbxref, PubMed IDs through pub_dbxref.
    async fn lookup_names(
        &self,
        conn: &Object,
        t: &'static str,
        inputs: &[String],
        species: Option<&str>,
        hits: &mut BTreeMap<String, Hit>,
        page: &ValidatePage<'_>,
    ) -> ToolResult<()> {
        let rows =
            lookup_candidates(conn, t, "validate/symbols", &[&inputs, &species], page).await?;
        let candidates: Vec<NameCandidate> = rows
            .into_iter()
            .map(|r| NameCandidate {
                input: r.get("input"),
                entity_id: r.get("entity_id"),
                species: r.get("species"),
                matched: r.get("matched"),
                name_kind: r.get("name_kind"),
                is_current: r.get("is_current"),
                current_symbol: r.get("current_symbol"),
            })
            .collect();
        apply_name_candidates(candidates, species.is_some(), hits);
        // Current symbols, full names, and stock numbers win over accessions and PubMed IDs;
        // authoritative current dbxrefs (including FlyBase Annotation IDs) and PubMed IDs win over non-current synonyms.
        let accessions: Vec<&str> = inputs
            .iter()
            .filter(|s| hits.get(*s).is_none_or(|h| h.matched_by == "synonym"))
            .map(String::as_str)
            .collect();
        if !accessions.is_empty() {
            let rows = lookup_candidates(
                conn,
                t,
                "validate/external",
                &[&accessions, &FLYBASE_ID_PATTERN],
                page,
            )
            .await?;
            for r in &rows {
                let db: &str = r.get("db");
                apply_authoritative_hit(
                    hits,
                    r.get("input"),
                    "external_id",
                    r.get("uniquename"),
                    || r.get("symbol"),
                    Some(format!("via {db}")),
                );
            }
        }
        let numbers: Vec<&str> = inputs
            .iter()
            .filter(|s| {
                hits.get(*s).is_none_or(|h| h.matched_by == "synonym")
                    && s.bytes().all(|b| b.is_ascii_digit())
            })
            .map(String::as_str)
            .collect();
        if !numbers.is_empty() {
            let rows = lookup_candidates(conn, t, "validate/pubmed", &[&numbers], page).await?;
            for r in &rows {
                apply_authoritative_hit(
                    hits,
                    r.get("input"),
                    "pubmed_id",
                    r.get("uniquename"),
                    || None,
                    r.get("miniref"),
                );
            }
        }
        finalize_ambiguity(hits);
        Ok(())
    }
}

struct NameCandidate {
    input: String,
    entity_id: String,
    species: Option<String>,
    matched: String,
    name_kind: String,
    is_current: bool,
    current_symbol: Option<String>,
}

/// Rank name-index candidates per input so exact-case matches (including exact-case
/// synonyms like `err` -> `erratic`) take precedence over case-insensitive fallbacks
/// on unrelated current symbols (like `ERR`), without letting unrelated non-Dmel
/// synonyms override a Dmel case-insensitive current symbol when no species is given.
fn name_tier(
    input: &str,
    matched: &str,
    kind: &str,
    is_current: bool,
    preferred_species: bool,
) -> u8 {
    let exact = matched == input;
    let is_sym = kind == "symbol" || kind == "stock_number";
    match (exact, is_current, preferred_species, is_sym) {
        (true, true, _, true) => 0,
        (true, true, _, false) => 1,
        (true, false, true, true) => 2,
        (true, false, true, false) => 3,
        (false, true, _, true) => 4,
        (false, true, _, false) => 5,
        (true, false, false, true) => 6,
        (true, false, false, false) => 7,
        (false, false, _, true) => 8,
        (false, false, _, false) => 9,
    }
}

fn apply_name_candidates(
    candidates: Vec<NameCandidate>,
    species_filtered: bool,
    hits: &mut BTreeMap<String, Hit>,
) {
    let mut best: BTreeMap<String, u8> = BTreeMap::new();
    for c in &candidates {
        let preferred = species_filtered || c.species.as_deref() == Some("Dmel");
        let tr = name_tier(&c.input, &c.matched, &c.name_kind, c.is_current, preferred);
        best.entry(c.input.clone())
            .and_modify(|b| *b = (*b).min(tr))
            .or_insert(tr);
    }
    for c in candidates {
        let preferred = species_filtered || c.species.as_deref() == Some("Dmel");
        if name_tier(&c.input, &c.matched, &c.name_kind, c.is_current, preferred) != best[&c.input]
        {
            continue;
        }
        let (status, matched_by, note) = if !c.is_current {
            (
                "updated",
                "synonym",
                Some("synonym of current symbol".to_string()),
            )
        } else if c.name_kind == "stock_number" {
            ("matched", "stock_number", None)
        } else {
            ("matched", "symbol", None)
        };
        let is_current = c.is_current;
        let current_symbol = c.current_symbol;
        let matched = c.matched;
        let h = hits.entry(c.input).or_insert_with(|| Hit {
            status,
            matched_by,
            note,
            ..Hit::default()
        });
        h.push(c.entity_id, || {
            current_symbol.or_else(|| is_current.then_some(matched))
        });
    }
}

/// Insert an authoritative external_id or pubmed_id hit, replacing any prior non-current
/// synonym hit so stale synonyms cannot shadow current accessions, CG/CR annotation IDs,
/// or PubMed IDs.
fn apply_authoritative_hit(
    hits: &mut BTreeMap<String, Hit>,
    input: String,
    matched_by: &'static str,
    entity_id: String,
    symbol: impl FnOnce() -> Option<String>,
    note: Option<String>,
) {
    let entry = hits.entry(input);
    let h = match entry {
        Entry::Occupied(mut occ) if occ.get().matched_by == "synonym" => {
            occ.insert(Hit {
                status: "matched",
                matched_by,
                ..Hit::default()
            });
            occ.into_mut()
        }
        Entry::Occupied(occ) => occ.into_mut(),
        Entry::Vacant(vac) => vac.insert(Hit {
            status: "matched",
            matched_by,
            ..Hit::default()
        }),
    };
    h.push(entity_id, symbol);
    h.note = note;
}

fn finalize_ambiguity(hits: &mut BTreeMap<String, Hit>) {
    for h in hits.values_mut() {
        if (h.status == "matched" || (h.status == "updated" && h.matched_by == "synonym"))
            && h.ids.len() > 1
        {
            h.status = "ambiguous";
            h.note = Some(format!("{} entities match; pick one", h.ids.len()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(
        input: &str,
        entity_id: &str,
        species: Option<&str>,
        matched: &str,
        name_kind: &str,
        is_current: bool,
        current_symbol: Option<&str>,
    ) -> NameCandidate {
        NameCandidate {
            input: input.into(),
            entity_id: entity_id.into(),
            species: species.map(str::to_string),
            matched: matched.into(),
            name_kind: name_kind.into(),
            is_current,
            current_symbol: current_symbol.map(str::to_string),
        }
    }

    #[test]
    fn exact_case_synonym_beats_case_insensitive_current_symbol() {
        let mut hits = BTreeMap::new();
        apply_name_candidates(
            vec![
                cand(
                    "err",
                    "FBgn0035849",
                    Some("Dmel"),
                    "ERR",
                    "symbol",
                    true,
                    Some("ERR"),
                ),
                cand(
                    "err",
                    "FBgn0000585",
                    Some("Dmel"),
                    "err",
                    "symbol",
                    false,
                    Some("erratic"),
                ),
                cand(
                    "ERR",
                    "FBgn0035849",
                    Some("Dmel"),
                    "ERR",
                    "symbol",
                    true,
                    Some("ERR"),
                ),
            ],
            false,
            &mut hits,
        );
        finalize_ambiguity(&mut hits);
        let err = &hits["err"];
        assert_eq!(err.ids, vec!["FBgn0000585"]);
        assert_eq!(err.status, "updated");
        assert_eq!(err.matched_by, "synonym");
        assert_eq!(
            err.symbols.get("FBgn0000585").and_then(|s| s.as_deref()),
            Some("erratic")
        );

        let upper = &hits["ERR"];
        assert_eq!(upper.ids, vec!["FBgn0035849"]);
        assert_eq!(upper.status, "matched");
        assert_eq!(upper.matched_by, "symbol");
    }

    #[test]
    fn exact_case_current_symbol_beats_exact_case_synonym() {
        let mut hits = BTreeMap::new();
        apply_name_candidates(
            vec![
                cand(
                    "N",
                    "FBgn0004647",
                    Some("Dmel"),
                    "N",
                    "symbol",
                    true,
                    Some("N"),
                ),
                cand(
                    "N",
                    "FBgn0001956",
                    Some("Dmel"),
                    "N",
                    "symbol",
                    false,
                    Some("other"),
                ),
                cand(
                    "N",
                    "FBal0145092",
                    Some("Dmel"),
                    "n",
                    "fullname",
                    true,
                    Some("al"),
                ),
            ],
            true,
            &mut hits,
        );
        let n = &hits["N"];
        assert_eq!(n.ids, vec!["FBgn0004647"]);
        assert_eq!(n.status, "matched");
        assert_eq!(n.matched_by, "symbol");
    }

    #[test]
    fn non_dmel_synonym_does_not_beat_dmel_case_insensitive_current_when_unfiltered() {
        let mut hits = BTreeMap::new();
        apply_name_candidates(
            vec![
                cand(
                    "YKI",
                    "FBgn0034970",
                    Some("Dmel"),
                    "yki",
                    "symbol",
                    true,
                    Some("yki"),
                ),
                cand(
                    "YKI",
                    "FBgn0299999",
                    Some("Hsap"),
                    "YKI",
                    "symbol",
                    false,
                    Some("YAP1"),
                ),
                cand("YKI", "FBtp9999999", None, "YKI", "symbol", false, None),
            ],
            false,
            &mut hits,
        );
        let h = &hits["YKI"];
        assert_eq!(h.ids, vec!["FBgn0034970"]);
        assert_eq!(h.status, "matched");
        assert_eq!(h.matched_by, "symbol");
    }

    #[test]
    fn multi_entity_synonym_promotes_to_ambiguous_and_target_class_narrows_to_updated() {
        let mut hits = BTreeMap::new();
        apply_name_candidates(
            vec![
                cand(
                    "h",
                    "FBgn0001168",
                    Some("Dmel"),
                    "h",
                    "symbol",
                    false,
                    Some("hry"),
                ),
                cand(
                    "h",
                    "FBal0009788",
                    Some("Dmel"),
                    "h",
                    "symbol",
                    false,
                    Some("l(3)68Aa[8]"),
                ),
            ],
            true,
            &mut hits,
        );
        finalize_ambiguity(&mut hits);
        let h = &hits["h"];
        assert_eq!(h.status, "ambiguous");
        assert_eq!(h.matched_by, "synonym");
        assert_eq!(h.ids, vec!["FBgn0001168", "FBal0009788"]);

        let (ids, status, note) = h.resolve_for_class(Some(DataClass::Gene));
        assert_eq!(ids, vec![&"FBgn0001168".to_string()]);
        assert_eq!(status, "updated");
        assert!(note.unwrap().contains("target_class kept one"));
        assert_eq!(
            h.symbols.get("FBgn0001168").and_then(|s| s.as_deref()),
            Some("hry")
        );
    }

    #[test]
    fn authoritative_external_hit_replaces_stale_synonym_without_mixing_ids() {
        let mut hits = BTreeMap::new();
        apply_name_candidates(
            vec![cand(
                "CG10480",
                "FBgn9999991",
                Some("Dmel"),
                "CG10480",
                "symbol",
                false,
                Some("stale"),
            )],
            false,
            &mut hits,
        );
        apply_authoritative_hit(
            &mut hits,
            "CG10480".into(),
            "external_id",
            "FBgn0002638".into(),
            || Some("Rcc1".into()),
            Some("via FlyBase Annotation IDs".into()),
        );
        finalize_ambiguity(&mut hits);
        let h = &hits["CG10480"];
        assert_eq!(h.ids, vec!["FBgn0002638"]);
        assert_eq!(h.status, "matched");
        assert_eq!(h.matched_by, "external_id");
        assert_eq!(h.note.as_deref(), Some("via FlyBase Annotation IDs"));
    }

    #[test]
    fn non_feature_synonym_does_not_echo_old_synonym_as_current_symbol() {
        let mut hits = BTreeMap::new();
        apply_name_candidates(
            vec![cand(
                "OLD_GRP",
                "FBgg0000040",
                Some("Dmel"),
                "OLD_GRP",
                "symbol",
                false,
                None,
            )],
            true,
            &mut hits,
        );
        let h = &hits["OLD_GRP"];
        assert_eq!(h.ids, vec!["FBgg0000040"]);
        assert_eq!(h.status, "updated");
        assert_eq!(
            h.symbols.get("FBgg0000040").and_then(|s| s.as_deref()),
            None
        );
    }
}
