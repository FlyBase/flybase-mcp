mod support;
use serde_json::{Value, json};
use support::server::{CallResultExt, call, call_raw, client};

fn assert_no_schema_noise(v: &Value) {
    match v {
        Value::Object(map) => {
            assert!(
                !map.contains_key("$schema"),
                "unexpected $schema in {map:?}"
            );
            if let Some(fmt) = map.get("format").and_then(Value::as_str) {
                assert!(
                    !matches!(
                        fmt,
                        "uint" | "uint8" | "uint32" | "uint64" | "int8" | "int64"
                    ),
                    "unexpected numeric format {fmt}"
                );
            }
            for child in map.values() {
                assert_no_schema_noise(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_schema_noise(item);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn tools_list_is_compacted_and_schema_clean() {
    let c = client().await;
    let tools = c.list_all_tools().await.unwrap();
    assert_eq!(tools.len(), 37);
    let wire = serde_json::to_value(&tools).unwrap();
    assert_no_schema_noise(&wire);
    let wire_bytes = serde_json::to_string(&wire).unwrap().len();
    assert!(
        wire_bytes < 68_000,
        "tools/list payload should be under 68 KB after compaction and annotations, got {wire_bytes}"
    );
}

#[tokio::test]
async fn tool_results_are_text_only_without_structured_content_duplication() {
    let c = client().await;
    for (tool, args) in [
        ("list_species", json!({})),
        ("get_report", json!({"id": "FBgn0004647"})),
        (
            "get_orthologs",
            json!({"id": "FBgn0004647", "species": ["Hsap"]}),
        ),
    ] {
        let raw = call_raw(&c, tool, args).await.unwrap();
        assert_ne!(raw.is_error, Some(true));
        assert!(
            raw.structured_content.is_none(),
            "{tool} must not duplicate payload in structuredContent"
        );
        let body = raw.json();
        assert!(body.is_object());
    }

    let err = call_raw(&c, "get_report", json!({"id": "FBgn9999999"}))
        .await
        .unwrap();
    assert_eq!(err.is_error, Some(true));
    assert!(err.structured_content.is_none());
    assert_eq!(err.json()["error"], "not_found");
}

#[tokio::test]
async fn direct_symbol_acceptance_works_across_core_tools() {
    let c = client().await;

    // get_report accepts symbol + "summary" alias
    let rep = call(
        &c,
        "get_report",
        json!({"id": "N", "sections": ["summary"]}),
    )
    .await;
    assert_eq!(rep["id"], "FBgn0004647");
    assert!(rep["sections"]["identity"].is_object());
    assert!(rep["sections"]["go_summary"].is_object());

    // get_orthologs resolves Dmel symbol N, while NOTCH1 still resolves as human gene
    let dmel_orth = call(&c, "get_orthologs", json!({"id": "N", "species": ["Hsap"]})).await;
    assert_eq!(dmel_orth["query"]["id"], "FBgn0004647");
    assert_eq!(dmel_orth["query"]["species"], "Dmel");

    let human_orth = call(&c, "get_orthologs", json!({"id": "NOTCH1"})).await;
    assert_eq!(human_orth["query"]["species"], "Hsap");

    // get_stocks accepts Dmel gene symbol directly
    let stocks = call(&c, "get_stocks", json!({"id": "N", "limit": 3})).await;
    assert_eq!(stocks["stocks"].as_array().unwrap().len(), 3);

    // get_interactions accepts symbol directly and defaults to partner-grouped summary
    let inter = call(
        &c,
        "get_interactions",
        json!({"id": "N", "kind": "physical", "limit": 5}),
    )
    .await;
    assert_eq!(inter["gene"]["id"], "FBgn0004647");
    let ph_items = inter["physical"]["items"].as_array().unwrap();
    assert!(!ph_items.is_empty() && ph_items.len() <= 5);
    assert!(ph_items[0]["assays"].as_u64().unwrap() >= 1);
    assert!(ph_items[0]["types"].is_array());

    // get_disease_models and get_gene_groups_and_pathways accept symbol directly
    let dm = call(&c, "get_disease_models", json!({"id": "N", "limit": 3})).await;
    assert_eq!(dm["id"], "FBgn0004647");
    let gg = call(&c, "get_gene_groups_and_pathways", json!({"id": "N"})).await;
    assert_eq!(gg["id"], "FBgn0004647");

    // Jump-to-Gene direct fullname resolution: Notch / notch resolve to FBgn0004647 across tools
    for name in ["Notch", "notch"] {
        let rep_fn = call(
            &c,
            "get_report",
            json!({"id": name, "sections": ["identity"]}),
        )
        .await;
        assert_eq!(rep_fn["id"], "FBgn0004647");
        assert_eq!(rep_fn["resolved_from"], name);
    }
    let inter_fn = call(
        &c,
        "get_interactions",
        json!({"id": "Notch", "kind": "physical", "limit": 1}),
    )
    .await;
    assert_eq!(inter_fn["gene"]["id"], "FBgn0004647");
    let stocks_fn = call(&c, "get_stocks", json!({"id": "Notch", "limit": 1})).await;
    assert!(!stocks_fn["stocks"].as_array().unwrap().is_empty());
    let dm_fn = call(&c, "get_disease_models", json!({"id": "Notch", "limit": 1})).await;
    assert_eq!(dm_fn["id"], "FBgn0004647");

    if support::full_db() {
        for (input, expected) in [
            ("wingless", "FBgn0284084"),
            ("yellow", "FBgn0004034"),
            ("cut", "FBgn0004198"),
            ("CUT", "FBgg0000741"),
            ("D", "FBgn0000411"),
            ("Tm1", "FBgn0003721"),
            ("TM1", "FBba0000042"),
        ] {
            let r = call(
                &c,
                "get_report",
                json!({"id": input, "sections": ["identity"]}),
            )
            .await;
            assert_eq!(r["id"], expected, "input {input}");
        }
        // Two colliding Dmel genes still fail as ambiguous.
        for ambiguous in ["cherub", "dL"] {
            let r = call_raw(
                &c,
                "get_report",
                json!({"id": ambiguous, "sections": ["identity"]}),
            )
            .await
            .unwrap();
            assert_eq!(r.is_error, Some(true), "expected ambiguous for {ambiguous}");
            assert_eq!(r.json()["error"], "invalid_input");
        }
    }
}

#[tokio::test]
async fn orthologs_default_limit_pagination_and_methods_toggle() {
    let c = client().await;
    let first = call(&c, "get_orthologs", json!({"id": "FBgn0004647"})).await;
    let rows = first["orthologs"].as_array().unwrap();
    assert!(rows.len() <= 25);
    assert!(
        rows.iter().all(|r| r.get("methods").is_none()),
        "methods should be omitted by default"
    );
    if first["has_more"] == true {
        let next = first["next_offset"].as_u64().unwrap();
        let second = call(
            &c,
            "get_orthologs",
            json!({"id": "FBgn0004647", "offset": next}),
        )
        .await;
        let second_rows = second["orthologs"].as_array().unwrap();
        assert!(!second_rows.is_empty());
        assert_ne!(rows[0]["id"], second_rows[0]["id"]);
    }

    let with_methods = call(
        &c,
        "get_orthologs",
        json!({"id": "FBgn0004647", "species": ["Hsap"], "include_methods": true}),
    )
    .await;
    assert!(
        with_methods["orthologs"][0]["methods"]
            .as_array()
            .is_some_and(|m| !m.is_empty())
    );
}

#[tokio::test]
async fn resolve_exact_match_cutoff_and_validate_dmel_gene_ranking() {
    let c = client().await;
    let res = call(&c, "resolve", json!({"query": "N", "species": "Dmel"})).await;
    let hits = res["matches"].as_array().unwrap();
    assert!(hits.len() <= 10);
    assert_eq!(hits[0]["id"], "FBgn0004647");
    assert!(hits[0].get("score").is_none());
    assert!(hits[0].get("status").is_none());

    // validate_ids ranks Dmel gene Notch first even among ambiguous matches
    let val = call(&c, "validate_ids", json!({"ids": ["Notch"]})).await;
    assert_eq!(val["results"][0]["current_ids"][0], "FBgn0004647");

    // default validate_ids page size is 50
    let ids: Vec<String> = (4600..4700).map(|i| format!("FBgn{i:07}")).collect();
    let paged = call(&c, "validate_ids", json!({"ids": ids})).await;
    assert_eq!(paged["results"].as_array().unwrap().len(), 50);
    assert_eq!(paged["next_offset"], 50);
}

#[tokio::test]
async fn rnaseq_profile_search_wrong_gene_param_returns_helpful_redirect() {
    let c = client().await;
    match call_raw(&c, "rnaseq_profile_search", json!({"gene": "N"})).await {
        Ok(r) => {
            assert_eq!(r.is_error, Some(true));
            let text = r.content[0].as_text().unwrap().text.clone();
            assert!(
                text.contains("get_report") && text.contains("expression"),
                "expected redirect hint, got: {text}"
            );
        }
        Err(e) => {
            let msg = e.to_string();
            assert!(msg.contains("gene"), "unexpected error: {msg}");
        }
    }
}

#[tokio::test]
async fn interactions_summary_paginates_by_partner_without_duplicates_and_with_exact_refs() {
    let c = client().await;
    // Notch genetic interactions: partner 0 (A122) has multiple records; partner offset 0 and 1 must be distinct.
    let p0 = call(
        &c,
        "get_interactions",
        json!({"id": "FBgn0004647", "kind": "genetic", "limit": 1, "offset": 0}),
    )
    .await;
    let p1 = call(
        &c,
        "get_interactions",
        json!({"id": "FBgn0004647", "kind": "genetic", "limit": 1, "offset": 1}),
    )
    .await;
    let g0 = &p0["genetic"]["items"][0];
    let g1 = &p1["genetic"]["items"][0];
    assert_ne!(g0["partner_id"], g1["partner_id"]);
    assert_eq!(p0["genetic"]["next_offset"], 1);
    assert!(g0["records"].as_u64().unwrap() >= 2);
    if let Some(refs) = g0["references"].as_array() {
        for r in refs {
            let s = r.as_str().unwrap();
            assert!(s.starts_with("FBrf") && !s.contains(','), "bad ref: {s}");
        }
    }
}

#[tokio::test]
async fn batch_download_preserves_submitted_symbol_in_input_column() {
    let c = client().await;
    let res = call(
        &c,
        "batch_download",
        json!({"ids": ["N", "FBgn0004647"], "fields": ["symbol"]}),
    )
    .await;
    let rows = res["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["input"], "N");
    assert_eq!(rows[0]["id"], "FBgn0004647");
    assert_eq!(rows[1]["input"], "FBgn0004647");
    assert_eq!(rows[1]["id"], "FBgn0004647");
}

#[tokio::test]
async fn orthologs_flags_colliding_fly_and_human_symbol_and_disambiguates_by_species() {
    let c = client().await;
    // Fixture has both Dmel LRP1 (FBgn0053087) and human LRP1 (FBog0000180080).
    let amb = call_raw(&c, "get_orthologs", json!({"id": "LRP1"}))
        .await
        .unwrap();
    assert_eq!(amb.is_error, Some(true));
    assert_eq!(amb.json()["error"], "invalid_input");

    let human = call(
        &c,
        "get_orthologs",
        json!({"id": "LRP1", "species": ["Dmel"]}),
    )
    .await;
    assert_eq!(human["query"]["species"], "Hsap");

    let fly = call(
        &c,
        "get_orthologs",
        json!({"id": "LRP1", "species": ["Hsap"]}),
    )
    .await;
    assert_eq!(fly["query"]["species"], "Dmel");
}

#[tokio::test]
async fn go_ribbon_handles_utf8_and_non_fbgn_ids_without_panicking() {
    let c = client().await;
    let utf8 = call_raw(&c, "go_ribbon", json!({"ids": ["α"]}))
        .await
        .unwrap();
    assert_eq!(utf8.is_error, Some(true));
    assert_eq!(utf8.json()["error"], "not_found");

    let wrong_class = call_raw(&c, "go_ribbon", json!({"ids": ["FBal0000490"]}))
        .await
        .unwrap();
    assert_eq!(wrong_class.is_error, Some(true));
    assert_eq!(wrong_class.json()["error"], "invalid_input");
}
