use flybase_mcp::backends::chado::Chado;
use flybase_mcp::config::Config;
use serde_json::json;
use std::io::Write;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

impl Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn post_mcp(client: &reqwest::Client, url: &str, body: serde_json::Value) -> String {
    client
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .json(&body)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

#[tokio::test]
async fn invalid_input_and_invalid_params_emit_safe_arg_and_reason_telemetry() {
    let captured = CaptureWriter::default();
    let writer_clone = captured.clone();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer_clone.clone())
            .finish(),
    );

    let cfg = Config::from_lookup(|k| match k {
        "FLYBASE_MCP_BIND" => Some("127.0.0.1:0".into()),
        "FLYBASE_MCP_PUBLIC_URL" => Some("http://127.0.0.1".into()),
        "FLYBASE_RELEASE" => Some("FB2026_03".into()),
        // Never contacted because every test call below fails schema/input validation before SQL.
        "CHADO_URL" => Some("postgres://x:x@127.0.0.1:1/flybase".into()),
        "CHADO_POOL_SIZE" => Some("1".into()),
        _ => None,
    })
    .unwrap();
    let chado = Chado::connect(&cfg).await.unwrap();
    let app = flybase_mcp::server::app(&cfg, chado).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let base = format!("http://{addr}");
    let mcp_url = format!("{base}/mcp");
    let http = reqwest::Client::new();

    // Baseline /metrics before broken calls
    let m0 = http
        .get(format!("{base}/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    // Handshake
    let _ = post_mcp(
        &http,
        &mcp_url,
        json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "claude-code", "version": "2.1.336"}
            }
        }),
    )
    .await;

    // 7 intentionally broken calls with canary secrets to prove zero PII leakage
    let cases = [
        ("list_species", json!({"limt": 10})),
        (
            "search_homologs",
            json!({"query": "SECRET_GENE_99", "input_species": "Dmel", "output_species": "SECRET_SP_99"}),
        ),
        (
            "rnaseq_similar_genes",
            json!({"id": "FBgn0283442", "dataset": "modENCODE_development", "method": "rpkm"}),
        ),
        (
            "cytosearch",
            json!({"location": "3C7", "band_source": "website"}),
        ),
        (
            "search",
            json!({"query": "   ", "species": "BAD_SECRET_SP"}),
        ),
        ("validate_ids", json!({"ids": []})),
        ("get_term", json!({})),
    ];
    for (idx, (tool, args)) in cases.iter().enumerate() {
        let _ = post_mcp(
            &http,
            &mcp_url,
            json!({
                "jsonrpc": "2.0",
                "id": idx + 2,
                "method": "tools/call",
                "params": {"name": tool, "arguments": args}
            }),
        )
        .await;
    }

    let m1 = http
        .get(format!("{base}/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    server.abort();

    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();

    // 1. Assert expected invalid_params reasons + allowlisted missing_field schema arg
    for expected in [
        "flybase_mcp_invalid_params_total{tool=\"list_species\",reason=\"unknown_field\",arg=\"unknown\"}",
        "flybase_mcp_invalid_params_total{tool=\"search_homologs\",reason=\"wrong_type\",arg=\"unknown\"}",
        "flybase_mcp_invalid_params_total{tool=\"rnaseq_similar_genes\",reason=\"unknown_variant\",arg=\"unknown\"}",
        "flybase_mcp_invalid_params_total{tool=\"get_term\",reason=\"missing_field\",arg=\"term_id\"}",
    ] {
        assert!(m1.contains(expected), "missing `{expected}` in:\n{m1}");
    }

    // 2. Assert expected invalid_input static arg labels
    for expected in [
        "flybase_mcp_invalid_input_total{tool=\"cytosearch\",arg=\"band_source\"}",
        "flybase_mcp_invalid_input_total{tool=\"search\",arg=\"query\"}",
        "flybase_mcp_invalid_input_total{tool=\"validate_ids\",arg=\"ids\"}",
    ] {
        assert!(m1.contains(expected), "missing `{expected}` in:\n{m1}");
    }

    // 3. Assert structured JSON logs contain arg & reason
    assert!(logs.contains("\"arg\":\"band_source\""), "{logs}");
    assert!(logs.contains("\"arg\":\"query\""), "{logs}");
    assert!(logs.contains("\"arg\":\"ids\""), "{logs}");
    assert!(logs.contains("\"arg\":\"term_id\""), "{logs}");
    assert!(logs.contains("\"reason\":\"unknown_field\""), "{logs}");
    assert!(logs.contains("\"reason\":\"wrong_type\""), "{logs}");
    assert!(logs.contains("\"reason\":\"unknown_variant\""), "{logs}");
    assert!(logs.contains("\"reason\":\"missing_field\""), "{logs}");

    // 4. Assert ZERO canary secrets leaked into either /metrics or stdout JSON logs
    for forbidden in [
        "SECRET_GENE_99",
        "SECRET_SP_99",
        "BAD_SECRET_SP",
        "limt",
        "rpkm",
    ] {
        assert!(!m1.contains(forbidden), "leaked `{forbidden}` in /metrics");
        assert!(!logs.contains(forbidden), "leaked `{forbidden}` in logs");
    }
    let _ = m0;
}
