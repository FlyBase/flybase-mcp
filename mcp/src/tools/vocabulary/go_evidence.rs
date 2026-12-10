use super::{GetTermParams, annotations::invalid};
use crate::{
    backends::chado::Chado,
    error::{ToolError, ToolResult},
    limits::clamp_limit,
    output::{Envelope, cv_term_link},
    server::FlyBaseServer,
    tools::resolve::{looks_like_fb_id, normalize_fb_prefix, resolve_ids, resolve_symbol_to_id},
};
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

const TOOL: &str = "get_term";

pub(super) async fn view(
    server: &FlyBaseServer,
    p: GetTermParams,
    term: String,
    resolved_from: Option<String>,
) -> ToolResult<CallToolResult> {
    let accession = term
        .strip_prefix("GO:")
        .ok_or_else(|| invalid("term_id", "go_evidence requires a GO term"))?;
    if p.go_qualifier.as_deref().is_some_and(|value| {
        value.is_empty()
            || value.len() > 80
            || !value.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
    }) {
        return Err(invalid(
            "go_qualifier",
            "provide an exact GO qualifier such as involved_in",
        ));
    }
    let valid_gene = |id: &str| {
        id.strip_prefix("FBgn")
            .is_some_and(|suffix| suffix.len() == 7 && suffix.bytes().all(|b| b.is_ascii_digit()))
    };
    let resolved_gene_id = match p.gene_id.as_deref() {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > 200 {
                return Err(invalid(
                    "gene_id",
                    "provide an FBgn ID or unambiguous Dmel gene symbol (1 to 200 bytes)",
                ));
            }
            let norm = normalize_fb_prefix(trimmed).into_owned();
            if valid_gene(&norm) {
                let st = resolve_ids(&server.chado, TOOL, std::slice::from_ref(&norm))
                    .await?
                    .remove(0);
                match st.status {
                    "current" | "updated" => Some(st.current_ids[0].clone()),
                    "split" => {
                        return Err(ToolError::InvalidInput {
                            tool: TOOL,
                            arg: "gene_id",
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
                    "gene_id",
                    "provide an FBgn ID or unambiguous Dmel gene symbol",
                ));
            } else {
                match resolve_symbol_to_id(
                    &server.chado,
                    TOOL,
                    "gene_id",
                    trimmed,
                    Some("Dmel"),
                    Some(&["gene"]),
                    false,
                )
                .await?
                {
                    Some(resolved) => Some(resolved),
                    None => {
                        return Err(invalid(
                            "gene_id",
                            "provide an FBgn ID or unambiguous Dmel gene symbol, synonym, or CG/CR ID",
                        ));
                    }
                }
            }
        }
    };
    let offset = i64::from(p.offset.unwrap_or_default());
    let limit = clamp_limit(p.limit);
    let conn = server.chado.get(TOOL).await?;
    let term_rows =
        Chado::query_on(&conn, TOOL, "report/cvterm/term", &[&"GO", &accession]).await?;
    let cvterm_id: i32 = term_rows
        .first()
        .ok_or_else(|| ToolError::NotFound {
            tool: TOOL,
            message: format!("{term} is absent from Chado"),
        })?
        .get("cvterm_id");
    let fetch = limit + 1;
    let rows = Chado::query_on(
        &conn,
        TOOL,
        "term/go_evidence",
        &[
            &cvterm_id,
            &resolved_gene_id,
            &p.go_qualifier,
            &p.negated,
            &fetch,
            &offset,
        ],
    )
    .await?;
    let annotations: Vec<_> = rows
        .iter()
        .take(limit as usize)
        .map(|row| {
            let gene_id: &str = row.get("gene_id");
            let publication: &str = row.get("publication");
            let mut obj = serde_json::Map::new();
            obj.insert("gene_id".into(), json!(gene_id));
            if let Some(sym) = row.get::<_, Option<&str>>("symbol") {
                obj.insert("symbol".into(), json!(sym));
            }
            obj.insert(
                "annotation_id".into(),
                json!(row.get::<_, i32>("feature_cvterm_id")),
            );
            if row.get::<_, bool>("is_not") {
                obj.insert("negated".into(), json!(true));
            }
            obj.insert("publication".into(), json!(publication));
            let props: Value = row.get("properties");
            if !props.as_array().is_some_and(Vec::is_empty) {
                obj.insert("properties".into(), props);
            }
            let xrefs: Value = row.get("cross_references");
            if !xrefs.as_array().is_some_and(Vec::is_empty) {
                obj.insert("cross_references".into(), xrefs);
            }
            Value::Object(obj)
        })
        .collect();
    let next = offset + annotations.len() as i64;
    let has_more = rows.len() as i64 > limit;
    let mut response = Envelope::new(TOOL, &server.release)
        .summary(format!(
            "{} Chado GO annotation evidence row(s) for {term}.",
            annotations.len()
        ))
        .link("term", cv_term_link(&term))
        .field("id", json!(term))
        .field("source", json!("chado"))
        .field("annotation_view", json!("go_evidence"))
        .field("annotations", json!(annotations))
        .field("offset", json!(offset))
        .field("next_offset", json!(has_more.then_some(next)));
    if let Some(input) = resolved_from {
        response = response.field("resolved_from", json!(input));
    }
    response.finish_with_truncation(|_| Err(ToolError::LimitExceeded {
        tool: TOOL, message: "the complete annotation page exceeds the response limit; request fewer rows or a narrower selection".into(),
    }))
}
