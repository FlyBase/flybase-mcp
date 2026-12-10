mod support;
use serde_json::json;
use support::server::CallResultExt;
use support::server::{call, call_raw, client};

/// Review focus 5.
#[tokio::test]
async fn human_orthologs_carry_scores() {
    let c = client().await;
    let s = call(
        &c,
        "get_orthologs",
        json!({"id": "FBgn0004647", "species": ["Hsap"], "min_score": 9, "include_methods": true}),
    )
    .await;
    assert_eq!(s["query"]["symbol"], "N");
    let o = s["orthologs"].as_array().unwrap();
    let syms: Vec<&str> = o.iter().map(|x| x["symbol"].as_str().unwrap()).collect();
    assert_eq!(syms, vec!["Hsap\\NOTCH1", "Hsap\\NOTCH2", "Hsap\\NOTCH3"]);
    // Sorted by score descending and filtered by min_score; the exact DIOPT score drifts with releases.
    assert!(o[0]["score"].as_u64().unwrap() >= 9);
    assert!(
        o.windows(2)
            .all(|w| w[0]["score"].as_u64() >= w[1]["score"].as_u64())
    );
    if support::full_db() {
        assert_eq!(o[0]["score"], 11); // FB2026_02
    }
    assert_eq!(o[0]["best_score"], true);
    assert_eq!(o[0]["best_score_rev"], true);
    assert_eq!(o[0]["hgnc_id"], "HGNC:7881");
    assert!(
        o[0]["methods"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "OrthoDB")
    );
    assert!(o[0].get("link").is_none());
    assert!(s["diopt_file_loaded"].is_boolean());
}

#[tokio::test]
async fn non_melanogaster_query_keeps_its_own_species() {
    let c = client().await;
    for min_score in [None, Some(100)] {
        let result = call(
            &c,
            "get_orthologs",
            json!({"id": "FBgn0012846", "species": ["Dmel"], "min_score": min_score}),
        )
        .await;
        assert_eq!(result["query"]["species"], "Dsim");
        let hits = result["orthologs"].as_array().unwrap();
        if min_score.is_none() {
            assert!(
                hits.iter()
                    .any(|h| h["id"] == "FBgn0004647" && h["species"] == "Dmel")
            );
        } else {
            assert!(hits.is_empty());
        }
    }
}

#[tokio::test]
async fn all_species_and_best_only() {
    let c = client().await;
    // Sorted by score descending, so the score-less Drosophila pairs come last: ask for the full list.
    let s = call(
        &c,
        "get_orthologs",
        json!({"id": "FBgn0004647", "limit": 1000}),
    )
    .await;
    assert_eq!(s["count"], s["orthologs"].as_array().unwrap().len());
    assert_eq!(s["has_more"], false);
    let o = s["orthologs"].as_array().unwrap();
    assert!(o.iter().any(|x| x["species"] == "Mmus"));
    assert!(
        o.iter()
            .any(|x| x["species"] == "Dsim" && x["score"].is_null())
    );
    let b = call(
        &c,
        "get_orthologs",
        json!({"id": "FBgn0004647", "best_only": true, "limit": 100}),
    )
    .await;
    assert!(
        b["orthologs"]
            .as_array()
            .unwrap()
            .iter()
            .all(|x| x["best_score"] == true || x["best_score_rev"] == true)
    );
    assert!(b["count"].as_u64().unwrap() < s["count"].as_u64().unwrap());
}

#[tokio::test]
async fn human_gene_query_by_symbol_and_hgnc() {
    let c = client().await;
    for q in ["NOTCH1", "HGNC:7881", "notch1", "hgnc:7881"] {
        let s = call(&c, "get_orthologs", json!({"id": q})).await;
        assert_eq!(s["query"]["id"], "FBog0000245780", "{q}");
        assert_eq!(s["query"]["species"], "Hsap");
        let n = s["orthologs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == "FBgn0004647")
            .expect("Notch");
        assert!(n["score"].as_u64().unwrap() >= 1, "{q}");
        if support::full_db() {
            assert_eq!(n["score"], 11, "{q}"); // FB2026_02
        }
    }
}

#[tokio::test]
async fn human_ortholog_lookup_uses_gene_features_when_transgenes_share_the_symbol() {
    let (db, connection) =
        tokio_postgres::connect(&support::test_config().chado_url, tokio_postgres::NoTls)
            .await
            .unwrap();
    tokio::spawn(connection);
    // A connection-private fixture exercises the runtime SQL without writing
    // to the shared test dataset.
    db.batch_execute(
        r#"
        create temp table organism(organism_id int, abbreviation text);
        create temp table feature(feature_id int, organism_id int, uniquename text, name text, is_obsolete bool);
        create temp table name_index(entity_id text, data_class text, species text, name text, name_kind text, is_current bool);
        create temp table db(db_id int, name text);
        create temp table dbxref(dbxref_id int, db_id int, accession text);
        create temp table feature_dbxref(feature_id int, dbxref_id int, is_current bool);
        insert into organism values (1, 'Hsap');
        insert into feature values
            (1, 1, 'FBgn0041208', 'Hsap\PAX6', false),
            (2, 1, 'FBog0000191162', 'Hsap\PAX6', false),
            (3, 1, 'FBog0000000001', 'Hsap\PAX6', true),
            (4, 1, 'FBgn0287270', 'Hsap\WNT1', false),
            (5, 1, 'FBog0000215326', 'Hsap\WNT1', false),
            (6, 1, 'FBgn0000001', 'Hsap\transgene-only', false);
        insert into name_index values
            ('FBgn0041208', 'gene', 'Hsap', 'Hsap\PAX6', 'symbol', true),
            ('FBog0000191162', 'ortholog', 'Hsap', 'Hsap\PAX6', 'symbol', true),
            ('FBog0000191162', 'ortholog', 'Hsap', 'Hsap\PAX6_ALT', 'symbol', true),
            ('FBog0000000001', 'ortholog', 'Hsap', 'Hsap\PAX6', 'symbol', true),
            ('FBgn0287270', 'gene', 'Hsap', 'Hsap\WNT1', 'symbol', true),
            ('FBog0000215326', 'ortholog', 'Hsap', 'Hsap\WNT1', 'symbol', true),
            ('FBgn0000001', 'gene', 'Hsap', 'Hsap\transgene-only', 'symbol', true);
        insert into db values (1, 'HGNC');
        insert into dbxref values (1, 1, '8620'), (2, 1, '12774');
        insert into feature_dbxref values (1, 1, true), (2, 1, true), (4, 2, true), (5, 2, true);
        "#,
    )
    .await
    .unwrap();
    let sql = include_str!("../sql/queries/orthologs/human_gene.sql");
    for (query, expected) in [
        ("pax6", "FBog0000191162"),
        ("8620", "FBog0000191162"),
        ("WNT1", "FBog0000215326"),
        ("12774", "FBog0000215326"),
    ] {
        let rows = db.query(sql, &[&query]).await.unwrap();
        let ids: Vec<&str> = rows.iter().map(|row| row.get("uniquename")).collect();
        assert_eq!(ids, [expected], "{query}");
    }
    for query in ["PAX6_ALT", "transgene-only", "no-such-human-gene"] {
        assert!(
            db.query(sql, &[&query]).await.unwrap().is_empty(),
            "{query}"
        );
    }
}

#[tokio::test]
async fn every_hsap_ortholog_feature_name_is_indexed_in_name_index() {
    support::server::ensure_db();
    let (db, connection) =
        tokio_postgres::connect(&support::test_config().chado_url, tokio_postgres::NoTls)
            .await
            .unwrap();
    tokio::spawn(connection);
    let row = db
        .query_one(
            r#"
            select
                count(*) as total,
                count(*) filter (
                    where not exists (
                        select 1
                        from mcp.name_index n
                        where n.entity_id = f.uniquename
                          and n.data_class = 'ortholog'
                          and n.species = 'Hsap'
                          and n.is_current = true
                          and n.name_kind = 'symbol'
                          and lower(n.name) = lower(f.name)
                    )
                ) as missing
            from feature f
            join organism o on o.organism_id = f.organism_id and o.abbreviation = 'Hsap'
            where f.is_obsolete = false
              and f.uniquename like 'FBog%'
              and left(f.name, 5) = 'Hsap\'
            "#,
            &[],
        )
        .await
        .unwrap();
    let total: i64 = row.get("total");
    let missing: i64 = row.get("missing");
    assert!(total > 0, "expected active Hsap FBog features");
    assert_eq!(
        missing, 0,
        "active Hsap FBog canonical feature.name rows missing from mcp.name_index"
    );
}

#[tokio::test]
async fn bad_species_and_unknown_gene() {
    let c = client().await;
    let r = call_raw(
        &c,
        "get_orthologs",
        json!({"id": "FBgn0004647", "species": ["Martian"]}),
    )
    .await
    .unwrap();
    assert_eq!(r.json()["error"], "invalid_input");
    let r = call_raw(&c, "get_orthologs", json!({"id": "NO_SUCH_HUMAN_GENE_XYZ"}))
        .await
        .unwrap();
    assert_eq!(r.json()["error"], "not_found");
    // Non-ASCII input must give a structured error, never a byte-index panic.
    for q in ["HGNCé1", "é", "hgnc:é", "Hsap\\é"] {
        let r = call_raw(&c, "get_orthologs", json!({"id": q}))
            .await
            .unwrap();
        let e = r.json()["error"].clone();
        assert!(e == "invalid_input" || e == "not_found", "{q}: {e}");
    }
}

/// TkR86C has 1,496 orthologs, over the 1,000-row cap: the cap must apply after scoring and ordering, so no
/// species is silently dropped, and `count` must describe what came back.
#[tokio::test]
async fn capped_gene_keeps_every_species() {
    if !support::full_db() {
        return;
    }
    let c = client().await;
    let s = call(
        &c,
        "get_orthologs",
        json!({"id": "FBgn0004841", "limit": 1000}),
    )
    .await;
    let o = s["orthologs"].as_array().unwrap();
    assert_eq!(s["count"], o.len());
    assert_eq!(o.len(), 1000);
    assert_eq!(s["capped"], true);
    for sp in ["Xtro", "Rnor", "Hsap", "Cele"] {
        assert!(o.iter().any(|x| x["species"] == sp), "{sp} present");
    }
    let scores: Vec<i64> = o.iter().filter_map(|x| x["score"].as_i64()).collect();
    assert!(scores.windows(2).all(|w| w[0] >= w[1]), "ordered by score");
    let x = call(
        &c,
        "get_orthologs",
        json!({"id": "FBgn0004841", "species": ["Xtro"], "limit": 1000}),
    )
    .await;
    assert_eq!(x["capped"], false);
    assert_eq!(x["count"], 201);
}
