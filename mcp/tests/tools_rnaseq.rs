mod support;
use serde_json::json;
use support::server::CallResultExt;
use support::server::{call, call_raw, client};

#[tokio::test]
async fn list_options_describes_datasets() {
    let c = client().await;
    let o = call(&c, "rnaseq_profile_search", json!({"list_options": true})).await;
    let ds = o["datasets"].as_array().unwrap();
    assert_eq!(ds.len(), 5);
    let fa2 = ds.iter().find(|d| d["dataset"] == "FlyAtlas2").unwrap();
    assert_eq!(fa2["project_id"], "FBlc0003498");
    assert_eq!(fa2["samples"].as_array().unwrap().len(), 43);
    assert!(
        fa2["samples"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s == "Adult_Male_Testis")
    );
    assert_eq!(fa2["value_type"], "RPKM");
    assert_eq!(fa2["link"], "https://flybase.org/reports/FBlc0003498");
    assert!(
        ds.iter().any(|d| d["dataset"] == "modENCODE_development"
            && d["samples"].as_array().unwrap().len() == 30)
    );
}

#[tokio::test]
async fn testis_high_ovary_low() {
    let c = client().await;
    let s = call(
        &c,
        "rnaseq_profile_search",
        json!({"conditions": [
        {"dataset": "FlyAtlas2", "sample": "Adult_Male_Testis", "operator": "gte", "value": 500},
        {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "lte", "value": 1}
    ], "limit": 3}),
    )
    .await;
    assert_eq!(s["dataset"], "FlyAtlas2");
    let genes = s["genes"].as_array().unwrap();
    assert!(genes.len() <= 3);
    for g in genes {
        assert!(g["values"]["Adult_Male_Testis"].as_f64().unwrap() >= 500.0);
        assert!(g["values"]["Adult_Female_Ovary"].as_f64().unwrap() <= 1.0);
        assert!(g.get("link").is_none());
    }
    if support::full_db() {
        assert_eq!(s["total"], 194);
        assert_eq!(s["has_more"], true);
        assert_eq!(genes[0]["id"], "FBgn0028416");
        assert_eq!(genes[0]["symbol"], "Met75Ca");
        assert_eq!(genes[0]["values"]["Adult_Male_Testis"], 4105.0);
    }
}

#[tokio::test]
async fn notch_is_found_by_its_own_values() {
    // FB2026_03 website expression data, /expression/ht_data/FBgn0004647/FlyAtlas2.
    let c = client().await;
    let s = call(
        &c,
        "rnaseq_profile_search",
        json!({"conditions": [
        {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "eq", "value": 64},
        {"dataset": "FlyAtlas2", "sample": "L3_CNS", "operator": "gt", "value": 56}
    ], "limit": 100}),
    )
    .await;
    let notch = s["genes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["id"] == "FBgn0004647")
        .expect("Notch meets both expression thresholds");
    assert_eq!(notch["values"]["Adult_Female_Ovary"].as_f64(), Some(64.0));
    assert_eq!(notch["values"]["L3_CNS"].as_f64(), Some(57.0));
}

#[tokio::test]
async fn condition_validation() {
    let c = client().await;
    let r = call_raw(&c, "rnaseq_profile_search", json!({"conditions": [{"dataset": "FlyAtlas2", "sample": "Nope", "operator": "gt", "value": 1}]})).await.unwrap();
    let e = r.json();
    assert_eq!(e["error"], "invalid_input");
    assert!(e["message"].as_str().unwrap().contains("list_options"));
    let r = call_raw(
        &c,
        "rnaseq_profile_search",
        json!({"conditions": [{"dataset": "Nope", "sample": "x", "operator": "gt", "value": 1}]}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
    let r = call_raw(
        &c,
        "rnaseq_profile_search",
        json!({"conditions": [
        {"dataset": "FlyAtlas2", "sample": "Adult_Male_Testis", "operator": "gt", "value": 1},
        {"dataset": "modENCODE_tissues", "sample": "L3_CNS", "operator": "gt", "value": 1}]}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
    let many: Vec<_> = (0..11)
        .map(|_| json!({"dataset": "FlyAtlas2", "sample": "L3_CNS", "operator": "gt", "value": 1}))
        .collect();
    let r = call_raw(&c, "rnaseq_profile_search", json!({"conditions": many}))
        .await
        .unwrap();
    assert_eq!(r.json()["error"], "limit_exceeded");
    let r = call_raw(
        &c,
        "rnaseq_profile_search",
        json!({"conditions": [], "species": "Hsap"}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
    let r = call_raw(&c, "rnaseq_profile_search", json!({}))
        .await
        .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
}

#[tokio::test]
async fn page_past_the_end_keeps_the_total() {
    let c = client().await;
    let conds = json!([
        {"dataset": "FlyAtlas2", "sample": "Adult_Male_Testis", "operator": "gte", "value": 500},
        {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "lte", "value": 1}
    ]);
    let total = if support::full_db() {
        194
    } else {
        // The fixture gains matching genes as report coverage grows.
        let first = call(
            &c,
            "rnaseq_profile_search",
            json!({"conditions": conds, "limit": 100}),
        )
        .await;
        assert_eq!(first["has_more"], false);
        let matched = first["genes"].as_array().unwrap().len();
        assert!(matched >= 2);
        assert_eq!(first["total"], matched);
        matched
    };
    let offset = total + 1;
    let r = call_raw(
        &c,
        "rnaseq_profile_search",
        json!({"conditions": conds, "limit": 3, "offset": offset}),
    )
    .await
    .unwrap();
    let text = r.content[0].as_text().unwrap().text.clone();
    assert!(text.starts_with(&format!("{total} FlyAtlas2 gene(s) meet all 2 condition(s); this page is empty (offset {offset})")), "{text}");
    let s = r.json();
    assert_eq!(s["total"], total);
    assert_eq!(s["genes"].as_array().unwrap().len(), 0);
    assert_eq!(s["has_more"], false);
    assert_eq!(s["offset"], offset);
}

#[tokio::test]
async fn same_sample_range_and_contradictory_bounds() {
    let c = client().await;
    // Closed range on one sample combined with a second sample (3 raw conditions across 2 samples).
    // Notch has Adult_Female_Ovary = 64 and L3_CNS = 57 in FlyAtlas2.
    let range = call(
        &c,
        "rnaseq_profile_search",
        json!({"conditions": [
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "gte", "value": 63},
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "lte", "value": 65},
            {"dataset": "FlyAtlas2", "sample": "L3_CNS", "operator": "gt", "value": 56}
        ], "limit": 100}),
    )
    .await;
    let genes = range["genes"].as_array().unwrap();
    assert!(genes.iter().any(|g| g["id"] == "FBgn0004647"));
    for g in genes {
        let ovary = g["values"]["Adult_Female_Ovary"].as_f64().unwrap();
        let cns = g["values"]["L3_CNS"].as_f64().unwrap();
        assert!((63.0..=65.0).contains(&ovary), "out of range: {ovary}");
        assert!(cns > 56.0, "second sample failed: {cns}");
    }
    // Strict boundary exclusion on the same sample must exclude Notch (Adult_Female_Ovary = 64).
    for (op, val) in [("gt", 64), ("lt", 64)] {
        let strict = call(
            &c,
            "rnaseq_profile_search",
            json!({"conditions": [
                {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": op, "value": val},
                {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": if op == "gt" { "lte" } else { "gte" }, "value": if op == "gt" { 65 } else { 63 }},
                {"dataset": "FlyAtlas2", "sample": "L3_CNS", "operator": "gt", "value": 56}
            ], "limit": 100}),
        )
        .await;
        assert!(
            !strict["genes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g["id"] == "FBgn0004647"),
            "Notch should be excluded by strict {op} {val}"
        );
    }
    // Contradictory bounds on the same sample must return 0 hits (and never error).
    for pair in [
        json!([
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "gte", "value": 70},
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "lte", "value": 60}
        ]),
        json!([
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "gt", "value": 64},
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "lt", "value": 64}
        ]),
        json!([
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "eq", "value": 64},
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "gt", "value": 64}
        ]),
        json!([
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "eq", "value": 64},
            {"dataset": "FlyAtlas2", "sample": "Adult_Female_Ovary", "operator": "lt", "value": 64}
        ]),
    ] {
        let empty = call(&c, "rnaseq_profile_search", json!({"conditions": pair})).await;
        assert_eq!(empty["total"], 0);
        assert_eq!(empty["genes"].as_array().unwrap().len(), 0);
    }
}

#[tokio::test]
async fn padded_names_match_and_values_echo_as_given() {
    let c = client().await;
    let s = call(
        &c,
        "rnaseq_profile_search",
        json!({"conditions": [
        {"dataset": " FlyAtlas2 ", "sample": " L3_CNS ", "operator": "gt", "value": 4.1},
        {"dataset": "flyatlas2 ", "sample": "adult_female_ovary", "operator": "gte", "value": 0}
    ], "limit": 1}),
    )
    .await;
    assert_eq!(s["dataset"], "FlyAtlas2");
    assert_eq!(s["conditions"][0]["sample"], "L3_CNS");
    assert_eq!(s["conditions"][0]["value"], 4.1);
    assert_eq!(s["conditions"][1]["sample"], "Adult_Female_Ovary");
}

#[tokio::test]
async fn similar_genes_to_notch() {
    let c = client().await;
    let s = call(
        &c,
        "rnaseq_similar_genes",
        json!({"id": "FBgn0004647", "dataset": "FlyAtlas2", "limit": 5}),
    )
    .await;
    assert_eq!(s["query"]["id"], "FBgn0004647");
    assert_eq!(s["query"]["symbol"], "N");
    assert_eq!(s["query"]["n_samples"], 43);
    let sim = s["similar"].as_array().unwrap();
    assert!(sim.len() <= 5);
    assert!(sim.iter().all(|g| g["id"] != "FBgn0004647"));
    let rs: Vec<f64> = sim
        .iter()
        .map(|g| g["correlation"].as_f64().unwrap())
        .collect();
    assert!(
        rs.windows(2).all(|w| w[0] >= w[1]),
        "sorted descending: {rs:?}"
    );
    assert!(rs.iter().all(|r| (-1.0..=1.0).contains(r)));
    assert_eq!(
        s["links"]["report"],
        "https://flybase.org/reports/FBgn0004647"
    );
    if support::full_db() {
        let compared = s["query"]["genes_compared"].as_u64().unwrap();
        assert!(
            (16_590..=16_610).contains(&compared),
            "genes_compared {compared}"
        );
        assert_eq!(sim[0]["id"], "FBgn0010768");
        assert_eq!(sim[0]["symbol"], "sqz");
        // Pearson on log2(RPKM + 1) of the public FlyAtlas2 profiles for N and sqz.
        assert!((rs[0] - 0.9308).abs() < 0.0001, "sqz r = {}", rs[0]);
        let m = call(&c, "rnaseq_similar_genes", json!({"id": "FBgn0004647", "dataset": "FlyAtlas2", "limit": 100, "min_correlation": 0.88})).await;
        assert!(
            m["similar"]
                .as_array()
                .unwrap()
                .iter()
                .all(|g| g["correlation"].as_f64().unwrap() >= 0.88)
        );
        assert!(m["similar"].as_array().unwrap().len() >= 3);
    } else {
        // CG4612 is in the Chado fixture. Its public profile gives r = 0.8724 across
        // the 43 shared FlyAtlas2 samples, after the MCP log2(RPKM + 1) transform.
        let cg4612 = sim
            .iter()
            .find(|g| g["id"] == "FBgn0035016")
            .expect("CG4612 among fixture hits");
        assert_eq!(cg4612["symbol"], "CG4612");
        assert_eq!(cg4612["correlation"], 0.8724);
        assert!(s["query"]["genes_compared"].as_u64().unwrap() > 0);
    }
    // A second call is served from the cached matrix; /health reports it (Task 8 asserts the health field).
    let again = call(
        &c,
        "rnaseq_similar_genes",
        json!({"id": "FBgn0004647", "dataset": "FlyAtlas2", "limit": 5}),
    )
    .await;
    assert_eq!(again["similar"], s["similar"]);
}

/// Review focus 3: a profile with zero variance cannot be correlated.
#[tokio::test]
async fn flat_profile_is_rejected() {
    if !support::full_db() {
        return; // FBgn0000227 is not a fixture gene; the unit test flat_rows_are_excluded covers the fixture path.
    }
    let c = client().await;
    let r = call_raw(
        &c,
        "rnaseq_similar_genes",
        json!({"id": "FBgn0000227", "dataset": "FlyAtlas2"}),
    )
    .await
    .unwrap();
    let e = r.json();
    assert_eq!(e["error"], "invalid_input");
    assert!(e["message"].as_str().unwrap().contains("no variation"));
}

#[tokio::test]
async fn similar_genes_validation() {
    let c = client().await;
    let r = call_raw(
        &c,
        "rnaseq_similar_genes",
        json!({"id": "FBgn9999999", "dataset": "FlyAtlas2"}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "not_found");
    let r = call_raw(
        &c,
        "rnaseq_similar_genes",
        json!({"id": "FBal0012701", "dataset": "FlyAtlas2"}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
    let r = call_raw(
        &c,
        "rnaseq_similar_genes",
        json!({"id": "FBgn0004647", "dataset": "Nope"}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
    let o = call(&c, "rnaseq_similar_genes", json!({"list_options": true})).await;
    assert_eq!(o["datasets"].as_array().unwrap().len(), 5);
    let r = call_raw(&c, "rnaseq_similar_genes", json!({"dataset": "FlyAtlas2"}))
        .await
        .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
}

#[tokio::test]
async fn selected_samples_and_cross_dataset_bin_conditions() {
    let path = std::env::temp_dir().join(format!("bins-{:032x}.json", rand::random::<u128>()));
    let mut datasets = serde_json::Map::new();
    for (name, width) in [
        ("modENCODE_development", 30),
        ("modENCODE_tissues", 29),
        ("modENCODE_treatments", 25),
        ("modENCODE_cell_lines", 24),
    ] {
        let mut seed = vec![2_u8; width];
        seed[..3].copy_from_slice(&[2, 3, 8]);
        let mut other = vec![1_u8; width];
        other[..3].copy_from_slice(&[1, 8, 2]);
        datasets.insert(
            name.to_owned(),
            json!({
                "samples":(1..=width).map(|n|format!("sample {n}")).collect::<Vec<_>>(),
                "groups":{"early":[1,3]},
                "profiles":{"FBgn0004647":seed,"FBgn0000042":other}
            }),
        );
    }
    std::fs::write(
        &path,
        json!({"release":"FB_TEST","datasets":datasets}).to_string(),
    )
    .unwrap();
    let mut cfg = support::test_config();
    cfg.expression_bins_path = Some(path.clone());
    let base = support::server::start(cfg);
    let c = support::server::client_at(&base).await;
    std::fs::remove_file(path).unwrap();
    for tool in ["rnaseq_similar_genes", "rnaseq_profile_search"] {
        let options = call(&c, tool, json!({"list_options":true})).await;
        let ds = options["datasets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["dataset"] == "modENCODE_development")
            .unwrap();
        assert_eq!(ds["expression_bin_groups"]["early"], json!([1, 3]));
        assert_eq!(ds["expression_bin_samples"][0], "sample 1");
    }

    let condition = json!({"dataset":"modENCODE_development","first_sample":1,"last_sample":3,"comparison":"at_least","bin":8});
    let low =
        json!({"dataset":"modENCODE_tissues","first_sample":2,"comparison":"at_most","bin":3});
    let r = call(
        &c,
        "rnaseq_profile_search",
        json!({"bin_conditions":[condition,low]}),
    )
    .await;
    assert_eq!(r["total"], 1);
    assert_eq!(r["genes"][0]["id"], "FBgn0004647");
    let r = call(
        &c,
        "rnaseq_profile_search",
        json!({"bin_conditions":[condition],"limit":1}),
    )
    .await;
    assert_eq!(r["total"], 2);
    assert_eq!(r["next_offset"], 1);
    assert_eq!(r["genes"][0]["id"], "FBgn0000042");
    let zero =
        json!({"dataset":"modENCODE_cell_lines","first_sample":4,"comparison":"at_least","bin":8});
    let r = call(
        &c,
        "rnaseq_profile_search",
        json!({"bin_conditions":[condition,zero]}),
    )
    .await;
    assert_eq!(r["total"], 0);
    let similar=call(&c,"rnaseq_similar_genes",json!({"method":"expression_bins","id":"FBgn0004647","dataset":"modENCODE_development","sample_indices":[2,3]})).await;
    assert_eq!(similar["query"]["samples"], json!(["sample 2", "sample 3"]));
    assert_eq!(similar["similar"][0]["correlation"], -1.0);
    let error = call_raw(
        &c,
        "rnaseq_similar_genes",
        json!({"id":"FBgn0004647","dataset":"modENCODE_development","sample_indices":[2,3]}),
    )
    .await
    .unwrap()
    .json();
    assert_eq!(error["error"], "invalid_input");
}
