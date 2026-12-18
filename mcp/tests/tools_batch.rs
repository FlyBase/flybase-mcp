mod support;
use serde_json::json;
use support::server::CallResultExt;
use support::server::{call, call_raw, client};

#[tokio::test]
async fn gene_and_allele_fields_in_json() {
    let c = client().await;
    let s = call(&c, "batch_download", json!({"ids": ["FBgn0004647", "FBgn0003996", "FBal0012701", "FBgn0000311"], "fields": ["symbol", "name", "location", "alleles", "human_orthologs", "allele_gene", "allele_classes", "stock_count"]})).await;
    let rows = s["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    let notch = rows.iter().find(|r| r["id"] == "FBgn0004647").unwrap();
    assert_eq!(notch["symbol"], "N");
    assert_eq!(notch["name"], "Notch");
    assert_eq!(notch["location"], "X:3134870..3172221(+)");
    assert!(
        notch["alleles"]
            .as_str()
            .unwrap()
            .starts_with("FBal0012694|")
    );
    assert!(notch["alleles"].as_str().unwrap().contains("(+"));
    assert!(
        notch["human_orthologs"]
            .as_str()
            .unwrap()
            .starts_with("NOTCH1 (HGNC:7881, DIOPT 11)")
    );
    // 164 distinct stocks on FB2026_02; the exact figure moves between releases, so only the full DB pins it.
    if support::full_db() {
        assert_eq!(notch["stock_count"], "164");
    } else {
        assert!(
            notch["stock_count"]
                .as_str()
                .unwrap()
                .parse::<u32>()
                .unwrap()
                > 0
        );
    }
    assert!(notch["allele_gene"].is_null());
    let al = rows.iter().find(|r| r["id"] == "FBal0012701").unwrap();
    assert_eq!(al["allele_gene"], "FBgn0004647 N");
    assert!(
        al["allele_classes"]
            .as_str()
            .unwrap()
            .contains("loss of function allele")
    );
    let merged = rows.iter().find(|r| r["input"] == "FBgn0000311").unwrap();
    assert_eq!(merged["id"], "FBgn0004647");
    assert_eq!(merged["symbol"], "N");
}

#[tokio::test]
async fn mixed_batch_projects_fields_from_the_current_biological_feature() {
    let c = client().await;
    // Each transcript public ID also identifies a current Computational feature.
    // FBtr0071637's competing row has is_analysis=false and the same mRNA type.
    let mut args = json!({
        "ids": ["FBtr0070040", "FBtr0071637", "FBsf0000439629", "FBtp0005519", "FBtr0070040", "FBtr0006518"],
        "fields": ["symbol", "species", "type", "location", "synonyms"],
        "limit": 2
    });
    let first = call(&c, "batch_download", args.clone()).await;
    let rows = first["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (row, id, symbol, location, synonyms) in [
        (
            &rows[0],
            "FBtr0070040",
            "ND-MLRQ-RA",
            "3L:23339326..23341597(+)",
            "CG32230-RA|ND-MLRQ-RA",
        ),
        (
            &rows[1],
            "FBtr0071637",
            "Tmtc3-RA",
            "2R:21123735..21128510(-)",
            "CG4050-RA|Tmtc3-RA",
        ),
    ] {
        assert_eq!(row["id"], id);
        assert_eq!(row["symbol"], symbol);
        assert_eq!(row["species"], "Dmel");
        assert_eq!(row["type"], "mRNA");
        assert_eq!(row["location"], location);
        assert_eq!(row["synonyms"], synonyms);
    }

    assert_eq!(first["next_offset"], 2);
    args["offset"] = first["next_offset"].clone();
    let second = call(&c, "batch_download", args.clone()).await;
    assert_eq!(second["rows"][0]["id"], "FBsf0000439629");
    assert_eq!(second["rows"][0]["class"], "sequence_feature");
    assert_eq!(second["rows"][0]["type"], "exon_junction");
    assert_eq!(second["rows"][0]["location"], "2L:13285825..13285952(+)");
    assert_eq!(second["rows"][1]["symbol"], "P{Yp1-scs<lacZ}");

    assert_eq!(second["next_offset"], 4);
    args["offset"] = second["next_offset"].clone();
    let last = call(&c, "batch_download", args).await;
    let mut updated = rows[1].clone();
    updated["input"] = json!("FBtr0006518");
    updated["status"] = json!("updated");
    assert_eq!(last["rows"], json!([rows[0].clone(), updated]));
    assert!(last["next_offset"].is_null());
}

#[tokio::test]
async fn tsv_format_and_list_options() {
    let c = client().await;
    let s = call(&c, "batch_download", json!({"ids": ["FBgn0004647"], "fields": ["symbol", "annotation_id", "go_biological_process"], "format": "tsv"})).await;
    let tsv = s["tsv"].as_str().unwrap();
    assert!(tsv.starts_with("input\tid\tsymbol\tannotation_id\tgo_biological_process\n"));
    assert!(tsv.contains("\tN\tCG3936\t"));
    assert!(
        s.get("rows").is_none(),
        "tsv mode returns only the text block"
    );
    assert_eq!(s["row_count"], 1);
    let o = call(
        &c,
        "batch_download",
        json!({"ids": [], "fields": [], "list_options": true}),
    )
    .await;
    assert!(
        o["fields"]["gene"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "human_orthologs")
    );
    assert!(
        o["fields"]["any"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "symbol")
    );
}

#[tokio::test]
async fn website_batch_fields_across_tsv_pages() {
    let c = client().await;
    // FB2026_03 Batch Download report fields FBID_KEY, SYMBOL, NAME and ANNOTATION_SYMBOL.
    let mut args = json!({
        "ids": ["FBgn0004647", "FBgn0000490", "FBgn0004647"],
        "fields": ["symbol", "name", "annotation_id"],
        "format": "tsv",
        "limit": 2
    });
    let first = call(&c, "batch_download", args.clone()).await;
    assert_eq!(
        first["tsv"].as_str().unwrap().lines().collect::<Vec<_>>(),
        [
            "input\tid\tsymbol\tname\tannotation_id",
            "FBgn0004647\tFBgn0004647\tN\tNotch\tCG3936",
            "FBgn0000490\tFBgn0000490\tdpp\tdecapentaplegic\tCG9885",
        ]
    );
    assert_eq!(first["next_offset"], 2);
    assert_eq!(first["total"], 3);
    args["offset"] = first["next_offset"].clone();
    let last = call(&c, "batch_download", args).await;
    assert_eq!(
        last["tsv"].as_str().unwrap().lines().collect::<Vec<_>>(),
        [
            "input\tid\tsymbol\tname\tannotation_id",
            "FBgn0004647\tFBgn0004647\tN\tNotch\tCG3936",
        ]
    );
    assert!(last["next_offset"].is_null());
    assert_eq!(last["total"], 3);
}

#[tokio::test]
async fn unknown_field_and_unknown_id() {
    let c = client().await;
    let r = call_raw(
        &c,
        "batch_download",
        json!({"ids": ["FBgn0004647"], "fields": ["nope"]}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
    let s = call(
        &c,
        "batch_download",
        json!({"ids": ["FBgn9999999"], "fields": ["symbol"]}),
    )
    .await;
    assert_eq!(s["rows"][0]["status"], "unknown");
    assert!(s["rows"][0]["symbol"].is_null());
}

/// Review focus 2: 500 IDs with eight fields, two of them multi-valued, complete inside the heavy transaction.
/// Measured on FB2026_02 (chado-mcp-dev, 500 genes from FBgn0004600): this set is about 183 KB; adding `references`
/// instead of `annotation_id` is 344 KB and is refused with limit_exceeded.
#[tokio::test]
async fn five_hundred_ids() {
    let c = client().await;
    let ids: Vec<String> = (4600..5100).map(|i| format!("FBgn{i:07}")).collect();
    let s = call(&c, "batch_download", json!({"ids": ids, "fields": ["symbol", "name", "species", "type", "location", "synonyms", "alleles", "annotation_id"], "limit": 500})).await;
    assert_eq!(
        s["rows"].as_array().unwrap().len(),
        500,
        "one row per input, known or not"
    );
    assert_eq!(s["truncated"], false);
    assert!(
        s["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == "FBgn0004647" && r["symbol"] == "N")
    );
    if support::full_db() {
        // 365 of these 500 IDs are current on FB2026_02; the rest are secondary or unknown.
        assert!(
            s["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| r["status"] == "current")
                .count()
                > 300
        );
    }
}

/// All 27 fields for 500 genes exceeds MAX_JSON_BYTES in one page; batch_download pages cleanly
/// under the byte budget instead of failing or returning half a row.
#[tokio::test]
async fn over_cap_pages_cleanly_under_byte_limit() {
    let c = client().await;
    let ids: Vec<String> = (4600..5100).map(|i| format!("FBgn{i:07}")).collect();
    let fields: Vec<&str> = flybase_mcp::tools::batch::FIELDS
        .iter()
        .map(|f| f.0)
        .collect();
    let s = call(
        &c,
        "batch_download",
        json!({"ids": ids, "fields": fields, "limit": 500}),
    )
    .await;
    let count = s["rows"].as_array().unwrap().len();
    assert!(
        count > 0 && count < 500,
        "expected shrunk page, got {count}"
    );
    assert_eq!(s["next_offset"], count);
    assert_eq!(s["truncated"], false);
}

/// A split ID has no single current ID: its row has a null id, status split, and the targets in `note`.
#[tokio::test]
async fn split_id_has_null_id_and_lists_targets() {
    let c = client().await;
    // Each database has its own split genes; FBgn0000165 -> FBgn0261374|FBgn0283437 on FB2026_02.
    let (input, first_target) = if support::full_db() {
        ("FBgn0000165", "FBgn0261374")
    } else {
        ("FBgn0003077", "FBgn0004860")
    };
    let s = call(
        &c,
        "batch_download",
        json!({"ids": [input], "fields": ["symbol"]}),
    )
    .await;
    let r = &s["rows"][0];
    assert_eq!(r["status"], "split");
    assert!(r["id"].is_null());
    assert!(r["symbol"].is_null());
    assert!(r["note"].as_str().unwrap().contains(first_target));
}

#[tokio::test]
async fn fifty_thousand_ids_can_be_downloaded_in_order() {
    let c = client().await;
    let mut ids: Vec<String> = (0..50_000).map(|i| format!("FBgn{i:07}")).collect();
    // Include a duplicate across a page boundary.
    ids[998] = "FBgn0000311".into(); // Secondary ID for Notch.
    ids[999] = "FBgn0004647".into();
    ids[1000] = ids[999].clone();
    ids[1001] = "FBgn9999999".into(); // Unknown ID still gets a row.
    let mut args = json!({"ids": ids, "fields": ["symbol"], "format": "tsv", "limit": 1000});
    let mut seen = 0;
    loop {
        let page = call(&c, "batch_download", args.clone()).await;
        assert_eq!(page["offset"], seen);
        assert_eq!(page["total"], ids.len());
        assert_eq!(page["truncated"], false);
        let mut lines = page["tsv"].as_str().unwrap().lines();
        assert_eq!(lines.next(), Some("input\tid\tsymbol"));
        let start = seen;
        for line in lines {
            match seen {
                998 => assert_eq!(line, "FBgn0000311\tFBgn0004647\tN"),
                999 | 1000 => assert_eq!(line, "FBgn0004647\tFBgn0004647\tN"),
                1001 => assert_eq!(line, "FBgn9999999\t\t"),
                _ => assert_eq!(line.split('\t').next(), Some(ids[seen].as_str())),
            }
            seen += 1;
        }
        assert_eq!(seen - start, 1000);
        assert_eq!(page["row_count"], seen - start);
        if page["next_offset"].is_null() {
            break;
        }
        assert_eq!(page["next_offset"], seen);
        args["offset"] = page["next_offset"].clone();
    }
    assert_eq!(seen, ids.len());
    ids.push("FBgn0000000".into());
    let r = call_raw(
        &c,
        "batch_download",
        json!({"ids": ids, "fields": ["symbol"]}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "limit_exceeded");
}

#[tokio::test]
async fn wide_json_pages_resume_at_first_unreturned_input() {
    let c = client().await;
    let ids: Vec<String> = (0..501).map(|i| format!("FBgn{i:07}")).collect();
    let fields: Vec<_> = flybase_mcp::tools::batch::FIELDS
        .iter()
        .map(|f| f.0)
        .collect();
    let mut args = json!({"ids": ids, "fields": fields});
    let page = call(&c, "batch_download", args.clone()).await;
    let count = page["rows"].as_array().unwrap().len();
    assert!(count > 0 && count < ids.len());
    assert_eq!(page["next_offset"], count);
    assert_eq!(page["truncated"], false);
    args["offset"] = json!(count);
    args["limit"] = json!(1);
    let next = call(&c, "batch_download", args).await;
    assert_eq!(next["rows"].as_array().unwrap().len(), 1);
    assert_eq!(next["rows"][0]["input"], ids[count]);
}

#[tokio::test]
async fn website_field_arguments_are_scoped_to_the_website_mode() {
    let c = client().await;
    for args in [
        json!({"record_class": "FBrf", "list_options": true}),
        json!({"mode": "precomputed_files", "value_offset": 0}),
    ] {
        let error = call_raw(&c, "batch_download", args).await.unwrap();
        assert_eq!(error.is_error, Some(true));
        assert_eq!(error.json()["error"], "invalid_input");
    }
}

#[tokio::test]
async fn website_construct_aliases_validate_mixed_ids_before_export() {
    let mut cfg = support::test_config();
    cfg.release = "FB2026_04".to_owned();
    let base = support::server::start(cfg);
    let c = support::server::client_at(&base).await;
    for class in ["FBmc", "FBms"] {
        for (ids, invalid_arg) in [
            (vec!["FBtp0010841", "FBmc0002975", "FBms0000011"], "fields"),
            (vec!["FBgn0000001"], "ids"),
        ] {
            let args =
                json!({"mode": "website_fields", "record_class": class, "ids": ids, "fields": []});
            let result = call_raw(&c, "batch_download", args).await.unwrap();
            assert_eq!(result.is_error, Some(true));
            let payload = result.json();
            assert_eq!(payload["error"], "invalid_input");
            assert!(
                payload["message"]
                    .as_str()
                    .unwrap()
                    .starts_with(&format!("batch_download: invalid {invalid_arg}:"))
            );
        }
    }
}
