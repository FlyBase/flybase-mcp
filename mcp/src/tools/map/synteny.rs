//! Paired release coordinates of comparative features assigned to both species.
use super::{MAX_COORD, MapParams};
use crate::{
    error::{ToolError, ToolResult},
    limits::clamp_limit,
    output::Envelope,
    server::FlyBaseServer,
    tools::search::MAX_OFFSET,
};
use rmcp::model::CallToolResult;
use serde_json::json;

const TOOL: &str = "map_features";

fn invalid(arg: &'static str, message: &str) -> ToolError {
    ToolError::InvalidInput {
        tool: TOOL,
        arg,
        message: message.into(),
    }
}

pub(super) async fn run(server: &FlyBaseServer, p: MapParams) -> ToolResult<CallToolResult> {
    if p.ids.is_some()
        || p.track.is_some()
        || p.feature_mapper_types.is_some()
        || p.include_overlaps.is_some()
        || p.feature_types.is_some()
        || p.padding.is_some()
    {
        return Err(invalid(
            "source",
            "synteny uses species, an optional block id or region, and pagination",
        ));
    }
    let (source, target) = match p
        .species
        .as_deref()
        .unwrap_or("Dmel")
        .to_ascii_lowercase()
        .as_str()
    {
        "dmel" => ("Dmel", "Dpse"),
        "dpse" => ("Dpse", "Dmel"),
        _ => {
            return Err(invalid(
                "species",
                "paired FlyBase blocks cover Dmel and Dpse",
            ));
        }
    };
    let mut envelope=Envelope::new(TOOL,&server.release).field("source",json!("synteny"))
        .field("source_species",json!(source)).field("target_species",json!(target))
        .field("coordinate_system",json!("1-based inclusive"))
        .field("provenance",json!("Both locations come from the same released Chado syntenic_region and location group. Relative orientation is null unless both location strands are known."));
    // The coordinate inventories and annotation versions are verified specifically for these releases.
    if server.release == "FB2026_03" {
        envelope = envelope.field(
            "assemblies",
            json!({"Dmel":"Release 6 (annotation r6.69)","Dpse":"Release 3 (annotation r3.1)"}),
        );
    } else if server.release == "FB2026_04" {
        envelope = envelope.field(
            "assemblies",
            json!({"Dmel":"Release 6 (annotation r6.70)","Dpse":"Release 3 (annotation r3.1)"}),
        );
    }
    if p.list_options.unwrap_or(false) {
        return Ok(envelope.field("species",json!(["Dmel","Dpse"])).summary("Query either side of the Dmel–Dpse blocks by ID or interval, or page all paired blocks.").finish());
    }
    if p.region.is_some() && p.id.is_some() {
        return Err(invalid("region", "choose a block id or a source interval"));
    }
    let (mut chromosome, mut start, mut end) = (None, None, None);
    if let Some(r) = p.region {
        if r.chromosome.trim().is_empty()
            || r.strand.is_some()
            || r.start == 0
            || r.end < r.start
            || r.end > MAX_COORD
        {
            return Err(invalid(
                "region",
                "provide a named source chromosome or scaffold with positive inclusive coordinates and omit strand",
            ));
        }
        chromosome = Some(r.chromosome);
        start = Some((r.start - 1) as i32);
        end = Some(r.end as i32);
    }
    let limit = clamp_limit(p.limit);
    let offset = i64::from(p.offset.unwrap_or(0));
    if offset + limit > MAX_OFFSET {
        return Err(invalid("offset", "offset plus limit may not exceed 10,000"));
    }
    let _permit = server.limits.light(TOOL).await?;
    if let Some(landmark) = &chromosome
        && server
            .chado
            .query(TOOL, "map/golden_path", &[&source, landmark])
            .await?
            .is_empty()
    {
        return Err(invalid(
            "region.chromosome",
            "unknown current landmark for the selected species",
        ));
    }
    let rows = server
        .chado
        .query(
            TOOL,
            "map/synteny_blocks",
            &[
                &source,
                &target,
                &p.id,
                &chromosome,
                &start,
                &end,
                &(limit + 1),
                &offset,
            ],
        )
        .await?;
    if rows.is_empty()
        && offset == 0
        && let Some(id) = &p.id
    {
        return Err(ToolError::NotFound {
            tool: TOOL,
            message: format!("no paired block on current {source} and {target} landmarks for {id}"),
        });
    }
    let more = rows.len() > limit as usize;
    let mut blocks = Vec::new();
    for r in rows.into_iter().take(limit as usize) {
        let a = r.get::<_, Option<i16>>("source_strand");
        let b = r.get::<_, Option<i16>>("target_strand");
        let orientation = match (a, b) {
            (Some(1), Some(1)) | (Some(-1), Some(-1)) => Some("same"),
            (Some(1), Some(-1)) | (Some(-1), Some(1)) => Some("opposite"),
            _ => None,
        };
        blocks.push(json!({"id":r.get::<_,String>("block"),"location_group":r.get::<_,i32>("locgroup"),
            "source_location":{"landmark":r.get::<_,String>("source_landmark"),"start":i64::from(r.get::<_,i32>("source_min"))+1,"end":r.get::<_,i32>("source_max"),"strand":a},
            "target_location":{"landmark":r.get::<_,String>("target_landmark"),"start":i64::from(r.get::<_,i32>("target_min"))+1,"end":r.get::<_,i32>("target_max"),"strand":b},
            "relative_orientation":orientation}));
    }
    Ok(envelope
        .summary(format!(
            "{} paired syntenic blocks in this page for {source} to {target}.",
            blocks.len()
        ))
        .field("blocks", json!(blocks))
        .field("next_offset", json!(more.then_some(offset + limit)))
        .finish())
}
