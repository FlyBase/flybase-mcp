mod support;
use serde_json::json;
use support::server::CallResultExt;
use support::server::{call, call_raw, client};

#[tokio::test]
async fn gene_default_sections() {
    let c = client().await;
    let s = call(&c, "get_report", json!({"id": "FBgn0004647"})).await;
    assert_eq!(s["type"], "gene");
    let sec = &s["sections"];
    assert!(sec.get("expression").is_none());
    assert_eq!(sec["identity"]["symbol"], "N");
    assert_eq!(sec["identity"]["name"], "Notch");
    assert_eq!(sec["identity"]["gene_type"], "protein_coding_gene");
    assert_eq!(sec["location"]["chromosome"], "X");
    assert_eq!(sec["location"]["strand"], 1);
    assert_eq!(sec["location"]["start"], 3134870);
    assert_eq!(sec["location"]["end"], 3172221);
    assert_eq!(
        sec["go_summary"]["biological_process"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    assert!(
        sec["go_summary"]["totals"]["biological_process"]
            .as_u64()
            .unwrap()
            > 5
    );
    assert!(sec["stock_count"].as_u64().unwrap() > 0);
    assert!(
        sec["phenotype_summary"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["phenotype"] != "unspecified")
    );
    assert_eq!(
        s["links"]["report"],
        "https://flybase.org/reports/FBgn0004647"
    );
    assert!(s["links"]["jbrowse"].as_str().unwrap().contains("loc=X:"));
}

#[tokio::test]
async fn gene_phenotype_summary_matches_base_chado_tables() {
    let c = client().await;
    let s = call(
        &c,
        "get_report",
        json!({"id": "FBgn0004647", "sections": ["phenotype_summary"], "limit_per_section": 10}),
    )
    .await;
    let items: Vec<(String, Option<String>, i64)> = s["sections"]["phenotype_summary"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            (
                i["phenotype"].as_str().unwrap().to_owned(),
                i.get("term_id").and_then(|v| v.as_str()).map(str::to_owned),
                i["allele_count"].as_i64().unwrap(),
            )
        })
        .collect();
    assert!(!items.is_empty());

    let (db, conn) =
        tokio_postgres::connect(&support::test_config().chado_url, tokio_postgres::NoTls)
            .await
            .unwrap();
    tokio::spawn(conn);
    let expected: Vec<(String, Option<String>, i64)> = db
        .query(
            "with ph as (
               select a.feature_id as allele_id,
                      case when obs.name = 'unspecified' then cval.cvterm_id else obs.cvterm_id end as term_id
               from feature g
               join feature_relationship ar on ar.object_id = g.feature_id
               join cvterm art on art.cvterm_id = ar.type_id and art.name = 'alleleof'
               join feature a on a.feature_id = ar.subject_id and a.is_obsolete = false
               join feature_genotype fg on fg.feature_id = a.feature_id
               join genotype gt on gt.genotype_id = fg.genotype_id and gt.uniquename not like 'OBSOLETE%'
               join phenstatement ps on ps.genotype_id = fg.genotype_id
               join phenotype p on p.phenotype_id = ps.phenotype_id
               left join cvterm obs on obs.cvterm_id = p.observable_id
               left join cvterm cval on cval.cvterm_id = p.cvalue_id
               where g.uniquename = 'FBgn0004647'
             )
             select t.name as term,
                    (select db.name || ':' || d.accession from dbxref d join db on db.db_id = d.db_id where d.dbxref_id = t.dbxref_id) as term_id,
                    count(distinct ph.allele_id) as allele_count
             from ph join cvterm t on t.cvterm_id = ph.term_id
             where t.name <> 'unspecified'
             group by t.name, t.dbxref_id
             order by allele_count desc, t.name, term_id
             limit 10",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    assert_eq!(items, expected);
}

#[tokio::test]
async fn full_gene_go_preserves_negation_and_source() {
    let c = client().await;
    let report = call(
        &c,
        "get_report",
        json!({"id": "FBgn0004647", "sections": ["go_full", "go_summary"], "limit_per_section": 100}),
    )
    .await;
    let full = report["sections"]["go_full"]["biological_process"]
        .as_array()
        .unwrap();
    assert!(full.iter().any(|row| row["term_id"] == "GO:0007615"
        && row["negated"] == true
        && row["qualifier"] == "NOT|involved_in"
        && row["reference_id"] == "FBrf0179219"));
    assert!(full.iter().any(|row| row["term_id"] == "GO:0007219"
        && row["negated"] == false
        && row["qualifier"] == "involved_in"));
    let summary = report["sections"]["go_summary"]["biological_process"]
        .as_array()
        .unwrap();
    let notch_signaling = summary
        .iter()
        .find(|row| row["term_id"] == "GO:0007219")
        .expect("GO:0007219 in go_summary");
    assert_eq!(notch_signaling["evidence"], "IMP");
    assert!(summary.iter().all(|row| row["term_id"] != "GO:0007615"));
}

#[tokio::test]
async fn gene_snapshot_for_white() {
    let c = client().await;
    let s = call(
        &c,
        "get_report",
        json!({"id": "FBgn0003996", "sections": ["snapshot"]}),
    )
    .await;
    assert!(s["sections"]["snapshot"]["text"].as_str().unwrap().len() > 50);
}

#[tokio::test]
async fn gene_optional_sections_and_limit() {
    let c = client().await;
    let s = call(
        &c,
        "get_report",
        json!({"id": "FBgn0004647", "sections": ["alleles", "transcripts"], "limit_per_section": 3}),
    )
    .await;
    assert_eq!(
        s["sections"]["alleles"]["items"].as_array().unwrap().len(),
        3
    );
    assert_eq!(s["sections"]["alleles"]["has_more"], true);
    assert_eq!(s["sections"]["alleles"]["next_offset"], 3);
    assert!(s["sections"].get("identity").is_none());
    assert!(
        s["sections"]["transcripts"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"] == "FBtr0070507")
    );
}

#[tokio::test]
async fn list_options_returns_sections_only() {
    let c = client().await;
    let s = call(
        &c,
        "get_report",
        json!({"id": "FBgn0004647", "list_options": true}),
    )
    .await;
    assert!(
        s["default_sections"]
            .as_array()
            .unwrap()
            .contains(&json!("identity"))
    );
    assert!(
        s["optional_sections"]
            .as_array()
            .unwrap()
            .contains(&json!("alleles"))
    );
    assert!(s.get("sections").is_none());
}

#[tokio::test]
async fn unknown_section_is_invalid_input() {
    let c = client().await;
    let r = call_raw(
        &c,
        "get_report",
        json!({"id": "FBgn0004647", "sections": ["nope"]}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
}

#[tokio::test]
async fn secondary_id_redirects() {
    let c = client().await;
    let s = call(
        &c,
        "get_report",
        json!({"id": "FBgn0000311", "sections": ["identity"]}),
    )
    .await;
    assert_eq!(s["id"], "FBgn0004647");
    assert_eq!(s["resolved_from"], "FBgn0000311");
}

#[tokio::test]
async fn lowercase_id_prefix_is_accepted() {
    let c = client().await;
    let s = call(
        &c,
        "get_report",
        json!({"id": "fbgn0004647", "sections": ["identity"]}),
    )
    .await;
    assert_eq!(s["type"], "gene");
    assert_eq!(s["sections"]["identity"]["symbol"], "N");
}

/// A stock carrying two alleles of the gene counts once (Plan 1 deferred minor): 164 distinct stocks against a
/// per-allele sum of 165 on the full database. The fixture copies gene.allele and gene.allele_stock whole from the
/// current public release, where Notch has one allele and one stock fewer, so there the report is checked against
/// the database's own distinct count and the sum must still exceed it by the one double-counted stock.
#[tokio::test]
async fn gene_stock_count_is_distinct_stocks() {
    let c = client().await;
    let s = call(
        &c,
        "get_report",
        json!({"id": "FBgn0004647", "sections": ["stock_count"]}),
    )
    .await;
    let (db, conn) =
        tokio_postgres::connect(&support::test_config().chado_url, tokio_postgres::NoTls)
            .await
            .unwrap();
    tokio::spawn(conn);
    let sum: i64 = db
        .query_one("select coalesce(sum(a.stocks_count), 0)::bigint from gene.allele a join feature g on g.feature_id = a.gene_id where g.uniquename = 'FBgn0004647'", &[])
        .await
        .unwrap()
        .get(0);
    let distinct: i64 = db
        .query_one("select count(distinct s.fbst_id)::bigint from gene.allele a join feature g on g.feature_id = a.gene_id join gene.allele_stock s on s.allele_id = a.id where g.uniquename = 'FBgn0004647'", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(s["sections"]["stock_count"], distinct);
    assert_eq!(
        sum,
        distinct + 1,
        "the Plan 1 per-allele sum double-counts one stock"
    );
    if support::full_db() {
        assert_eq!(distinct, 164);
        assert_eq!(sum, 165);
    }
}

/// Compare the concatenated reference pages with the unpaged bibliography from the
/// same fixture. This detects skipped, duplicated and out-of-order publications.
#[tokio::test]
async fn reference_pages_cover_the_database_list() {
    let c = client().await;
    let (db, connection) =
        tokio_postgres::connect(&support::test_config().chado_url, tokio_postgres::NoTls)
            .await
            .unwrap();
    tokio::spawn(connection);
    let expected: Vec<String> = db
        .query(
            "select p.uniquename from feature f cross join lateral mcp.feature_publications(f.feature_id,true) refs
         join pub p on p.pub_id=refs.pub_id where f.uniquename = $1
         order by p.pyear desc nulls last, p.uniquename",
            &[&"FBgn0004647"],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(expected.len() > 100);
    let mut ids = Vec::new();
    let mut args = json!({"id":"FBgn0004647","sections":["references"],"limit_per_section":100});
    loop {
        let response = call(&c, "get_report", args.clone()).await;
        let page = &response["sections"]["references"];
        let items = page["items"].as_array().unwrap();
        for item in items {
            if item["id"] == "FBrf0056686" {
                assert_eq!(item["is_obsolete"], true);
            } else if item["id"] == "FBrf0217757" {
                assert!(!item["is_obsolete"].as_bool().unwrap_or(false));
            }
        }
        ids.extend(
            items
                .iter()
                .map(|item| item["id"].as_str().unwrap().to_owned()),
        );
        if page["has_more"] == false {
            assert_eq!(page.get("next_offset"), Some(&serde_json::Value::Null));
            break;
        }
        assert_eq!(items.len(), 100);
        assert_eq!(page["next_offset"], ids.len());
        assert!(ids.len() < expected.len());
        args["offset"] = page["next_offset"].clone();
    }
    assert_eq!(ids, expected);
    assert!(ids.iter().all(|id| id.starts_with("FBrf")));
    let batch = call(
        &c,
        "batch_download",
        json!({"ids":["FBgn0004647"], "fields":["references", "pubmed_ids"]}),
    )
    .await;
    let mut sorted = expected.clone();
    sorted.sort();
    if !support::full_db() {
        // Frozen FB2026_03 fixture oracle. The full development restore uses an older release.
        // Independent FB2026_03 Notch report, one distinct publication ID per line.
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(format!("{}\n", sorted.join("\n")));
        assert_eq!(
            format!("{digest:x}"),
            "bb3941ba711206289fc90cfd345a225279cc4c1a3076752b7287f2cdc1d0f7c0"
        );
        assert!(!ids.iter().any(|id| id == "FBrf0213040"));
    }
    let pmids: Vec<String> = db
        .query(
            "select distinct d.accession from pub p join pub_dbxref pd using(pub_id)
         join dbxref d using(dbxref_id) join db using(db_id)
         where lower(db.name)='pubmed' and p.uniquename=any($1) order by d.accession",
            &[&sorted],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(
        batch["rows"][0]["pubmed_ids"],
        format!("{} (+{} more)", pmids[..50].join("|"), pmids.len() - 50)
    );
    let preview = format!("{} (+{} more)", sorted[..50].join("|"), sorted.len() - 50);
    assert_eq!(batch["rows"][0]["references"], preview);

    args["sections"] = json!(["references", "identity"]);
    let invalid = call_raw(&c, "get_report", args).await.unwrap();
    assert_eq!(invalid.json()["error"], "invalid_input");
}

#[tokio::test]
async fn allele_pages_preserve_existing_order_and_finish() {
    let c = client().await;
    let (db, connection) =
        tokio_postgres::connect(&support::test_config().chado_url, tokio_postgres::NoTls)
            .await
            .unwrap();
    tokio::spawn(connection);
    let id = "FBgn0004647";
    let expected: Vec<(String, bool, bool)> = db
        .query(
            "select a.fbal_id, a.is_alleleof, a.gene_is_regulatory_region
             from gene.allele a join feature g on g.feature_id = a.gene_id
             where g.uniquename = $1 order by a.paper_count desc nulls last, a.fbal_id, a.id",
            &[&id],
        )
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.get::<_, String>(0),
                row.get::<_, Option<bool>>(1).unwrap_or(false),
                row.get::<_, Option<bool>>(2).unwrap_or(false),
            )
        })
        .collect();
    assert!(expected.len() > 100);

    for limit in [37, 100] {
        let mut args = json!({"id":id,"sections":["alleles"],"limit_per_section":limit});
        for (index, chunk) in expected.chunks(limit).enumerate() {
            let response = call(&c, "get_report", args.clone()).await;
            let page = &response["sections"]["alleles"];
            let items = page["items"].as_array().unwrap();
            let rows: Vec<_> = items
                .iter()
                .map(|item| {
                    (
                        item["id"].as_str().unwrap().to_owned(),
                        item["is_alleleof"].as_bool().unwrap_or(false),
                        item["gene_is_regulatory_region"].as_bool().unwrap_or(false),
                    )
                })
                .collect();
            assert_eq!(rows, chunk);
            assert_eq!(page["count_shown"], chunk.len());
            let next = index * limit + chunk.len();
            let has_more = next < expected.len();
            assert_eq!(page["has_more"], has_more);
            assert_eq!(page["next_offset"], json!(has_more.then_some(next)));
            args["offset"] = page["next_offset"].clone();
        }
    }

    if !support::full_db() {
        let allele = "FBal0033811";
        let index = expected.iter().position(|row| row.0 == allele).unwrap();
        assert_eq!(expected[index + 1].0, allele);
        let mut roles = Vec::new();
        for offset in [index, index + 1] {
            let response = call(
                &c,
                "get_report",
                json!({"id":id,"sections":["alleles"],"limit_per_section":1,"offset":offset}),
            )
            .await;
            let page = &response["sections"]["alleles"];
            let row = &page["items"][0];
            assert_eq!(row["id"], allele);
            assert_eq!(page["next_offset"], offset + 1);
            roles.push((
                row["is_alleleof"].as_bool().unwrap_or(false),
                row["gene_is_regulatory_region"].as_bool().unwrap_or(false),
            ));
        }
        roles.sort_unstable();
        assert_eq!(roles, vec![(false, true), (true, false)]);
    }

    let response = call(
        &c,
        "get_report",
        json!({"id":id,"sections":["alleles"],"offset":expected.len()}),
    )
    .await;
    assert_eq!(
        response["sections"]["alleles"],
        json!({"items":[],"count_shown":0,"has_more":false,"next_offset":null})
    );
}

#[tokio::test]
async fn curated_expression_preserves_cited_rows_through_report_paging() {
    let path =
        std::env::temp_dir().join(format!("expression-{:032x}.sqlite", rand::random::<u128>()));
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE metadata(key TEXT PRIMARY KEY, value TEXT);
        INSERT INTO metadata VALUES ('release','FB_TEST'), ('schema_version','1'), ('complete','true');
        CREATE TABLE genes(gene_id TEXT PRIMARY KEY);
        INSERT INTO genes VALUES ('FBgn0004647'), ('FBgn0003996');
        CREATE TABLE expression(gene_id TEXT, ordinal INTEGER, row_json TEXT,
                                PRIMARY KEY(gene_id, ordinal)) WITHOUT ROWID;").unwrap();
    let source = json!({"id":"FBrf0217757","label":"Soplop et al."});
    let observation = json!({"category":"polypeptide","kind":"observation","assay":"immunolocalization",
        "stage":{"text":"embryonic stage 16","links":[]},
        "anatomy":{"text":"hindgut boundary cell","links":[{"id":"FBbt:00047162","label":"hindgut boundary cell"}]},
        "references":[source]});
    let rows = [
        json!({"category":"transcript","kind":"description","value":{"text":"x".repeat(135_000),"links":[]},"references":[source]}),
        observation,
        json!({"category":"reporter","kind":"observation","reporters":[{"id":"FBti0143903","label":"reporter"}],
            "stage":{"text":"","links":[]},"anatomy":{"text":"y".repeat(135_000),"links":[]},"references":[source]}),
    ];
    for (ordinal, record) in rows.iter().enumerate() {
        db.execute(
            "INSERT INTO expression VALUES ('FBgn0004647',?1,?2)",
            rusqlite::params![ordinal as i64, record.to_string()],
        )
        .unwrap();
    }
    drop(db);
    let mut cfg = support::test_config();
    cfg.curated_expression_path = Some(path.clone());
    let mut mismatched = cfg.clone();
    mismatched.release = "OTHER".into();
    let chado = flybase_mcp::backends::chado::Chado::connect(&mismatched)
        .await
        .unwrap();
    let error = flybase_mcp::server::app(&mismatched, chado).err().unwrap();
    assert!(
        error
            .to_string()
            .contains("incompatible curated expression release")
    );

    let c = support::server::client_at(&support::server::start(cfg)).await;
    let args = |id, offset| json!({"id":id, "sections":["expression"], "limit_per_section":100, "offset":offset});
    let first = call(&c, "get_report", args("FBgn0000311", 0)).await;
    assert_eq!(first["id"], "FBgn0004647");
    assert_eq!(first["resolved_from"], "FBgn0000311");
    let page = &first["sections"]["expression"];
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["category"], "transcript");
    assert_eq!(items[0]["kind"], "description");
    assert_eq!(items[0]["value"]["text"], "x".repeat(135_000));
    assert_eq!(items[0]["references"], json!([source]));
    assert_eq!(items[1]["category"], "polypeptide");
    assert_eq!(items[1]["assay"], "immunolocalization");
    assert_eq!(items[1]["stage"]["text"], "embryonic stage 16");
    assert_eq!(items[1]["anatomy"]["text"], "hindgut boundary cell");
    assert_eq!(items[1]["anatomy"]["ids"], json!(["FBbt:00047162"]));
    assert_eq!(items[1]["references"], json!([source]));
    assert_eq!(page["next_offset"], 2);
    assert_eq!(page["has_more"], true);
    let last = call(&c, "get_report", args("FBgn0004647", 2)).await;
    let last_items = last["sections"]["expression"]["items"].as_array().unwrap();
    assert_eq!(last_items.len(), 1);
    assert_eq!(last_items[0]["category"], "reporter");
    assert_eq!(
        last_items[0]["reporters"],
        json!([{"id":"FBti0143903","label":"reporter"}])
    );
    assert_eq!(last_items[0]["anatomy"]["text"], "y".repeat(135_000));
    assert_eq!(last_items[0]["references"], json!([source]));
    assert_eq!(
        last["sections"]["expression"]["next_offset"],
        serde_json::Value::Null
    );
    let empty = call(&c, "get_report", args("FBgn0003996", 0)).await;
    assert_eq!(
        empty["sections"]["expression"],
        json!({"items":[],"count_shown":0,"has_more":false,"next_offset":null})
    );
    let absent = call(&c, "get_report", args("FBgn0000490", 0)).await;
    assert_eq!(absent["section_errors"], json!(["expression"]));
    assert_eq!(
        absent["sections"]["expression"]["error"],
        "backend_unavailable"
    );
    let unconfigured = client().await;
    let mixed = call(
        &unconfigured,
        "get_report",
        json!({"id":"FBgn0004647","sections":["expression","identity"]}),
    )
    .await;
    assert_eq!(
        mixed["sections"]["expression"]["error"],
        "backend_unavailable"
    );
    assert_eq!(mixed["sections"]["identity"]["symbol"], "N");
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn expression_sections_distinguish_unconfigured_indexes_from_an_empty_score() {
    let c = client().await;
    let result = call(
        &c,
        "get_report",
        json!({
            "id": "FBgn0004647",
            "sections":["flyatlas2", "expression_ribbon_stages", "testis_specificity", "identity"]
        }),
    )
    .await;
    let sections = &result["sections"];
    assert_eq!(sections["identity"]["symbol"], "N");
    for name in ["flyatlas2", "expression_ribbon_stages"] {
        assert_eq!(sections[name]["error"], "backend_unavailable");
    }
    let score = sections.get("testis_specificity").unwrap();
    if support::full_db() {
        assert_eq!(score["score"], -0.5);
        assert_eq!(score["reference_id"], "FBrf0240104");
        assert_eq!(score["library_id"], "FBlc0006183");
    } else {
        // The CI fixture contains no testis-specificity assay for Notch.
        assert!(score.is_null());
    }
}

#[tokio::test]
async fn representative_publications_report_preserves_zero_and_ranks() {
    let mut cfg = support::test_config();
    let path = std::env::temp_dir().join(format!("papers-{:032x}.json", rand::random::<u128>()));
    // Synthetic fixture exercises both populated and explicitly empty bibliographies.
    std::fs::write(
        &path,
        json!({"release":"FB_TEST","gene_count":2,
        "genes":{"FBgn0004647":["FBrf0040773","FBrf0089450"],"FBgn0003996":[]}})
        .to_string(),
    )
    .unwrap();
    cfg.representative_publications_path = Some(path.clone());
    let base = support::server::start(cfg);
    std::fs::remove_file(path).unwrap();
    let client = support::server::client_at(&base).await;
    let section = "representative_publications";
    let options = call(
        &client,
        "get_report",
        json!({"id":"FBgn0004647","list_options":true}),
    )
    .await;
    assert!(
        options["pageable_sections"]
            .as_array()
            .unwrap()
            .contains(&json!(section))
    );
    let page = call(
        &client,
        "get_report",
        json!({"id":"FBgn0004647","sections":[section],"limit_per_section":1,"offset":1}),
    )
    .await;
    assert_eq!(page["sections"][section]["items"][0]["id"], "FBrf0089450");
    assert_eq!(page["sections"][section]["items"][0]["rank"], 2);
    let empty = call(
        &client,
        "get_report",
        json!({"id":"FBgn0003996","sections":[section]}),
    )
    .await;
    assert_eq!(empty["sections"][section]["total"], 0);
    let missing = call(
        &support::server::client().await,
        "get_report",
        json!({"id":"FBgn0004647","sections":[section]}),
    )
    .await;
    assert_eq!(missing["section_errors"], json!([section]));
}

#[tokio::test]
async fn genetic_toolkit_keeps_overlapping_categories_and_stockless_ties() {
    let client = client().await;
    let args = |offset, limit| {
        json!({
            "id":"FBgn0004647", "sections":["genetic_toolkit"], "offset":offset, "limit_per_section":limit
        })
    };
    let result = call(&client, "get_report", args(0, 100)).await;
    let page = &result["sections"]["genetic_toolkit"];
    let categories = page["categories"].as_array().unwrap();
    let counts: Vec<_> = categories
        .iter()
        .map(|c| c["members"].as_u64().unwrap())
        .collect();
    assert_eq!(counts, [29, 9, 7, 27, 2, 1, 7]);
    assert_eq!(categories[2]["top_ranked"], 2);
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 82);
    let winners: Vec<_> = items
        .iter()
        .filter(|v| v["category"] == categories[2]["category"] && v["usage_rank"] == 1)
        .collect();
    assert_eq!(winners.len(), 2);
    assert_eq!(winners[0]["allele_id"], "FBal0355290");
    assert_eq!(winners[1]["allele_id"], "FBal0358358");
    assert!(
        winners
            .iter()
            .all(|v| v["papers"] == 3 && v["stocks"] == 0 && v["publications"] == 3)
    );
    let boundary = call(&client, "get_report", args(37, 2)).await;
    let small = &boundary["sections"]["genetic_toolkit"];
    assert_eq!(small["items"], json!(items[37..39]));
    assert_eq!(small["next_offset"], 39);
    let tail = call(&client, "get_report", args(82, 1)).await;
    let empty = &tail["sections"]["genetic_toolkit"];
    assert_eq!(empty["items"], json!([]));
    assert!(empty["next_offset"].is_null());
    assert_eq!(empty["categories"], page["categories"]);
}
