mod website_download;

use crate::backends::cache::ResponseCache;
use crate::{
    backends::{
        bulk_sequence::{BulkRegion, FastaBatch, TOOL, too_many_bytes},
        chado::Chado,
        seq::{fasta, reverse_complement, splice, to_chado},
        species::normalize_species,
    },
    error::{ToolError, ToolResult},
    limits::{Limits, MAX_JSON_BYTES},
    output::{Envelope, complete, report_link},
    server::FlyBaseServer,
    tools::resolve::{
        class_of, looks_like_fb_id, normalize_fb_prefix, resolve_ids, resolve_symbol_to_id,
    },
};
use deadpool_postgres::Object;
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_REGION: u64 = 500_000;
const MAX_SEQUENCE_BATCH: usize = 50;
/// Above this length the inline `sequence` field is omitted and only `fasta` is returned.
pub const INLINE_SEQ_MAX: usize = 2_000;
/// Bytes of record payload a gene-kind result may carry; the rest of MAX_JSON_BYTES is envelope headroom.
const RECORDS_BUDGET: usize = MAX_JSON_BYTES - 8 * 1024;

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum SeqKind {
    Gene,
    Transcript,
    Cds,
    Protein,
    FivePrimeUtr,
    ThreePrimeUtr,
    Intron,
    Upstream,
    Downstream,
}

impl SeqKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gene => "gene",
            Self::Transcript => "transcript",
            Self::Cds => "cds",
            Self::Protein => "protein",
            Self::FivePrimeUtr => "five_prime_utr",
            Self::ThreePrimeUtr => "three_prime_utr",
            Self::Intron => "intron",
            Self::Upstream => "upstream",
            Self::Downstream => "downstream",
        }
    }
    fn part_type(self) -> &'static str {
        match self {
            Self::Cds => "CDS",
            Self::FivePrimeUtr => "five_prime_UTR",
            Self::ThreePrimeUtr => "three_prime_UTR",
            Self::Intron => "intron",
            _ => "",
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct Region {
    /// Chromosome arm name as in FlyBase (X, 2L, 2R, 3L, 3R, 4, Y).
    pub chromosome: String,
    /// 1-based inclusive start.
    pub start: u64,
    /// 1-based inclusive end.
    pub end: u64,
    /// 1 or -1 (default 1).
    pub strand: Option<i8>,
}

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SequenceSource {
    SequenceDownloader,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SequenceParams {
    /// Set `sequence_downloader` for native FASTA headers/accessions (id or ids only, up to 8 of one class).
    pub source: Option<SequenceSource>,
    /// FlyBase ID (FBgn, FBtr, FBpp, FBti, FBsf) or unambiguous Dmel gene/insertion symbol, synonym, or CG/CR annotation ID.
    pub id: Option<String>,
    /// Genomic region on a chromosome arm (1-based inclusive, max 500 kb).
    pub region: Option<Region>,
    /// Bulk Dmel FlyBase IDs of one class only (1-50 FBgn/FBtr/FBpp; no symbols; each class returns its direct kind only — FBgn=gene, FBtr=transcript, FBpp=protein; use single `id` for symbols, CDS/protein from FBgn, or padding). With `source=sequence_downloader`: 1-8 exact FBgn/FBtr/FBpp/FBcl/FBsf/FBti/FBtp IDs of one class.
    pub ids: Option<Vec<String>>,
    /// Bulk Dmel genomic regions (1-50, input order).
    pub regions: Option<Vec<Region>>,
    /// Default strand for `regions`: 1 or -1 (default 1).
    pub strand: Option<i8>,
    /// For FBgn: sequence kind (default gene). Direct FBtr accepts transcript only.
    pub kind: Option<SeqKind>,
    /// With FBgn and a transcript-level kind, pick one isoform (FBtr).
    pub transcript_id: Option<String>,
    /// Flank padding bp (max 50000; FBti default 500; required for upstream/downstream).
    pub padding: Option<u32>,
    /// Species code for region requests (default Dmel).
    pub species: Option<String>,
}

enum BulkRequest {
    Ids(Vec<String>),
    Regions(Vec<BulkRegion>),
}

fn invalid_batch(arg: &'static str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidInput {
        tool: TOOL,
        arg,
        message: message.into(),
    }
}

fn batch_count(arg: &'static str, count: usize) -> ToolResult<()> {
    if count == 0 {
        return Err(invalid_batch(arg, "provide at least one item"));
    }
    if count > MAX_SEQUENCE_BATCH {
        return Err(ToolError::LimitExceeded {
            tool: TOOL,
            message: format!("{arg} contains {count} items; max is {MAX_SEQUENCE_BATCH}"),
        });
    }
    Ok(())
}

impl BulkRequest {
    fn parse(mut p: SequenceParams) -> ToolResult<Self> {
        if p.id.is_some() || p.region.is_some() || p.ids.is_some() == p.regions.is_some() {
            return Err(invalid_batch(
                "ids",
                "provide exactly one of id, region, ids, or regions",
            ));
        }
        if p.species
            .as_ref()
            .is_some_and(|species| !species.eq_ignore_ascii_case("Dmel"))
        {
            return Err(invalid_batch("species", "bulk FASTA supports Dmel"));
        }
        if let Some(mut ids) = p.ids.take() {
            batch_count("ids", ids.len())?;
            let prefix = ids[0].get(..4).unwrap_or_default();
            let kind = match prefix {
                "FBgn" => SeqKind::Gene,
                "FBtr" => SeqKind::Transcript,
                "FBpp" => SeqKind::Protein,
                _ => return Err(invalid_batch("ids", "use direct FBgn, FBtr, or FBpp IDs")),
            };
            if ids.iter().any(|id| {
                !id.starts_with(prefix)
                    || id.len() != 11
                    || !id.as_bytes()[4..].iter().all(u8::is_ascii_digit)
            }) {
                return Err(invalid_batch(
                    "ids",
                    "all entries must be FlyBase IDs of the same class",
                ));
            }
            if p.kind.is_some_and(|requested| requested != kind)
                || p.transcript_id.is_some()
                || p.padding.is_some()
                || p.strand.is_some()
            {
                return Err(invalid_batch(
                    "ids",
                    "use the direct sequence kind for the ID class",
                ));
            }
            ids.sort_unstable();
            ids.dedup();
            return Ok(Self::Ids(ids));
        }
        let regions = p.regions.unwrap_or_default();
        batch_count("regions", regions.len())?;
        if p.kind.is_some() || p.transcript_id.is_some() {
            return Err(invalid_batch(
                "regions",
                "kind and transcript_id apply to ID requests",
            ));
        }
        let padding = u64::from(p.padding.unwrap_or_default());
        if padding > 50_000 {
            return Err(invalid_batch("padding", "must be 0 to 50000"));
        }
        let strand = p.strand.unwrap_or(1);
        if strand != 1 && strand != -1 {
            return Err(invalid_batch("strand", "must be 1 or -1"));
        }
        regions
            .into_iter()
            .map(|r| Self::region(r, padding, strand))
            .collect::<ToolResult<Vec<_>>>()
            .map(Self::Regions)
    }

    fn region(r: Region, padding: u64, default_strand: i8) -> ToolResult<BulkRegion> {
        let strand = r.strand.unwrap_or(default_strand);
        if strand != 1 && strand != -1 {
            return Err(invalid_batch("regions.strand", "must be 1 or -1"));
        }
        let chromosome = if r
            .chromosome
            .get(..3)
            .is_some_and(|part| part.eq_ignore_ascii_case("chr"))
        {
            &r.chromosome[3..]
        } else {
            &r.chromosome
        };
        if chromosome.is_empty()
            || chromosome.len() > 128
            || !chromosome
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(invalid_batch(
                "regions.chromosome",
                "use a scaffold or chromosome name",
            ));
        }
        if r.start == 0 || r.end == 0 {
            return Err(invalid_batch("regions", "coordinates must be 1-based"));
        }
        // The Sequence Downloader pads before extraction, including reversed endpoints.
        let start = r.start.saturating_sub(padding).max(1);
        let end = r
            .end
            .checked_add(padding)
            .ok_or_else(|| invalid_batch("regions.end", "padding overflows the coordinate"))?;
        if end >= start && end - start >= MAX_REGION {
            return Err(ToolError::LimitExceeded {
                tool: TOOL,
                message: format!(
                    "padded region {chromosome}:{start}-{end} exceeds {MAX_REGION} bp"
                ),
            });
        }
        Ok(BulkRegion {
            chromosome: chromosome.to_owned(),
            start,
            end,
            strand,
        })
    }
}

async fn run_bulk(
    limits: &Limits,
    work: impl FnOnce() -> ToolResult<FastaBatch> + Send + 'static,
) -> ToolResult<FastaBatch> {
    let permit = limits.heavy(TOOL).await?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|error| {
        tracing::error!(tool = TOOL, %error, "bulk sequence worker failed");
        ToolError::BackendUnavailable {
            tool: TOOL,
            message: "bulk sequence worker failed".into(),
        }
    })?
}

#[tool_router(router = tool_router_sequence, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "get_sequence",
        description = "Return FASTA sequence for a FlyBase ID, symbol, synonym, or CG/CR/GA annotation ID (gene span, transcripts, CDS, protein, UTRs, introns, insertion flanks) or genomic region(s) (max 500 kb/region; up to 50 bulk Dmel regions or direct FBgn/FBtr/FBpp IDs of one class returning their direct kind only — use single `id` for symbols, CDS/protein from FBgn, or padding). For CDS/UTR/intron/protein of one isoform, pass parent FBgn with kind and transcript_id. Use source=sequence_downloader for native FASTA headers/accessions (up to 8 IDs)."
    )]
    pub async fn get_sequence(
        &self,
        Parameters(p): Parameters<SequenceParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "get_sequence";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    if p.source == Some(SequenceSource::SequenceDownloader) {
                        self.sequence_downloader(p).await
                    } else if p.ids.is_some() || p.regions.is_some() {
                        self.bulk_sequence_impl(BulkRequest::parse(p)?).await
                    } else {
                        if p.strand.is_some() {
                            return Err(invalid_batch(
                                "strand",
                                "use regions or set region.strand for a single region",
                            ));
                        }
                        let _permit = self.limits.light(T).await?;
                        self.sequence_impl(p).await
                    }
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn bulk_sequence_impl(&self, request: BulkRequest) -> ToolResult<CallToolResult> {
        let index = self
            .bulk_sequence
            .clone()
            .ok_or_else(|| ToolError::BackendUnavailable {
                tool: TOOL,
                message: "bulk sequence data is not configured".into(),
            })?;
        let batch = run_bulk(&self.limits, move || match request {
            BulkRequest::Ids(ids) => index.ids(ids),
            BulkRequest::Regions(regions) => index.regions(regions),
        })
        .await?;
        Envelope::new(TOOL, &self.release)
            .summary(format!(
                "{} FASTA record(s), {} missing.",
                batch.records, batch.missing
            ))
            .field("species", json!("Dmel"))
            .field("record_count", json!(batch.records))
            .field("missing_count", json!(batch.missing))
            .field("fasta", json!(batch.fasta))
            .finish_with_truncation(|_| Err(too_many_bytes()))
    }

    /// Every query for one call runs on the single connection checked out here (see `Chado`).
    async fn sequence_impl(&self, mut p: SequenceParams) -> ToolResult<CallToolResult> {
        const T: &str = "get_sequence";
        match (p.id.take(), p.region.take()) {
            (None, None) | (Some(_), Some(_)) => Err(ToolError::InvalidInput {
                tool: T,
                arg: "id",
                message: "provide exactly one of id or region".into(),
            }),
            (None, Some(r)) => {
                // normalize_species checks out and returns its own connection before ours is taken.
                let species = match &p.species {
                    Some(s) => normalize_species(&self.chado, T, s).await?,
                    None => "Dmel".to_string(),
                };
                let conn = self.chado.get(T).await?;
                self.region_seq(&conn, T, r, &species, None, false).await
            }
            (Some(raw_id), None) => {
                let norm = normalize_fb_prefix(raw_id.trim()).into_owned();
                let id = if looks_like_fb_id(&norm) {
                    let st = resolve_ids(&self.chado, T, std::slice::from_ref(&norm))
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
                    const SEQ_CLASSES: &[&str] =
                        &["gene", "transcript", "polypeptide", "insertion"];
                    match resolve_symbol_to_id(
                        &self.chado,
                        T,
                        "id",
                        &norm,
                        Some("Dmel"),
                        Some(SEQ_CLASSES),
                        false,
                    )
                    .await?
                    {
                        Some(resolved) => resolved,
                        None => norm,
                    }
                };
                let conn = self.chado.get(T).await?;
                self.id_seq(&conn, T, &id, p).await
            }
        }
    }

    /// Fetch a region. `id` is set when the region was derived from a feature, for the header and links;
    /// `unstranded` marks a feature with strand 0 or NULL, whose forward-strand sequence is reported with strand 0.
    async fn region_seq(
        &self,
        conn: &Object,
        t: &'static str,
        r: Region,
        species: &str,
        id: Option<&str>,
        unstranded: bool,
    ) -> ToolResult<CallToolResult> {
        if r.end < r.start || r.start == 0 {
            return Err(ToolError::InvalidInput {
                tool: t,
                arg: "region",
                message: format!(
                    "end ({}) must be >= start ({}) and start must be >= 1",
                    r.end, r.start
                ),
            });
        }
        let span = r.end - r.start + 1;
        if span > MAX_REGION {
            return Err(ToolError::LimitExceeded {
                tool: t,
                message: match id {
                    Some(id) => format!(
                        "{id} spans {span} bp; max is {MAX_REGION} (use kind transcript/cds or a region)"
                    ),
                    None => format!("region is {span} bp; max is {MAX_REGION} bp"),
                },
            });
        }
        let strand = r.strand.unwrap_or(1);
        if strand != 1 && strand != -1 {
            return Err(ToolError::InvalidInput {
                tool: t,
                arg: "region.strand",
                message: "must be 1 or -1".into(),
            });
        }
        let (fmin, _) = to_chado(r.start, r.end);
        let rows = Chado::query_on(
            conn,
            t,
            "sequence/region",
            &[&species, &r.chromosome, &(fmin as i32), &(span as i32)],
        )
        .await?;
        let row = rows.first().ok_or_else(|| ToolError::NotFound {
            tool: t,
            message: if species.is_empty() {
                format!("no chromosome arm '{}'", r.chromosome)
            } else {
                format!("no chromosome arm '{}' for {species}", r.chromosome)
            },
        })?;
        // seqlen and residues are nullable in chado (a few unsequenced golden_path scaffolds have neither).
        let seqlen: Option<i32> = row.get("seqlen");
        let seq: Option<String> = row.get("seq");
        let mut seq = seq.ok_or_else(|| ToolError::NotFound {
            tool: t,
            message: format!("{} has no stored sequence", r.chromosome),
        })?;
        let known_end = seqlen
            .map(|n| n as u64)
            .unwrap_or(r.start - 1 + seq.len() as u64);
        if r.end > known_end {
            return Err(match id {
                Some(id) => ToolError::InvalidInput {
                    tool: t,
                    arg: "padding",
                    message: format!(
                        "{id} with padding extends to {}, beyond the end of {} ({known_end} bp)",
                        r.end, r.chromosome
                    ),
                },
                None => ToolError::InvalidInput {
                    tool: t,
                    arg: "region.end",
                    message: format!(
                        "{} is beyond the end of {} ({known_end} bp)",
                        r.end, r.chromosome
                    ),
                },
            });
        }
        if strand < 0 {
            seq = reverse_complement(&seq);
        }
        let (strand_label, strand_value) = if unstranded {
            (".", 0)
        } else if strand < 0 {
            ("-", -1)
        } else {
            ("+", 1)
        };
        let coords = format!("{}:{}..{}({strand_label})", r.chromosome, r.start, r.end);
        let header = match id {
            Some(id) => format!("{id} {coords} {species} {}", self.release),
            None => format!("{coords} {species} {}", self.release),
        };
        let mut env = Envelope::new(t, &self.release)
            .summary(format!("{} bp from {coords} ({species}).", seq.len()))
            .field("coordinates", json!(coords))
            .field("strand", json!(strand_value))
            .field("species", json!(species))
            .field("length", json!(seq.len()))
            .field("fasta", json!(fasta(&header, &seq)));
        if seq.len() <= INLINE_SEQ_MAX {
            env = env.field("sequence", json!(seq));
        }
        if let Some(id) = id {
            env = env.field("id", json!(id)).link("report", report_link(id));
        }
        Ok(env.finish())
    }

    async fn id_seq(
        &self,
        conn: &Object,
        t: &'static str,
        id: &str,
        p: SequenceParams,
    ) -> ToolResult<CallToolResult> {
        let class = class_of(id);
        let kind = p.kind.unwrap_or(SeqKind::Gene);
        match class {
            "transcript" if p.kind.is_some_and(|requested| requested != SeqKind::Transcript) => {
                Err(ToolError::InvalidInput {
                    tool: t,
                    arg: "kind",
                    message: "a direct FBtr ID supports kind=transcript only; for CDS, UTRs, introns or protein, use its parent FBgn with kind and transcript_id".into(),
                })
            }
            "transcript" | "polypeptide" => {
                let rows = Chado::query_on(conn, t, "sequence/feature_residues", &[&id]).await?;
                let row = rows.first().ok_or_else(|| ToolError::NotFound {
                    tool: t,
                    message: format!("{id} not found"),
                })?;
                let seq: Option<String> = row.get("residues");
                let seq = seq.ok_or_else(|| ToolError::NotFound {
                    tool: t,
                    message: format!("{id} has no stored sequence"),
                })?;
                let name: Option<String> = row.get("name");
                let species: Option<String> = row.get("species");
                let species = species.unwrap_or_default();
                let header = format!(
                    "{id} {} {species} {}",
                    name.clone().unwrap_or_default(),
                    self.release
                );
                let mut env = Envelope::new(t, &self.release)
                    .summary(format!(
                        "{} residues for {id} ({}).",
                        seq.len(),
                        name.unwrap_or_default()
                    ))
                    .link("report", report_link(id))
                    .field("id", json!(id))
                    .field("species", json!(species))
                    .field("length", json!(seq.len()))
                    .field("fasta", json!(fasta(&header, &seq)));
                if seq.len() <= INLINE_SEQ_MAX {
                    env = env.field("sequence", json!(seq));
                }
                Ok(env.finish())
            }
            "transposable_element" => Err(ToolError::InvalidInput {
                tool: t,
                arg: "id",
                message: "natural transposable elements (FBte) have no sequence in chado; BLAST against the canonical_transposons database instead".into(),
            }),
            "insertion" | "sequence_feature" => {
                self.span_seq(conn, t, id, class, kind, p.padding).await
            }
            "gene" if matches!(kind, SeqKind::Gene | SeqKind::Upstream | SeqKind::Downstream) => {
                self.span_seq(conn, t, id, class, kind, p.padding).await
            }
            "gene" => {
                self.gene_kind_seq(conn, t, id, kind, p.transcript_id.as_deref())
                    .await
            }
            _ => Err(ToolError::InvalidInput {
                tool: t,
                arg: "id",
                message: format!(
                    "{id} ({class}) is not a sequence-bearing ID; use FBgn, FBtr, FBpp, FBti, or FBsf"
                ),
            }),
        }
    }

    async fn span_seq(
        &self,
        conn: &Object,
        t: &'static str,
        id: &str,
        class: &str,
        kind: SeqKind,
        padding: Option<u32>,
    ) -> ToolResult<CallToolResult> {
        let rows = Chado::query_on(conn, t, "sequence/gene_location", &[&id]).await?;
        let row = rows.first().ok_or_else(|| ToolError::NotFound {
            tool: t,
            message: format!("{id} is not located on a chromosome arm"),
        })?;
        // fmin and fmax are nullable; a feature placed on an arm without coordinates has no span.
        let (fmin, fmax) = match (
            row.get::<_, Option<i32>>("fmin"),
            row.get::<_, Option<i32>>("fmax"),
        ) {
            (Some(a), Some(b)) => (a, b),
            _ => {
                return Err(ToolError::NotFound {
                    tool: t,
                    message: format!("{id} has no coordinates on its chromosome arm"),
                });
            }
        };
        // Strand 0 or NULL means unstranded (common for FBsf and FBti): fetch the forward strand.
        let strand_raw = row.get::<_, Option<i16>>("strand");
        let unstranded = !matches!(strand_raw, Some(1) | Some(-1));
        let strand: i8 = if unstranded {
            1
        } else {
            strand_raw.unwrap_or(1) as i8
        };
        if unstranded && matches!(kind, SeqKind::Upstream | SeqKind::Downstream) {
            return Err(ToolError::InvalidInput {
                tool: t,
                arg: "kind",
                message: format!(
                    "{id} is unstranded, so upstream and downstream are undefined; use kind gene with padding"
                ),
            });
        }
        let pad = match (kind, padding) {
            (SeqKind::Upstream | SeqKind::Downstream, None) => {
                return Err(ToolError::InvalidInput {
                    tool: t,
                    arg: "padding",
                    message:
                        "upstream and downstream need padding (flank length in bp, 1 to 50000)"
                            .into(),
                });
            }
            (_, Some(p)) if p == 0 || p > 50_000 => {
                return Err(ToolError::InvalidInput {
                    tool: t,
                    arg: "padding",
                    message: "must be 1 to 50000".into(),
                });
            }
            (_, Some(p)) => p as i32,
            (_, None) if class == "insertion" => 500,
            (_, None) => 0,
        };
        let (s0, e0) = match kind {
            SeqKind::Upstream => {
                if strand > 0 {
                    (fmin - pad, fmin)
                } else {
                    (fmax, fmax + pad)
                }
            }
            SeqKind::Downstream => {
                if strand > 0 {
                    (fmax, fmax + pad)
                } else {
                    (fmin - pad, fmin)
                }
            }
            _ => (fmin - pad, fmax + pad),
        };
        let region = Region {
            chromosome: row.get("chromosome"),
            start: (s0.max(0) + 1) as u64,
            end: e0.max(1) as u64,
            strand: Some(strand),
        };
        let species: Option<String> = row.get("species");
        self.region_seq(
            conn,
            t,
            region,
            &species.unwrap_or_default(),
            Some(id),
            unstranded,
        )
        .await
    }

    async fn gene_kind_seq(
        &self,
        conn: &Object,
        t: &'static str,
        id: &str,
        kind: SeqKind,
        transcript_id: Option<&str>,
    ) -> ToolResult<CallToolResult> {
        let trs = Chado::query_on(conn, t, "sequence/gene_transcripts", &[&id]).await?;
        if trs.is_empty() {
            return Err(ToolError::NotFound {
                tool: t,
                message: format!("{id} has no transcripts"),
            });
        }
        let loc = Chado::query_on(conn, t, "sequence/gene_location", &[&id]).await?;
        let (chromosome, species): (Option<String>, Option<String>) = match loc.first() {
            Some(r) => (Some(r.get("chromosome")), r.get("species")),
            None => (None, None),
        };
        // Gather every isoform's sequence first so the inline decision can look at the combined size.
        let mut seqs: Vec<(String, Option<String>, String)> = Vec::new();
        for tr in trs
            .iter()
            .filter(|r| transcript_id.is_none_or(|want| r.get::<_, String>("uniquename") == want))
        {
            let tid: String = tr.get("uniquename");
            let tname: Option<String> = tr.get("name");
            let seq: Option<String> = match kind {
                SeqKind::Transcript => tr.get("residues"),
                SeqKind::Protein => {
                    let parts =
                        Chado::query_on(conn, t, "sequence/transcript_parts", &[&tid]).await?;
                    parts
                        .iter()
                        .find(|r| r.get::<_, String>("type") == "polypeptide")
                        .and_then(|r| r.get::<_, Option<String>>("residues"))
                }
                SeqKind::Cds | SeqKind::FivePrimeUtr | SeqKind::ThreePrimeUtr | SeqKind::Intron => {
                    let parts =
                        Chado::query_on(conn, t, "sequence/transcript_parts", &[&tid]).await?;
                    let locs: Vec<(i64, i64)> = parts
                        .iter()
                        .filter(|r| r.get::<_, String>("type") == kind.part_type())
                        .filter_map(|r| {
                            Some((
                                i64::from(r.get::<_, Option<i32>>("fmin")?),
                                i64::from(r.get::<_, Option<i32>>("fmax")?),
                            ))
                        })
                        .collect();
                    match (&chromosome, &species, locs.is_empty()) {
                        (Some(chrom), Some(sp), false) => {
                            let gmin = locs.iter().map(|l| l.0).min().unwrap_or(0);
                            let gmax = locs.iter().map(|l| l.1).max().unwrap_or(0);
                            if (gmax - gmin) as u64 > MAX_REGION {
                                return Err(ToolError::LimitExceeded {
                                    tool: t,
                                    message: format!(
                                        "{tid} {} parts span {} bp of genome; max is {MAX_REGION}",
                                        kind.as_str(),
                                        gmax - gmin
                                    ),
                                });
                            }
                            let strand = tr.get::<_, Option<i16>>("strand").unwrap_or(1) as i8;
                            let g = Chado::query_on(
                                conn,
                                t,
                                "sequence/region",
                                &[sp, chrom, &(gmin as i32), &((gmax - gmin) as i32)],
                            )
                            .await?;
                            let genomic: String =
                                g.first().map(|r| r.get("seq")).unwrap_or_default();
                            Some(splice(&locs, &genomic, gmin, strand))
                        }
                        _ => None,
                    }
                }
                SeqKind::Gene | SeqKind::Upstream | SeqKind::Downstream => None,
            };
            if let Some(seq) = seq {
                seqs.push((tid, tname, seq));
            }
        }
        if seqs.is_empty() {
            return Err(ToolError::NotFound {
                tool: t,
                message: format!("no {} sequence available for {id}", kind.as_str()),
            });
        }
        // Inline `sequence` only while the isoforms together stay small; FASTA is always present.
        let combined: usize = seqs.iter().map(|x| x.2.len()).sum();
        let inline = combined <= INLINE_SEQ_MAX;
        let mut records: Vec<Value> = Vec::new();
        let mut used = 0usize;
        for (tid, tname, seq) in &seqs {
            let header = format!(
                "{tid} {} {id} {} {}",
                tname.clone().unwrap_or_default(),
                kind.as_str(),
                self.release
            );
            let fa = fasta(&header, seq);
            // Serialized cost: FASTA with each newline escaped to two bytes, the inline copy, and the record's keys.
            let cost =
                fa.len() + fa.matches('\n').count() + if inline { seq.len() } else { 0 } + 256;
            used += cost;
            if used > RECORDS_BUDGET {
                let ids: Vec<&str> = seqs.iter().map(|x| x.0.as_str()).collect();
                return Err(ToolError::LimitExceeded {
                    tool: t,
                    message: format!(
                        "{} isoforms exceed the response size; pass transcript_id to select one isoform ({})",
                        seqs.len(),
                        ids.join(", ")
                    ),
                });
            }
            let mut rec = json!({"transcript_id": tid, "name": tname, "kind": kind.as_str(), "length": seq.len(), "fasta": fa});
            if inline {
                rec["sequence"] = json!(seq);
            }
            records.push(rec);
        }
        Ok(Envelope::new(t, &self.release)
            .summary(format!(
                "{} {} record(s) for {id}.",
                records.len(),
                kind.as_str()
            ))
            .link("report", report_link(id))
            .field("id", json!(id))
            .field("records", json!(records))
            .finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_bulk_request_holds_permit_until_worker_finishes() {
        let limits = Limits::new();
        let available = limits.available().1;
        let (entered, running) = tokio::sync::oneshot::channel();
        let (finish, wait) = std::sync::mpsc::channel();
        let worker_limits = limits.clone();
        let request = tokio::spawn(async move {
            run_bulk(&worker_limits, move || {
                entered.send(()).unwrap();
                let _ = wait.recv();
                Ok(FastaBatch::default())
            })
            .await
        });
        running.await.unwrap();
        request.abort();
        assert!(request.await.err().unwrap().is_cancelled());
        assert_eq!(limits.available().1, available - 1);
        let mut held = Vec::new();
        for _ in 1..available {
            held.push(limits.heavy(TOOL).await.unwrap());
        }
        finish.send(()).unwrap();
        held.push(limits.heavy(TOOL).await.unwrap());
        assert_eq!(limits.available().1, 0);
    }
}
