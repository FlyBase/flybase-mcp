mod support;
use tokio_postgres::NoTls;

/// The two `migrate::run` callers in this binary never overlap (each run drops and rebuilds the derived tables).
static MIGRATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn client() -> tokio_postgres::Client {
    let (c, conn) = tokio_postgres::connect(&support::test_config().chado_url, NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    c
}

#[tokio::test]
async fn migrations_apply_twice_and_populate() {
    let _serial = MIGRATE.lock().await;
    let cfg = support::test_config();
    flybase_mcp::migrate::run(&cfg, None).await.unwrap();
    flybase_mcp::migrate::run(&cfg, None).await.unwrap(); // idempotent
    let c = client().await;
    let logged: Vec<String> = c
        .query("select name from mcp.migration_log order by name", &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(logged, flybase_mcp::migrate::names());
    let located: i64 = c
        .query_one(
            "select count(*) from mcp.located_feature where species = 'Dmel' and arm = 'X' and type = 'gene'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(located > 0, "located_feature holds Dmel genes on X");
    let indexes: Vec<String> = c
        .query(
            "select indexname::text from pg_indexes where schemaname = 'mcp' and tablename = 'located_feature' order by 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(indexes, ["located_feature_arm", "located_feature_window"]);
    let phen_fpg_indexes: Vec<String> = c
        .query(
            "select indexname::text from pg_indexes where schemaname = 'mcp' and tablename = 'feature_phenotype_genotype' order by 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(phen_fpg_indexes, ["feature_phenotype_genotype_pk"]);
    let phen_gene_indexes: Vec<String> = c
        .query(
            "select indexname::text from pg_indexes where schemaname = 'mcp' and tablename = 'gene_phenotype_summary' order by 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(phen_gene_indexes, ["gene_phenotype_summary_gene_rank"]);
    let notch_phen_rows: i64 = c
        .query_one(
            "select count(*) from mcp.gene_phenotype_summary where gene_uniquename = 'FBgn0004647'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        notch_phen_rows > 0,
        "gene_phenotype_summary holds Notch terms"
    );
    let notch_allele_gts: i64 = c
        .query_one(
            "select count(*) from mcp.feature_phenotype_genotype fpg join feature f on f.feature_id = fpg.feature_id where f.uniquename = 'FBal0012701'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        notch_allele_gts > 0,
        "feature_phenotype_genotype holds phenotype-bearing genotypes for N[55e11]"
    );
    let assembled_organisms: i64 = c
        .query_one("select count(*) from mcp.assembled_organism", &[])
        .await
        .unwrap()
        .get(0);
    assert!(
        assembled_organisms > 0,
        "assembled_organism holds golden_path organisms"
    );
    let pub_miniref_idx: bool = c
        .query_one(
            "select exists(select 1 from pg_indexes where schemaname = 'public' and tablename = 'pub' and indexname = 'pub_miniref_trgm')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(pub_miniref_idx, "pub_miniref_trgm index exists");
    // Re-applying 013 standalone against the existing table must be idempotent, retain
    // rnaseq_expression_gene, drop the superseded rnaseq_expression_ds_sample index, and keep
    // a valid INCLUDE (gene_id) covering index.
    c.batch_execute(include_str!(
        "../sql/migrations/013_rnaseq_expression_covering.sql"
    ))
    .await
    .unwrap();
    let rnaseq_indexes: Vec<(String, String, bool)> = c
        .query(
            "select p.indexname::text, p.indexdef::text, i.indisvalid
             from pg_indexes p
             join pg_class cl on cl.relname = p.indexname
             join pg_namespace ns on ns.oid = cl.relnamespace and ns.nspname = p.schemaname
             join pg_index i on i.indexrelid = cl.oid
             where p.schemaname = 'mcp' and p.tablename = 'rnaseq_expression'
             order by 1",
            &[],
        )
        .await
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    let rnaseq_index_names: Vec<&str> = rnaseq_indexes.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        rnaseq_index_names,
        [
            "rnaseq_expression_ds_sample_cover",
            "rnaseq_expression_gene"
        ]
    );
    assert!(
        rnaseq_indexes[0].1.contains("INCLUDE (gene_id)"),
        "covering index must include gene_id: {}",
        rnaseq_indexes[0].1
    );
    assert!(
        rnaseq_indexes[0].2,
        "rnaseq_expression_ds_sample_cover must be valid"
    );
    let notch: i64 = c
        .query_one(
            "select count(*) from mcp.name_index where entity_id = 'FBgn0004647'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(
        (2..=60).contains(&notch),
        "distinct names only, got {notch}"
    );
    let desc: i64 = c.query_one("select count(*) from mcp.cvterm_closure a join cvterm t on t.cvterm_id = a.ancestor_id where t.name = 'biological_process'", &[]).await.unwrap().get(0);
    assert!(desc > 1000);
    let band: Option<i32> = c
        .query_opt(
            "select fmin from mcp.band_coordinates where band = '3C7' and arm = 'X'",
            &[],
        )
        .await
        .unwrap()
        .map(|r| r.get(0));
    assert!(band.is_some());
    let trgm: bool = c
        .query_one(
            "select exists(select 1 from pg_extension where extname = 'pg_trgm')",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(trgm);
    let ab: (String, i32, i32) = c
        .query_one(
            "select arm, fmin, fmax from mcp.aberration_cyto where fbab_id = 'FBab0000001'",
            &[],
        )
        .await
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .unwrap();
    assert_eq!(ab, ("2R".to_string(), 14389491, 14872152));
    if support::full_db() {
        let multi: i64 = c.query_one("select count(*) from (select fbab_id from mcp.aberration_cyto group by 1 having count(*) > 1) x", &[]).await.unwrap().get(0);
        assert!(multi > 1000, "translocations span several arms");
    }
    let ds: i64 = c
        .query_one("select count(*) from mcp.rnaseq_dataset", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(ds, 5, "five RNA-seq datasets");
    let fa2: Vec<String> = c
        .query_one(
            "select samples from mcp.rnaseq_dataset where dataset = 'FlyAtlas2'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(fa2.len(), 43);
    assert_eq!(fa2[0], "Adult_Female_Brain");
    let notch: (Vec<f32>, f32, f32) = {
        let r = c.query_one("select vector, mean, stddev from mcp.rnaseq_matrix where dataset = 'FlyAtlas2' and gene_id = 'FBgn0004647'", &[]).await.unwrap();
        (r.get(0), r.get(1), r.get(2))
    };
    assert_eq!(notch.0.len(), 43);
    assert!((notch.1 - 10.372).abs() < 0.01, "mean {}", notch.1);
    assert!((notch.2 - 14.967).abs() < 0.01, "stddev {}", notch.2);
    if support::full_db() {
        let n: i64 = c
            .query_one("select count(*) from mcp.rnaseq_expression", &[])
            .await
            .unwrap()
            .get(0);
        assert!(n > 2_600_000, "expression rows {n}");
        let m: i64 = c
            .query_one(
                "select count(*) from mcp.rnaseq_matrix where dataset = 'FlyAtlas2' and stddev > 0",
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(m, 16608);
    }
    let chado = flybase_mcp::backends::chado::Chado::connect(&cfg)
        .await
        .unwrap();
    chado
        .startup_check(&flybase_mcp::migrate::names())
        .await
        .unwrap();
    assert!(chado.startup_check(&["999_not_applied"]).await.is_err());
}

#[tokio::test]
async fn diopt_loader_parses_the_release_file_format() {
    let _serial = MIGRATE.lock().await;
    let cfg = support::test_config();
    let dir = std::env::temp_dir().join(format!("diopt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("dmel_human_orthologs_disease_fb_test.tsv");
    std::fs::write(&path, "## FlyBase D. melanogaster-Human Orthologs and associated diseases report\n\
##Dmel_gene_ID\tDmel_gene_symbol\tHuman_gene_HGNC_ID\tHuman_gene_OMIM_ID\tHuman_gene_symbol\tDIOPT_score\tOMIM_Phenotype_IDs\tOMIM_Phenotype_IDs[name]\n\
FBgn0004647\tN\tHGNC:7881\tMIM:190198\tNOTCH1\t11\t109730,616028\t109730[AORTIC VALVE DISEASE 1; AOVD1],616028[ADAMS-OLIVER SYNDROME 5; AOS5]\n\
FBgn0004647\tN\tHGNC:7884\tMIM:164951\tNOTCH4\t5\t\t\n\
## Finished report_human_orthologs\n").unwrap();
    let c = client().await;
    flybase_mcp::migrate::run(&cfg, Some(path.clone()))
        .await
        .unwrap();
    let n: i64 = c
        .query_one("select count(*) from mcp.diopt_orthologs", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(n, 2, "loader replaces the table with the file's rows");
    let score: i32 = c
        .query_one(
            "select score from mcp.diopt_orthologs where hgnc_id = 'HGNC:7881'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(score, 11);
    let omim: Option<String> = c
        .query_one(
            "select omim_phenotypes from mcp.diopt_orthologs where hgnc_id = 'HGNC:7884'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(omim.is_none());
    // Never leave the two-row sample behind: reload the full file when it is present (local development keeps it at
    // fixture/data/diopt.tsv.gz), else empty the table, which is the state before any --diopt load.
    let full =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixture/data/diopt.tsv.gz");
    if full.exists() {
        flybase_mcp::migrate::run(&cfg, Some(full)).await.unwrap();
    } else {
        c.batch_execute("truncate mcp.diopt_orthologs")
            .await
            .unwrap();
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn by_human_falls_back_to_hgnc_dbxref_when_ortholog_view_lacks_accession() {
    let _serial = MIGRATE.lock().await;
    support::server::ensure_db();
    let mut db = client().await;
    let tx = db.transaction().await.unwrap();
    // Synthetic IDs absent from dataclass_relationship.gene_human_orthologv2 force hv.accession IS NULL,
    // exercising the feature_dbxref HGNC fallback and mcp.diopt_orthologs join inside a rolled-back tx.
    tx.batch_execute(
        r#"
        create temp table organism(organism_id int, abbreviation text) on commit drop;
        create temp table cvterm(cvterm_id int, name text) on commit drop;
        create temp table feature(feature_id int, organism_id int, uniquename text, name text, is_obsolete bool) on commit drop;
        create temp table feature_relationship(subject_id int, object_id int, type_id int, value text) on commit drop;
        create temp table db(db_id int, name text) on commit drop;
        create temp table dbxref(dbxref_id int, db_id int, accession text) on commit drop;
        create temp table feature_dbxref(feature_id int, dbxref_id int, is_current bool) on commit drop;
        insert into organism values (1, 'Hsap'), (2, 'Dmel');
        insert into cvterm values (1, 'orthologous_to');
        insert into feature values
            (10, 1, 'FBog9999999999', 'Hsap\SYNTH1', false),
            (11, 1, 'FBog9999999998', 'Hsap\SYNTH2', false),
            (12, 1, 'FBog9999999997', 'Hsap\NOHGNC', false),
            (20, 2, 'FBgn9999999999', 'synth', false);
        insert into feature_relationship values
            (10, 20, 1, E'diopt methods:\tOnlyOneMethod\ndiopt best_score:\tYes'),
            (11, 20, 1, E'diopt methods:\tOnlyOneMethod\ndiopt best_score:\tYes'),
            (12, 20, 1, E'diopt methods:\tMethodA,MethodB\ndiopt best_score:\tNo');
        insert into db values (1, 'HGNC'), (2, 'OTHER');
        insert into dbxref values (1, 1, '999999'), (2, 1, '111111'), (3, 2, '000001'), (4, 1, '999998');
        insert into feature_dbxref values
            (10, 1, true),
            (10, 2, false),
            (10, 3, true),
            (11, 1, true),
            (11, 4, true),
            (12, 2, false);
        insert into mcp.diopt_orthologs
            (dmel_gene_id, dmel_symbol, hgnc_id, omim_gene_id, human_symbol, score, omim_phenotype_ids, omim_phenotypes)
        values
            ('FBgn9999999999', 'synth', 'HGNC:999999', null, 'SYNTH1', 13, '999999', '999999[SYNTHETIC PHENOTYPE 1]'),
            ('FBgn9999999999', 'synth', 'HGNC:999998', null, 'SYNTH2', 12, '999998', '999998[SYNTHETIC PHENOTYPE 2]');
        "#,
    )
    .await
    .unwrap();
    let sql = include_str!("../sql/queries/orthologs/by_human.sql");
    let min_score: Option<i32> = None;

    // Single current HGNC skips non-current and non-HGNC dbxrefs and joins mcp.diopt_orthologs.
    let rows = tx
        .query(sql, &[&"FBog9999999999", &min_score, &false])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, &str>("gene_id"), "FBgn9999999999");
    assert_eq!(rows[0].get::<_, Option<i32>>("score"), Some(13));
    assert_eq!(
        rows[0].get::<_, Option<&str>>("omim_phenotypes"),
        Some("999999[SYNTHETIC PHENOTYPE 1]")
    );

    // Multiple current HGNCs deterministically select the lowest accession ('999998' < '999999').
    let rows = tx
        .query(sql, &[&"FBog9999999998", &min_score, &false])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, Option<i32>>("score"), Some(12));
    assert_eq!(
        rows[0].get::<_, Option<&str>>("omim_phenotypes"),
        Some("999998[SYNTHETIC PHENOTYPE 2]")
    );

    // Missing current HGNC leaves dio unmatched and falls back to the DIOPT method count.
    let rows = tx
        .query(sql, &[&"FBog9999999997", &min_score, &false])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, Option<i32>>("score"), Some(2));
    assert_eq!(rows[0].get::<_, Option<&str>>("omim_phenotypes"), None);

    tx.rollback().await.unwrap();
}
