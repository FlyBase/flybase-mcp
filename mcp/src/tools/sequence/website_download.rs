use super::{SequenceParams, TOOL, invalid_batch};
use crate::{
    backends::website::{self, unavailable},
    error::{ToolError, ToolResult},
    limits::MAX_JSON_BYTES,
    output::Envelope,
    server::FlyBaseServer,
    tools::hitlist::published_ids,
};
use reqwest::{Response, StatusCode, header::CONTENT_TYPE};
use rmcp::model::CallToolResult;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, btree_map::Entry},
    time::Duration,
};

const MAX_IDS: usize = 8;
const MAX_WEBSITE_BODY: usize = 2 * 1024 * 1024;
const CATALOG_RELEASE: &str = "FB2026_04";

#[derive(Deserialize)]
struct Download {
    resultset: DownloadResult,
}

#[derive(Deserialize)]
struct DownloadResult {
    api_version: String,
    data_provider: String,
    data_version: String,
    query_url: String,
    not_found: Vec<String>,
    num_fetched: usize,
    result: Vec<NativeSequence>,
}

#[derive(Deserialize, PartialEq, Eq)]
struct NativeSequence {
    id: String,
    description: String,
    sequence: String,
}

#[derive(Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Availability {
    Available,
    RecordAbsent,
    SequenceUnavailable,
}

#[derive(Serialize)]
struct Downloaded {
    id: String,
    status: Availability,
    accessions: Vec<String>,
    missing_accessions: Vec<String>,
}

fn bad_response() -> ToolError {
    unavailable(
        TOOL,
        "FlyBase returned an unexpected Sequence Downloader response",
    )
}

fn too_large() -> ToolError {
    ToolError::LimitExceeded {
        tool: TOOL,
        message: "the published FASTA exceeds the response size; select fewer records".into(),
    }
}

fn class(id: &str) -> Option<&str> {
    let (prefix, number) = (id.get(..4)?, id.get(4..)?);
    let width = match prefix {
        "FBgn" | "FBtr" | "FBpp" | "FBcl" | "FBti" | "FBtp" => 7,
        "FBsf" => 10,
        _ => return None,
    };
    (number.len() == width && number.bytes().all(|b| b.is_ascii_digit())).then_some(prefix)
}

fn selected_ids(p: SequenceParams) -> ToolResult<Vec<String>> {
    if p.region.is_some()
        || p.regions.is_some()
        || p.strand.is_some()
        || p.kind.is_some()
        || p.transcript_id.is_some()
        || p.padding.is_some()
        || p.species.is_some()
    {
        return Err(invalid_batch(
            "source",
            "use sequence_downloader with exactly one of id or ids",
        ));
    }
    let ids = match (p.id, p.ids) {
        (Some(id), None) => vec![id],
        (None, Some(ids)) => ids,
        _ => return Err(invalid_batch("ids", "provide either id or ids")),
    };
    if !(1..=MAX_IDS).contains(&ids.len()) {
        return Err(invalid_batch("ids", "submit 1 to 8 IDs, including repeats"));
    }
    let Some(prefix) = class(&ids[0]) else {
        return Err(invalid_batch(
            "ids",
            "use exact FBgn, FBtr, FBpp, FBcl, FBsf, FBti, or FBtp IDs",
        ));
    };
    if ids.iter().any(|id| class(id) != Some(prefix)) {
        return Err(invalid_batch(
            "ids",
            "submit exact FlyBase IDs of one sequence class",
        ));
    }
    Ok(ids)
}

fn valid_accession(id: &str) -> bool {
    (1..=256).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic() && b != b'>')
}

fn parse_download(
    body: &str,
    release: &str,
    url: &str,
) -> ToolResult<(Vec<NativeSequence>, Vec<String>)> {
    let parsed = serde_json::from_str::<Download>(body)
        .map_err(|_| bad_response())?
        .resultset;
    if parsed.api_version != "1.0"
        || parsed.data_provider != "FlyBase"
        || parsed.data_version != release
    {
        return Err(unavailable(
            TOOL,
            "could not verify the FlyBase Sequence Downloader release",
        ));
    }
    if parsed.query_url != url
        || parsed.num_fetched != parsed.result.len()
        || parsed.not_found.iter().any(|id| !valid_accession(id))
        || parsed.result.iter().any(|entry| {
            !valid_accession(&entry.id)
                || entry
                    .description
                    .chars()
                    .any(|ch| ch.is_control() && ch != '\t')
                || entry.sequence.is_empty()
                || !entry
                    .sequence
                    .bytes()
                    .all(|b| b.is_ascii_alphabetic() || b == b'*' || b == b'-')
        })
    {
        return Err(bad_response());
    }
    Ok((parsed.result, parsed.not_found))
}

fn has_media(response: &Response, expected: &str) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media| media.trim().eq_ignore_ascii_case(expected))
}

fn download_url(id: &str) -> String {
    format!("https://flybase.org/api/sequence/id/{id}?format=json")
}

async fn download(release: &str, id: &str) -> ToolResult<(Vec<NativeSequence>, Vec<String>)> {
    // Only IDs accepted by class() reach this fixed first-party path.
    let url = download_url(id);
    let response = website::client(TOOL)?
        .get(&url)
        .send()
        .await
        .map_err(|_| unavailable(TOOL, "could not reach the FlyBase Sequence Downloader"))?;
    if response.status() == StatusCode::NOT_FOUND && has_media(&response, "text/html") {
        let page =
            website::body_with_status(TOOL, response, MAX_WEBSITE_BODY, StatusCode::NOT_FOUND)
                .await?;
        website::check_release(TOOL, &page, release)?;
        if !page.contains("<h2>FlyBase Page Not Found!</h2>") {
            return Err(bad_response());
        }
        return Ok((vec![], vec![]));
    }
    if !has_media(&response, "application/json") {
        return Err(bad_response());
    }
    let body = website::body(TOOL, response, MAX_WEBSITE_BODY).await?;
    parse_download(&body, release, &url)
}

fn append_fasta(record: NativeSequence, fasta: &mut String) {
    fasta.push('>');
    fasta.push_str(&record.id);
    fasta.push(' ');
    fasta.push_str(&record.description);
    fasta.push('\n');
    // Native bulk ID downloads wrap residues at exactly 60 ASCII characters.
    for start in (0..record.sequence.len()).step_by(60) {
        let end = (start + 60).min(record.sequence.len());
        fasta.push_str(&record.sequence[start..end]);
        fasta.push('\n');
    }
}

impl FlyBaseServer {
    pub(super) async fn sequence_downloader(
        &self,
        p: SequenceParams,
    ) -> ToolResult<CallToolResult> {
        let ids = selected_ids(p)?;
        if self.release != CATALOG_RELEASE {
            return Err(unavailable(
                TOOL,
                "Sequence Downloader selection classes are unavailable for this release",
            ));
        }
        let _permit = self.limits.website(TOOL).await?;
        tokio::time::timeout(
            Duration::from_secs(45),
            download_selection(
                &self.release,
                ids,
                async |release, ids| published_ids(TOOL, release, ids).await,
                download,
            ),
        )
        .await
        .map_err(|_| {
            unavailable(
                TOOL,
                "Sequence Downloader selection timed out; select fewer records",
            )
        })?
    }
}

async fn download_selection(
    release: &str,
    ids: Vec<String>,
    lookup: impl AsyncFn(&str, &[String]) -> ToolResult<HashSet<String>>,
    fetch: impl AsyncFn(&str, &str) -> ToolResult<(Vec<NativeSequence>, Vec<String>)>,
) -> ToolResult<CallToolResult> {
    let unique: Vec<_> = ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let published = lookup(release, &unique).await?;
    let mut status_by_id = BTreeMap::new();
    let mut records = BTreeMap::new();
    let mut fasta_bytes = 0;
    for id in unique {
        if !published.contains(&id) {
            status_by_id.insert(
                id.clone(),
                Downloaded {
                    id,
                    status: Availability::RecordAbsent,
                    accessions: vec![],
                    missing_accessions: vec![],
                },
            );
            continue;
        }
        let (sequences, missing_accessions) = fetch(release, &id).await?;
        let status = if sequences.is_empty() {
            Availability::SequenceUnavailable
        } else {
            Availability::Available
        };
        let accessions = sequences.iter().map(|entry| entry.id.clone()).collect();
        for record in sequences {
            match records.entry(record.id.clone()) {
                Entry::Occupied(previous) if previous.get() != &record => {
                    return Err(bad_response());
                }
                Entry::Occupied(_) => {}
                Entry::Vacant(slot) => {
                    fasta_bytes += record.id.len()
                        + record.description.len()
                        + 3
                        + record.sequence.len()
                        + record.sequence.len().div_ceil(60);
                    if fasta_bytes > MAX_JSON_BYTES {
                        return Err(too_large());
                    }
                    slot.insert(record);
                }
            }
        }
        status_by_id.insert(
            id.clone(),
            Downloaded {
                id,
                status,
                accessions,
                missing_accessions,
            },
        );
    }
    let response_records: Vec<_> = ids.iter().map(|id| &status_by_id[id]).collect();
    let missing = response_records
        .iter()
        .filter(|row| row.status != Availability::Available)
        .count();
    let mut fasta = String::with_capacity(fasta_bytes);
    let record_count = records.len();
    for (_, record) in records {
        append_fasta(record, &mut fasta);
    }
    Envelope::new(TOOL, release)
        .summary(format!(
            "{record_count} published FASTA record(s), {missing} selected ID(s) without a sequence."
        ))
        .link(
            "sequence_downloader",
            "https://flybase.org/download/sequence".into(),
        )
        .field("source", json!("sequence_downloader"))
        .field("record_count", json!(record_count))
        .field("missing_count", json!(missing))
        .field("records", json!(response_records))
        .field("fasta", json!(fasta))
        .finish_with_truncation(|_| Err(too_large()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_ids_keep_native_classes_and_bounds() {
        let parse = |value| selected_ids(serde_json::from_value(value).unwrap());
        assert_eq!(
            parse(json!({"ids":["FBcl0741407","FBcl0383108","FBcl0741407"]})).unwrap(),
            ["FBcl0741407", "FBcl0383108", "FBcl0741407"]
        );
        assert_eq!(
            parse(json!({"id":"FBsf0000592497"})).unwrap(),
            ["FBsf0000592497"]
        );
        assert_eq!(
            parse(json!({"ids":["FBti0061710","FBti0067132"]})).unwrap(),
            ["FBti0061710", "FBti0067132"]
        );
        for invalid in [
            json!({"id":"FBti61710"}),
            json!({"ids":["FBti0061710","FBtp0018839"]}),
            json!({"id":"FBsf0000592"}),
            json!({"ids":["FBgn0000490", "FBcl0741407"]}),
            json!({"id":"FBcl0741407", "padding":0}),
            json!({"ids":vec!["FBgn0000490";9]}),
        ] {
            assert!(parse(invalid).is_err());
        }
    }

    #[tokio::test]
    async fn insertion_accessions_follow_availability_and_keep_input_attribution() {
        let positive = "FBti0061710";
        let unavailable = "FBti0067132";
        let absent = "FBti9999999";
        let ids = selected_ids(
            serde_json::from_value(json!({
                "source":"sequence_downloader","ids":[unavailable, positive, absent, positive]
            }))
            .unwrap(),
        )
        .unwrap();
        let result = download_selection(CATALOG_RELEASE, ids,
            async |_, requested| {
                assert_eq!(requested, [positive, unavailable, absent]);
                Ok(HashSet::from([positive.to_string(), unavailable.to_string()]))
            },
            async |release, id| {
                let url = download_url(id);
                let (hits, missing) = match id {
                    "FBti0061710" => (vec![json!({"id":positive,"description":"insertion fixture","sequence":"NNN"})], vec![]),
                    "FBti0067132" => (vec![], vec![unavailable]),
                    _ => panic!("queried an absent insertion"),
                };
                let body = json!({"resultset":{"api_version":"1.0","data_provider":"FlyBase",
                    "data_version":release,"query_url":url,"num_fetched":hits.len(),"result":hits,"not_found":missing}});
                parse_download(&body.to_string(),release,&url)
            }
        ).await.unwrap();
        let result = crate::output::result_json(&result).unwrap();
        let available = json!({"id":positive,"status":"available","accessions":[positive],"missing_accessions":[]});
        assert_eq!(
            result["records"],
            json!([
                {"id":unavailable,"status":"sequence_unavailable","accessions":[],"missing_accessions":[unavailable]},
                available,
                {"id":absent,"status":"record_absent","accessions":[],"missing_accessions":[]},
                available
            ])
        );
        assert_eq!(result["fasta"], ">FBti0061710 insertion fixture\nNNN\n");
        assert_eq!(result["record_count"], 1);
        assert_eq!(result["missing_count"], 2);
    }

    #[test]
    fn fidelity_checks_and_native_fasta_wrapping() {
        let url = download_url("FBsf0000592497");
        let mut payload = json!({"resultset":{
            "api_version":"1.0", "data_provider":"FlyBase", "data_version":CATALOG_RELEASE,
            "query_url":url,"num_fetched":1, "not_found":[], "result":[{
                "id":"FBSF0000592497", "description":"β reporter; on 2L",
                "sequence":format!("{}C", "A".repeat(60)),
            }]
        }});
        let (mut rows, missing) =
            parse_download(&payload.to_string(), CATALOG_RELEASE, &url).unwrap();
        assert!(missing.is_empty());
        let mut fasta = String::new();
        append_fasta(rows.pop().unwrap(), &mut fasta);
        assert_eq!(
            fasta,
            format!(">FBSF0000592497 β reporter; on 2L\n{}\nC\n", "A".repeat(60))
        );
        assert!(parse_download(&payload.to_string(), "FB9999_01", &url).is_err());
        assert!(
            parse_download(
                &payload.to_string(),
                CATALOG_RELEASE,
                &download_url("FBsf0000592498")
            )
            .is_err()
        );
        payload["resultset"]["result"][0]["description"] = json!("bad\n>header");
        assert!(parse_download(&payload.to_string(), CATALOG_RELEASE, &url).is_err());
        payload["resultset"]["result"] = json!([]);
        payload["resultset"]["num_fetched"] = json!(0);
        payload["resultset"]["not_found"] = json!(["FBtp0000001"]);
        let (rows, missing) = parse_download(&payload.to_string(), CATALOG_RELEASE, &url).unwrap();
        assert!(rows.is_empty());
        assert_eq!(missing, ["FBtp0000001"]);
    }
}
