//! Read the same release-specific File export as the website's Batch Download picker.
use super::{BatchParams, Format, MAX_DOWNLOAD_IDS, TOOL};
use crate::{
    error::{ToolError, ToolResult},
    limits::MAX_JSON_BYTES,
    output::Envelope,
    server::FlyBaseServer,
};
use rmcp::model::CallToolResult;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock},
    time::Duration,
};

const SOURCE: &str = "https://flybase.org/cgi-bin/fbidbatch.pl";
const RELEASE: &str = "FB2026_03";
const UPSTREAM_BYTES: usize = 8 * 1024 * 1024;
const FRAGMENT_BYTES: usize = 32 * 1024;
const MAX_ROWS: usize = 100;
// A JSON control character can expand to six bytes. Leave room for metadata.
const _: () = assert!(6 * FRAGMENT_BYTES + 4096 <= MAX_JSON_BYTES);

#[derive(Serialize)]
struct Field {
    name: &'static str,
    label: &'static str,
    group: &'static str,
}

static CATALOG: LazyLock<BTreeMap<&str, Vec<Field>>> = LazyLock::new(|| {
    let mut classes: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for line in include_str!("../../../data/website_batch_fields.tsv")
        .lines()
        .skip(1)
    {
        let mut columns = line.split('\t');
        let class = columns.next().expect("report class");
        classes.entry(class).or_default().push(Field {
            name: columns.next().expect("field name"),
            group: columns.next().expect("field group"),
            label: columns.next().expect("field label"),
        });
    }
    classes
});

static HTTP: LazyLock<Result<reqwest::Client, reqwest::Error>> = LazyLock::new(|| {
    reqwest::Client::builder()
        .user_agent("FlyBase-MCP/website-fields")
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::none())
        .build()
});

// A fragment cursor reads one website cell. Keep its release-checked value
// briefly so walking a long cell doesn't download the entire export each time.
type CellCache = moka::future::Cache<(String, String, String), Option<Arc<str>>>;
static CELLS: LazyLock<CellCache> = LazyLock::new(|| {
    CellCache::builder()
        .max_capacity(16 * 1024 * 1024)
        .weigher(|_key, value: &Option<Arc<str>>| {
            256 + value.as_ref().map_or(0, |v| v.len() as u32)
        })
        .time_to_idle(Duration::from_secs(120))
        .build()
});

fn invalid(arg: &'static str, message: &str) -> ToolError {
    ToolError::InvalidInput {
        tool: TOOL,
        arg,
        message: message.into(),
    }
}
fn unavailable(message: &str) -> ToolError {
    ToolError::BackendUnavailable {
        tool: TOOL,
        message: message.into(),
    }
}
fn limit_error(message: &str) -> ToolError {
    ToolError::LimitExceeded {
        tool: TOOL,
        message: message.into(),
    }
}
// The website sends molecular constructs and molecular segments to its construct picker.
fn picker_class(prefix: &str) -> &str {
    match prefix {
        "FBmc" | "FBms" => "FBtp",
        _ => prefix,
    }
}

fn accepted_id_prefixes(class: &str) -> Vec<&str> {
    if class == "FBtp" {
        vec!["FBtp", "FBmc", "FBms"]
    } else {
        vec![class]
    }
}

fn contract(class: &str) -> ToolResult<&'static [Field]> {
    CATALOG.get(class).map(Vec::as_slice).ok_or_else(|| {
        invalid(
            "record_class",
            "unknown website report class; use list_options=true",
        )
    })
}

pub(super) fn options(release: &str, class: Option<&str>) -> ToolResult<CallToolResult> {
    let base = Envelope::new(TOOL, release)
        .field("mode", json!("website_fields"))
        .field("catalog_release", json!(RELEASE))
        .field("available", json!(release == RELEASE));
    let response = match class.map(picker_class) {
        None => {
            let classes: Vec<_> = CATALOG
                .iter()
                .map(|(class, fields)| json!({"record_class":class, "field_count":fields.len(), "accepted_id_prefixes":accepted_id_prefixes(class)}))
                .collect();
            base.field("record_classes", json!(classes))
                .summary("Website Batch Download classes. Add record_class to list its fields.")
        }
        Some(class) => base
            .field("record_class", json!(class))
            .field("fields", json!(contract(class)?))
            .field("accepted_id_prefixes", json!(accepted_id_prefixes(class)))
            .summary("Choose fields by name and submit exact FlyBase IDs of this class."),
    };
    Ok(response.finish())
}

fn valid_id(id: &str, class: &str) -> bool {
    id.split_at_checked(4).is_some_and(|(prefix, n)| {
        picker_class(prefix) == class
            && (n.len() == 7 || (class == "FBsf" && n.len() == 10))
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}

// The website sorts the columns. Always include the current ID so a blank
// cell on a resolved report is distinguishable from an unresolved input.
async fn export(class: &str, ids: &[String], fields: &[String]) -> ToolResult<String> {
    let mut keys: BTreeSet<&str> = fields.iter().map(String::as_str).collect();
    keys.insert("FBID_KEY");
    let idlist = ids.join(" ");
    let fields = keys.into_iter().collect::<Vec<_>>().join(" ");
    let db = class.to_ascii_lowercase();
    let params = [
        ("idlist", idlist.as_str()),
        ("fields", &fields),
        ("dbname", &db),
        ("output", "File"),
        ("sel", "fields"),
        ("datasource", "reportingDB"),
        ("headers", "1"),
    ];
    let http = HTTP
        .as_ref()
        .map_err(|_| unavailable("could not initialize website export client"))?;
    metrics::counter!("flybase_mcp_website_exports_total").increment(1);
    let mut res = http
        .post(SOURCE)
        .form(&params)
        .send()
        .await
        .map_err(|_| unavailable("website export request failed; try again shortly"))?;
    if res.status() != reqwest::StatusCode::OK
        || res
            .headers()
            .get("content-disposition")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            != Some("attachment")
    {
        return Err(unavailable(
            "the website did not return a Batch Download attachment",
        ));
    }
    let large = || {
        limit_error("website export exceeds the upstream size limit; request fewer rows or fields")
    };
    if res
        .content_length()
        .is_some_and(|n| n > UPSTREAM_BYTES as u64)
    {
        return Err(large());
    }
    let mut body = Vec::new();
    while let Some(piece) = res
        .chunk()
        .await
        .map_err(|_| unavailable("website export transfer interrupted"))?
    {
        if piece.len() > UPSTREAM_BYTES - body.len() {
            return Err(large());
        }
        body.extend_from_slice(&piece);
    }
    String::from_utf8(body).map_err(|_| unavailable("website export was not UTF-8"))
}

struct Row<'a> {
    input: &'a str,
    id: Option<&'a str>,
    cells: Vec<&'a str>,
}

fn parse<'a>(
    body: &'a str,
    ids: &[String],
    fields: &[String],
    release: &str,
) -> ToolResult<Vec<Row<'a>>> {
    let bad = || unavailable("unexpected website export columns, rows or footer");
    // Split only the header and expected number of data rows. Validate the
    // release marker in the footer, never in text supplied by a report cell.
    let mut lines = body.splitn(ids.len() + 2, '\n');
    let mut header = lines
        .next()
        .ok_or_else(bad)?
        .trim_end_matches('\r')
        .split('\t');
    if header.next() != Some("#SUBMITTED ID") {
        return Err(bad());
    }
    let names: Vec<_> = header.collect();
    let columns: BTreeMap<_, _> = names.iter().enumerate().map(|(i, &s)| (s, i)).collect();
    let expected: BTreeSet<_> = fields
        .iter()
        .map(String::as_str)
        .chain(["FBID_KEY"])
        .collect();
    if names.len() != expected.len() || !columns.keys().copied().eq(expected) {
        return Err(bad());
    }
    let order: Vec<_> = fields.iter().map(|k| columns[k.as_str()]).collect();
    let mut result = Vec::with_capacity(ids.len());
    for requested in ids {
        let (input, values) = lines
            .next()
            .and_then(|l| l.trim_end_matches('\r').split_once('\t'))
            .ok_or_else(bad)?;
        if input != requested {
            return Err(bad());
        }
        let (id, cells) = if values.is_empty() {
            (None, vec![""; fields.len()])
        } else {
            let row: Vec<_> = values.split('\t').collect();
            if row.len() != names.len() || row[columns["FBID_KEY"]] != input {
                return Err(bad());
            }
            (Some(input), order.iter().map(|&i| row[i]).collect())
        };
        result.push(Row { input, id, cells });
    }
    let footer = lines.next().ok_or_else(bad)?;
    if !footer.trim_start().starts_with('<') {
        return Err(bad());
    }
    let version = footer
        .split_once("<strong id=\"release\">version ")
        .and_then(|(_, s)| s.split_once(','))
        .map(|(version, _)| version);
    if version != Some(release) {
        return Err(unavailable(
            "website export release does not match the MCP release",
        ));
    }
    Ok(result)
}

fn cell(raw: &str) -> Option<&str> {
    (!matches!(raw, "" | "-")).then_some(raw)
}

fn fragment(
    base: Envelope,
    input: &str,
    field: &str,
    raw: Option<&str>,
    start: usize,
) -> ToolResult<CallToolResult> {
    let value = raw.and_then(cell);
    let text = value.unwrap_or("");
    if start > text.len() || !text.is_char_boundary(start) {
        return Err(invalid(
            "value_offset",
            "use a UTF-8 byte boundary within the value",
        ));
    }
    let mut end = (start + FRAGMENT_BYTES).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Ok(base
        .field("input", json!(input))
        .field("id", json!(raw.map(|_| input)))
        .field(
            "status",
            json!(if raw.is_some() {
                "resolved"
            } else {
                "unresolved"
            }),
        )
        .field("field", json!(field))
        .field("value_offset", json!(start))
        .field("value_bytes", json!(text.len()))
        .field("value_fragment", json!(value.map(|v| &v[start..end])))
        .field(
            "next_value_offset",
            json!((end < text.len()).then_some(end)),
        )
        .summary("Website cell text; concatenate fragments and continue at next_value_offset.")
        .finish())
}

fn page(
    base: Envelope,
    rows: &[Row<'_>],
    p: &BatchParams,
    offset: usize,
) -> ToolResult<CallToolResult> {
    let mut objects = Vec::new();
    let mut tsv = String::new();
    let format = p.format.unwrap_or_default();
    if format == Format::Tsv {
        tsv = format!("#SUBMITTED ID\t{}\n", p.fields.join("\t"));
    }
    // Reserve space for the bounded envelope and field names. Count escaped JSON
    // bytes, including TSV escapes, so dropping a row never skips its input.
    let mut bytes = 4096 + p.fields.iter().map(|k| 2 * k.len() + 8).sum::<usize>();
    let mut count = 0;
    let mut missing = 0;
    for row in rows {
        match format {
            Format::Json => {
                let vals: BTreeMap<_, _> = p
                    .fields
                    .iter()
                    .zip(row.cells.iter().map(|x| cell(x)))
                    .collect();
                let obj = json!({"input":row.input,"id":row.id,"status":if row.id.is_some() {"resolved"} else {"unresolved"},"values":vals});
                bytes += obj.to_string().len() + 1;
                if bytes > MAX_JSON_BYTES {
                    break;
                }
                objects.push(obj);
            }
            Format::Tsv => {
                let line = format!("{}\t{}\n", row.input, row.cells.join("\t"));
                bytes += json!(line).to_string().len();
                if bytes > MAX_JSON_BYTES {
                    break;
                }
                tsv.push_str(&line);
            }
        }
        count += 1;
        missing += usize::from(row.id.is_none());
    }
    if count == 0 {
        return Err(limit_error(
            "one website row exceeds the MCP response size; select fewer fields, or read one field with value_offset=0",
        ));
    }
    let next = offset + count;
    let output = match format {
        Format::Json => base.field("rows", Value::Array(objects)),
        Format::Tsv => base.field("tsv", Value::String(tsv)),
    };
    Ok(output
        .field("field_names", json!(p.fields))
        .field("format", json!(format))
        .field("total", json!(p.ids.len()))
        .field("row_count", json!(count))
        .field("unresolved_count", json!(missing))
        .field("offset", json!(offset))
        .field("next_offset", json!((next < p.ids.len()).then_some(next)))
        .summary("Website report columns in requested field and input order.")
        .finish())
}

impl FlyBaseServer {
    pub(super) async fn website_fields(&self, p: BatchParams) -> ToolResult<CallToolResult> {
        let class = p.record_class.as_deref().map(picker_class).ok_or_else(|| {
            invalid(
                "record_class",
                "specify the FlyBase class of the submitted IDs",
            )
        })?;
        let defs = contract(class)?;
        if self.release != RELEASE {
            return Err(unavailable("no website field catalog for this MCP release"));
        }
        if p.link_offset.is_some() || p.target_classes.is_some() {
            return Err(invalid(
                "mode",
                "link_offset and target_classes belong to record_cross_references",
            ));
        }
        if p.ids.is_empty()
            || p.ids.len() > MAX_DOWNLOAD_IDS
            || !p.ids.iter().all(|id| valid_id(id, class))
        {
            return Err(invalid(
                "ids",
                "supply 1 to 50,000 exact FlyBase IDs of the selected record_class",
            ));
        }
        if p.fields.is_empty()
            || p.fields.len() > defs.len()
            || !p.fields.iter().all(|s| defs.iter().any(|f| f.name == s))
        {
            return Err(invalid(
                "fields",
                "choose website field names from list_options for this record class",
            ));
        }
        if p.fields.iter().collect::<BTreeSet<_>>().len() != p.fields.len() {
            return Err(invalid("fields", "select each field once"));
        }
        let offset = p.offset.unwrap_or(0);
        if offset >= p.ids.len() {
            return Err(invalid("offset", "must identify an input row"));
        }
        let limit = p.limit.unwrap_or(25);
        if !(1..=MAX_ROWS).contains(&limit) {
            return Err(invalid("limit", "must be between 1 and 100"));
        }
        if p.value_offset.is_some()
            && (p.ids.len() != 1 || p.fields.len() != 1 || p.format == Some(Format::Tsv))
        {
            return Err(invalid(
                "value_offset",
                "cell fragments require one ID, one field and JSON format",
            ));
        }
        let end = (offset + limit.min(1000 / p.fields.len())).min(p.ids.len());
        let ids = &p.ids[offset..end];
        let base = Envelope::new(TOOL, &self.release)
            .field("mode", json!("website_fields"))
            .field("record_class", json!(class))
            .link("source", SOURCE.to_owned());
        if let Some(start) = p.value_offset {
            let input = &ids[0];
            let field = &p.fields[0];
            let key = (self.release.clone(), input.clone(), field.clone());
            let raw = CELLS
                .try_get_with(key, async {
                    let _permit = self.limits.website(TOOL).await?;
                    let body = export(class, ids, &p.fields).await?;
                    let rows = parse(&body, ids, &p.fields, &self.release)?;
                    Ok::<_, ToolError>(rows[0].id.map(|_| Arc::<str>::from(rows[0].cells[0])))
                })
                .await
                .map_err(|error| (*error).clone())?;
            return fragment(base, input, field, raw.as_deref(), start);
        }
        let _permit = self.limits.website(TOOL).await?;
        let body = export(class, ids, &p.fields).await?;
        let rows = parse(&body, ids, &p.fields, &self.release)?;
        page(base, &rows, &p, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_unique_selectors_and_an_id_per_class() {
        assert_eq!(CATALOG.len(), 15);
        assert_eq!(CATALOG.values().map(Vec::len).sum::<usize>(), 540);
        for (class, fields) in CATALOG.iter() {
            assert!(class.starts_with("FB"));
            let names: BTreeSet<_> = fields.iter().map(|f| f.name).collect();
            assert_eq!(names.len(), fields.len());
            assert!(names.contains("FBID_KEY"));
            assert!(fields.iter().all(|f| {
                !f.label.is_empty()
                    && f.name
                        .bytes()
                        .all(|b| b == b'_' || b.is_ascii_uppercase() || b.is_ascii_digit())
            }));
        }
        assert!(valid_id("FBsf0000439629", "FBsf"));
        assert!(!valid_id("FBsf0000439629", "FBgn"));
        for id in ["FBtp0010841", "FBmc0002975", "FBms0000001"] {
            assert!(valid_id(id, "FBtp"));
            assert!(!valid_id(id, "FBgn"));
        }
        assert!(!valid_id("FBmc0002975000", "FBtp"));
        assert!(!valid_id("FBgn0000001", "FBtp"));
        assert!(!valid_id("FB", "FBtp"));
        assert!(!valid_id("FBaé0000001", "FBtp"));
        for class in ["FBtp", "FBmc", "FBms"] {
            let result = options(RELEASE, Some(class)).unwrap();
            let payload = crate::output::result_json(&result).unwrap();
            assert_eq!(payload["record_class"], "FBtp");
            assert_eq!(
                payload["accepted_id_prefixes"],
                json!(["FBtp", "FBmc", "FBms"])
            );
            assert_eq!(payload["fields"].as_array().unwrap().len(), 34);
        }
    }

    #[test]
    fn options_list_only_canonical_classes_and_their_accepted_prefixes() {
        let root = crate::output::result_json(&options(RELEASE, None).unwrap()).unwrap();
        let classes = root["record_classes"].as_array().unwrap();
        assert_eq!(classes.len(), CATALOG.len());
        for class in CATALOG.keys() {
            let row = classes
                .iter()
                .find(|r| r["record_class"] == **class)
                .unwrap();
            let expected = if *class == "FBtp" {
                json!(["FBtp", "FBmc", "FBms"])
            } else {
                json!([class])
            };
            assert_eq!(row["accepted_id_prefixes"], expected);
            let options =
                crate::output::result_json(&options(RELEASE, Some(class)).unwrap()).unwrap();
            assert_eq!(options["accepted_id_prefixes"], expected);
        }
        assert!(matches!(
            options(RELEASE, Some("fbmc")),
            Err(ToolError::InvalidInput {
                arg: "record_class",
                ..
            })
        ));
    }

    #[test]
    fn website_rows_are_aligned_by_column_and_submitted_position() {
        let body = "#SUBMITTED ID\tFBID_KEY\tAUTHORS\tDOI\nFBrf0066905\tFBrf0066905\tLindsley <newline> Zimm\t-\nFBrf9999999\t\nFBrf0066905\tFBrf0066905\tLindsley <newline> Zimm\t-\n<footer><strong id=\"release\">version FB2026_03, released September 17</strong>";
        let ids = ["FBrf0066905", "FBrf9999999", "FBrf0066905"].map(str::to_owned);
        let fields = ["DOI", "AUTHORS"].map(str::to_owned);
        let rows = parse(body, &ids, &fields, RELEASE).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].cells, ["-", "Lindsley <newline> Zimm"]);
        assert_eq!(rows[1].id, None);
        assert_eq!(rows[1].cells, ["", ""]);
        assert_eq!(rows[2].id, rows[0].id);
        assert!(
            parse(
                &body.replace("FBrf9999999", "FBrf0000001"),
                &ids,
                &fields,
                RELEASE
            )
            .is_err()
        );
        assert!(
            parse(
                &body.replace("\tDOI\n", "\tAUTHORS\n"),
                &ids,
                &fields,
                RELEASE
            )
            .is_err()
        );
        assert!(
            parse(
                &body.replace("FB2026_03", "FB2025_01"),
                &ids,
                &fields,
                RELEASE
            )
            .is_err()
        );
        assert!(
            parse(
                &body.replace("<footer>", "unconsumed row\n<footer>"),
                &ids,
                &fields,
                RELEASE
            )
            .is_err()
        );
    }

    #[test]
    fn oversized_unicode_cell_can_resume_without_splitting_a_character() {
        let text = format!("{}βtail", "x".repeat(FRAGMENT_BYTES - 1));
        let read = |start| {
            fragment(
                Envelope::new(TOOL, RELEASE),
                "FBrf0066905",
                "TITLE",
                Some(&text),
                start,
            )
        };
        let first = crate::output::result_json(&read(0).unwrap()).unwrap();
        let next = first["next_value_offset"].as_u64().unwrap() as usize;
        assert_eq!(next, FRAGMENT_BYTES - 1);
        let last = crate::output::result_json(&read(next).unwrap()).unwrap();
        assert!(last["next_value_offset"].is_null());
        assert_eq!(last["value_fragment"], "βtail");
        assert!(read(next + 1).is_err());
        assert_eq!(
            format!(
                "{}{}",
                first["value_fragment"].as_str().unwrap(),
                last["value_fragment"].as_str().unwrap()
            ),
            text
        );
    }

    #[test]
    fn row_paging_preserves_empty_cells_and_retries_the_first_row_that_did_not_fit() {
        let large = "x".repeat(MAX_JSON_BYTES);
        let rows = [
            Row {
                input: "FBrf0000001",
                id: Some("FBrf0000001"),
                cells: vec!["-"],
            },
            Row {
                input: "FBrf9999999",
                id: None,
                cells: vec![""],
            },
            Row {
                input: "FBrf0000002",
                id: Some("FBrf0000002"),
                cells: vec![&large],
            },
        ];
        let mut params: BatchParams = serde_json::from_value(json!({
            "ids":["FBrf0000001","FBrf9999999","FBrf0000002"], "fields":["TITLE"]
        }))
        .unwrap();
        let base = || Envelope::new(TOOL, RELEASE);
        let json = crate::output::result_json(&page(base(), &rows, &params, 0).unwrap()).unwrap();
        assert_eq!(json["rows"][0]["status"], "resolved");
        assert_eq!(json["rows"][1]["status"], "unresolved");
        assert!(json["rows"][0]["values"]["TITLE"].is_null());
        assert_eq!(json["next_offset"], 2);
        params.format = Some(Format::Tsv);
        let tsv = crate::output::result_json(&page(base(), &rows, &params, 0).unwrap()).unwrap();
        assert_eq!(
            tsv["tsv"],
            "#SUBMITTED ID\tTITLE\nFBrf0000001\t-\nFBrf9999999\t\n"
        );
        assert_eq!(tsv["next_offset"], 2);
        assert!(matches!(
            page(base(), &rows[2..], &params, 2),
            Err(ToolError::LimitExceeded { .. })
        ));
    }

    #[test]
    fn options_identify_the_catalog_release_even_if_the_server_uses_a_different_release() {
        let data =
            crate::output::result_json(&options("FB2026_02", Some("FBrf")).unwrap()).unwrap();
        assert_eq!(data["available"], false);
        assert_eq!(data["catalog_release"], RELEASE);
        assert_eq!(data["fields"].as_array().unwrap().len(), 30);
        assert!(options(RELEASE, Some("invalid")).is_err());
    }
}
