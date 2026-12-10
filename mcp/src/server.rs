use crate::{
    backends::{
        blast::BlastClient, cache::Caches, chado::Chado, discovery::DiscoveryIndex,
        interaction_network::InteractionIndex, precomputed_files::PrecomputedFiles,
        record_xrefs::RecordXrefs, reference_ris::ReferenceRis, release_images::ReleaseImages,
        release_terms::ReleaseTerms, rnaseq_region::RegionSignals, wiki::WikiClient,
    },
    config::Config,
    limits::Limits,
    telemetry,
    tools::wiki::Wiki,
};
use axum::{Json, Router, middleware, routing::get};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::router::tool::ToolRouter,
    handler::server::tool::ToolCallContext,
    model::{
        CallToolRequestParams, CallToolResponse, ErrorCode, Implementation,
        InitializeRequestParams, InitializeResult, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool_handler,
    transport::streamable_http_server::{
        session::never::NeverSessionManager,
        tower::{StreamableHttpServerConfig, StreamableHttpService},
    },
};
use serde_json::json;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

static PROM: OnceLock<Option<metrics_exporter_prometheus::PrometheusHandle>> = OnceLock::new();

/// Install the Prometheus recorder once per process; later `app()` calls reuse the handle.
fn prometheus() -> Option<metrics_exporter_prometheus::PrometheusHandle> {
    PROM.get_or_init(|| {
        metrics_exporter_prometheus::PrometheusBuilder::new()
            .install_recorder()
            .ok()
    })
    .clone()
}

pub const INSTRUCTIONS: &str = "FlyBase MCP server. Call direct tools immediately when the task is clear; call `find_capabilities` (100% local) only when unsure which specialized tool, report section, Batch Download file/field, or genomic/expression option applies. Direct entity tools (`get_report`, `get_orthologs`, `get_disease_models`, `get_stocks`, `get_interactions`, `interaction_network`, `get_gene_groups_and_pathways`, `get_sequence`, `map_features`, `rnaseq_similar_genes`, `go_ribbon`, `get_term` go_evidence) accept FlyBase IDs or unambiguous Dmel symbols, synonyms, and CG/CR annotation IDs (resolved Jump-to-Gene style; `find_expression_tools` accepts FBal IDs or Dmel allele symbols); use `resolve` for disambiguation/DOIs/VFB IDs, `validate_ids` for ID/symbol batches, and `search` for free text. Conventions: (1) use `list_options=true` to inspect unfamiliar sections, fields, files, tracks, or datasets; (2) follow each tool's continuation fields (`next_offset`, or `offset + limit` while `has_more` is true) with identical inputs; (3) species use FlyBase codes such as `Dmel` (see `list_species`); (4) cite FlyBase IDs as https://flybase.org/reports/<id> and CV terms as https://flybase.org/cgi-bin/cvreport.pl?id=<id>; (5) call `get_help` only on errors, stuck tasks, or user help requests.";

/// What `/health` reads; built in `app` before the MCP factory takes its clones.
#[derive(Clone)]
struct HealthState {
    chado: Chado,
    release: String,
    caches: Arc<Caches>,
    blast: Option<Arc<BlastClient>>,
    wiki: Option<Arc<Wiki>>,
    discovery: Option<Arc<DiscoveryIndex>>,
}

/// Database and migration checks (3 s, together) run concurrently with the BLAST and wiki probes (2 s each),
/// so the route answers within about 3 s even when a backend hangs. `status` depends only on the database
/// and migrations.
async fn health(state: HealthState) -> Json<serde_json::Value> {
    let checks = tokio::time::timeout(Duration::from_secs(3), async {
        let db = state
            .chado
            .query("health", "startup/ping", &[])
            .await
            .is_ok();
        let migrations = match state.chado.query("health", "startup/migrations", &[]).await {
            Ok(rows) => {
                let logged: Vec<String> = rows.iter().map(|r| r.get::<_, String>("name")).collect();
                let missing: Vec<&str> = crate::migrate::names()
                    .into_iter()
                    .filter(|m| !logged.iter().any(|l| l == m))
                    .collect();
                if missing.is_empty() {
                    "ok".to_string()
                } else {
                    format!("missing: {}", missing.join(", "))
                }
            }
            Err(_) => "error".to_string(),
        };
        (db, migrations)
    });
    let blast_probe = async {
        match &state.blast {
            None => "unconfigured",
            Some(c) => {
                if c.healthy().await {
                    "ok"
                } else {
                    "unreachable"
                }
            }
        }
    };
    let wiki_probe = async {
        match &state.wiki {
            None => "unconfigured",
            Some(w) => {
                if w.client.healthy().await {
                    "ok"
                } else {
                    "unreachable"
                }
            }
        }
    };
    let (checks, blast, wiki) = tokio::join!(checks, blast_probe, wiki_probe);
    let (db, migrations) = checks.unwrap_or((false, "timeout".to_string()));
    let (entries, bytes) = state.caches.response.stats().await;
    let matrices: Vec<serde_json::Value> = state
        .caches
        .matrix
        .loaded()
        .into_iter()
        .map(|(d, g, b)| json!({"dataset": d, "genes": g, "bytes": b}))
        .collect();
    let st = state.chado.status();
    let ok = db && migrations == "ok";
    let discovery = state
        .discovery
        .as_deref()
        .map(DiscoveryIndex::health_status)
        .unwrap_or("unconfigured");
    Json(json!({
        "status": if ok { "ok" } else { "degraded" },
        "server": telemetry::SERVER_NAME,
        "server_version": telemetry::SERVER_VERSION,
        "release": state.release,
        "database": if db { "ok" } else { "error" },
        "migrations": migrations,
        "pool": {"size": st.size, "available": st.available},
        "blast": blast,
        "wiki": wiki,
        "discovery": discovery,
        "caches": {
            "response": {"entries": entries, "bytes": bytes},
            "rnaseq_matrix": matrices,
            "blast_jobs": state.caches.blast_tokens.len(),
        },
    }))
}

#[derive(Clone)]
pub struct FlyBaseServer {
    pub chado: Chado,
    pub limits: Limits,
    pub release: String,
    pub caches: Arc<Caches>,
    pub(crate) blast_catalogue: Option<Arc<crate::backends::blast_catalogue::BlastCatalogue>>,
    /// None when BLAST_BASE_URL is unset; the BLAST tools then answer backend_unavailable.
    pub blast: Option<Arc<BlastClient>>,
    /// None when WIKI_BASE_URL is unset; the wiki tools then answer backend_unavailable.
    pub wiki: Option<Arc<Wiki>>,
    pub(crate) bulk_sequence: Option<Arc<crate::backends::bulk_sequence::BulkSequence>>,
    pub(crate) variant_consequences:
        Option<Arc<crate::backends::variant_consequences::VariantConsequences>>,
    pub(crate) jbrowse_features: Option<Arc<crate::backends::jbrowse_features::JbrowseFeatures>>,
    pub(crate) precomputed_files: Option<Arc<PrecomputedFiles>>,
    pub(crate) expression: crate::report::gene::ExpressionSources,
    pub(crate) record_xrefs: Option<Arc<RecordXrefs>>,
    pub(crate) reference_ris: Option<Arc<ReferenceRis>>,
    pub(crate) interaction_network: Option<Arc<InteractionIndex>>,
    pub(crate) representative_publications:
        Option<Arc<crate::backends::representative_publications::RepresentativePublications>>,
    pub(crate) expression_tools: Option<Arc<crate::backends::expression_tools::ExpressionTools>>,
    pub(crate) expression_bins: Option<Arc<crate::backends::expression_bins::ExpressionBins>>,
    pub(crate) term_memberships: Option<Arc<crate::backends::term_memberships::TermMemberships>>,
    pub(crate) release_images: Option<Arc<ReleaseImages>>,
    pub(crate) release_terms: Option<Arc<ReleaseTerms>>,
    pub(crate) cyto_catalog: Option<Arc<crate::backends::cyto_catalog::CytoCatalog>>,
    pub(crate) rnaseq_region: Option<Arc<RegionSignals>>,
    pub(crate) discovery: Option<Arc<DiscoveryIndex>>,
    tool_router: ToolRouter<Self>,
}

impl FlyBaseServer {
    pub fn all_tool_routers() -> ToolRouter<Self> {
        let mut router = Self::tool_router_discovery()
            + Self::tool_router_species()
            + Self::tool_router_resolve()
            + Self::tool_router_search()
            + Self::tool_router_sequence()
            + Self::tool_router_report()
            + Self::tool_router_vocabulary()
            + Self::tool_router_validate()
            + Self::tool_router_batch()
            + Self::tool_router_go_ribbon()
            + Self::tool_router_hitlist()
            + Self::tool_router_reference_citations()
            + Self::tool_router_hitlist_table()
            + Self::tool_router_hitlist_filter()
            + Self::tool_router_map()
            + Self::tool_router_cyto()
            + Self::tool_router_entities()
            + Self::tool_router_expression_tools()
            + Self::tool_router_interactions()
            + Self::tool_router_interaction_network()
            + Self::tool_router_orthologs()
            + Self::tool_router_homologs()
            + Self::tool_router_groups()
            + Self::tool_router_disease()
            + Self::tool_router_stocks()
            + Self::tool_router_coordinates()
            + Self::tool_router_rnaseq()
            + Self::tool_router_rnaseq_region()
            + Self::tool_router_blast()
            + Self::tool_router_wiki()
            + Self::tool_router_help();
        compact_tool_schemas(&mut router);
        router
    }

    pub fn new(
        chado: Chado,
        limits: Limits,
        release: String,
        caches: Arc<Caches>,
        blast: Option<Arc<BlastClient>>,
        wiki: Option<Arc<Wiki>>,
    ) -> Self {
        Self {
            chado,
            limits,
            release,
            caches,
            blast,
            wiki,
            blast_catalogue: None,
            bulk_sequence: None,
            variant_consequences: None,
            jbrowse_features: None,
            precomputed_files: None,
            record_xrefs: None,
            reference_ris: None,
            interaction_network: None,
            expression: Default::default(),
            representative_publications: None,
            expression_bins: None,
            expression_tools: None,
            term_memberships: None,
            release_images: None,
            release_terms: None,
            cyto_catalog: None,
            rnaseq_region: None,
            discovery: None,
            tool_router: Self::all_tool_routers(),
        }
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for FlyBaseServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = Implementation::new(telemetry::SERVER_NAME, telemetry::SERVER_VERSION);
        info.title = Some("FlyBase MCP Server".into());
        info.website_url = Some("https://flybase.org".into());
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(info)
            .with_instructions(INSTRUCTIONS)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        context.peer.set_peer_info(request.clone());
        let result = self.negotiate_initialize(&request)?;
        let protocol = result.protocol_version.to_string();
        telemetry::record_initialize(
            &request.client_info.name,
            &request.client_info.version,
            &protocol,
        );
        Ok(result)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let known_tool = self
            .tool_router
            .get(request.name.as_ref())
            .map(|t| (t.name.to_string(), t.input_schema.clone()));
        let tcc = ToolCallContext::new(self, request, context);
        let mut result = self.tool_router.call(tcc).await;
        match (&known_tool, &mut result) {
            (None, _) => telemetry::record_protocol_error("unknown_tool", "unknown"),
            (Some((tool, schema)), Err(err)) if err.code == ErrorCode::INVALID_PARAMS => {
                telemetry::record_protocol_error("invalid_params", tool);
                let reason = telemetry::classify_invalid_params_reason(err.message.as_ref());
                let arg = telemetry::extract_missing_schema_arg(err.message.as_ref(), schema);
                telemetry::record_invalid_params_reason(tool, reason, &arg);
            }
            (Some((tool, _)), Err(_)) => {
                telemetry::record_protocol_error("internal_error", tool);
                telemetry::capture_backend_error(
                    "mcp_protocol",
                    "rmcp",
                    "internal_error",
                    "unexpected MCP protocol error during call_tool",
                    None,
                    None,
                );
            }
            (Some((tool, schema)), Ok(CallToolResponse::Complete(res)))
                if res.is_error == Some(true) && !crate::error::is_tool_error(res) =>
            {
                // rmcp reports tool argument deserialization errors as an unstructured error result.
                telemetry::record_protocol_error("invalid_params", tool);
                let raw_msg = res
                    .content
                    .first()
                    .and_then(|c| c.as_text())
                    .map(|t| t.text.as_str())
                    .unwrap_or("");
                let reason = telemetry::classify_invalid_params_reason(raw_msg);
                let arg = telemetry::extract_missing_schema_arg(raw_msg, schema);
                telemetry::record_invalid_params_reason(tool, reason, &arg);
                if tool == "rnaseq_profile_search"
                    && let Some(orig) = res
                        .content
                        .first()
                        .and_then(|b| b.as_text())
                        .map(|t| t.text.clone())
                    && (orig.contains("unknown field `gene`")
                        || orig.contains("unknown field `id`"))
                {
                    let hint = format!(
                        "{orig} (rnaseq_profile_search finds genes matching expression conditions; for one gene's RNA-seq profile, call get_report with sections=[\"flyatlas2\",\"modencode_development\",\"modencode_tissues\"].)"
                    );
                    res.content[0] = rmcp::model::ContentBlock::text(hint);
                }
            }
            _ => {}
        }
        result
    }
}

pub fn app(cfg: &Config, chado: Chado) -> anyhow::Result<Router> {
    let cyto_catalog = cfg
        .cyto_catalog_dir
        .as_deref()
        .map(|root| {
            crate::backends::cyto_catalog::CytoCatalog::load(root, &cfg.release).map(Arc::new)
        })
        .transpose()?;
    let release_terms = cfg
        .release_terms_path
        .as_deref()
        .map(|path| ReleaseTerms::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let representative_publications = cfg
        .representative_publications_path
        .as_deref()
        .map(|path| {
            crate::backends::representative_publications::RepresentativePublications::load(
                path,
                &cfg.release,
            )
        })
        .transpose()?
        .map(Arc::new);
    let expression_tools = cfg
        .expression_tools_path
        .as_deref()
        .map(|p| crate::backends::expression_tools::ExpressionTools::load(p, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let expression_bins = cfg
        .expression_bins_path
        .as_deref()
        .map(|path| crate::backends::expression_bins::ExpressionBins::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let term_memberships = cfg
        .term_memberships_path
        .as_deref()
        .map(|path| crate::backends::term_memberships::TermMemberships::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let release_images = cfg
        .release_images_path
        .as_deref()
        .map(|path| ReleaseImages::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let record_xrefs = cfg
        .record_xrefs_dir
        .as_deref()
        .map(|path| RecordXrefs::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let reference_ris = cfg
        .reference_ris_path
        .as_deref()
        .map(|path| ReferenceRis::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let interaction_network = cfg
        .interaction_network_path
        .as_deref()
        .map(|path| InteractionIndex::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let precomputed_files = cfg
        .precomputed_files_path
        .as_deref()
        .map(|path| PrecomputedFiles::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let rnaseq_region = cfg
        .rnaseq_region_dir
        .as_deref()
        .map(|path| RegionSignals::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let curated_expression = cfg
        .curated_expression_path
        .as_deref()
        .map(|path| {
            crate::backends::curated_expression::CuratedExpression::load(path, &cfg.release)
        })
        .transpose()?;
    let expression = crate::report::gene::ExpressionSources {
        curated: curated_expression,
        quantitative: cfg
            .quantitative_expression_path
            .as_deref()
            .map(|path| {
                crate::backends::quantitative_expression::QuantitativeExpression::load(
                    path,
                    &cfg.release,
                )
            })
            .transpose()?,
        bargraphs: cfg
            .expression_bargraphs_path
            .as_deref()
            .map(|path| crate::backends::bargraphs::Bargraphs::load(path, &cfg.release))
            .transpose()?,
        widgets: cfg
            .expression_widgets_path
            .as_deref()
            .map(|path| {
                crate::backends::expression_widgets::ExpressionWidgets::load(path, &cfg.release)
            })
            .transpose()?,
    };
    let bulk_sequence = cfg
        .bulk_sequence_path
        .as_deref()
        .map(|path| crate::backends::bulk_sequence::BulkSequence::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let variant_consequences = cfg
        .variant_consequences_path
        .as_deref()
        .map(|path| {
            crate::backends::variant_consequences::VariantConsequences::load(path, &cfg.release)
        })
        .transpose()?
        .map(Arc::new);
    let jbrowse_features = cfg
        .jbrowse_features_path
        .as_deref()
        .map(|path| crate::backends::jbrowse_features::JbrowseFeatures::load(path, &cfg.release))
        .transpose()?
        .map(Arc::new);
    let limits = Limits::new();
    let release = cfg.release.clone();
    let caches = Arc::new(Caches::new(cfg.response_cache_bytes));
    let blast_catalogue = cfg
        .blast_catalogue_path
        .as_deref()
        .map(crate::backends::blast_catalogue::BlastCatalogue::load)
        .transpose()?
        .map(Arc::new);
    let blast = match &cfg.blast_base_url {
        Some(u) => {
            if cfg.blast_token.is_none() {
                tracing::warn!(
                    "BLAST_BASE_URL set without BLAST_SERVICE_TOKEN; requests go unauthenticated"
                );
            }
            match BlastClient::new(u.clone(), cfg.blast_token.clone()) {
                Ok(c) => Some(Arc::new(c)),
                Err(e) => {
                    tracing::error!(error = %e, "BLAST client not built; BLAST tools unavailable");
                    None
                }
            }
        }
        None => None,
    };
    let wiki = match &cfg.wiki_base_url {
        Some(u) => match WikiClient::new(u.clone(), cfg.wiki_host_header.clone()) {
            Ok(c) => Some(Arc::new(Wiki::new(c))),
            Err(e) => {
                tracing::error!(error = %e, "wiki client not built; wiki tools unavailable");
                None
            }
        },
        None => None,
    };
    let discovery = match cfg.capability_index_dir.as_deref() {
        Some(dir) => {
            let registered: std::collections::HashSet<String> = FlyBaseServer::all_tool_routers()
                .list_all()
                .into_iter()
                .map(|t| t.name.into_owned())
                .collect();
            let index = DiscoveryIndex::load(
                dir,
                &cfg.release,
                &registered,
                cfg.ort_dylib_path.as_deref(),
            )?;
            tracing::info!(
                records = index.record_count(),
                model = index.model_name(),
                mode = index.health_status(),
                "capability discovery index loaded"
            );
            Some(Arc::new(index))
        }
        None => None,
    };
    let health_state = HealthState {
        chado: chado.clone(),
        release: release.clone(),
        caches: caches.clone(),
        blast: blast.clone(),
        wiki: wiki.clone(),
        discovery: discovery.clone(),
    };
    let mut base_server = FlyBaseServer::new(
        chado.clone(),
        limits.clone(),
        release.clone(),
        caches.clone(),
        blast.clone(),
        wiki.clone(),
    );
    base_server.expression = expression;
    base_server.blast_catalogue = blast_catalogue;
    base_server.bulk_sequence = bulk_sequence;
    base_server.variant_consequences = variant_consequences;
    base_server.jbrowse_features = jbrowse_features;
    base_server.precomputed_files = precomputed_files;
    base_server.record_xrefs = record_xrefs;
    base_server.reference_ris = reference_ris;
    base_server.interaction_network = interaction_network;
    base_server.representative_publications = representative_publications;
    base_server.expression_tools = expression_tools;
    base_server.expression_bins = expression_bins;
    base_server.term_memberships = term_memberships;
    base_server.release_images = release_images;
    base_server.release_terms = release_terms;
    base_server.cyto_catalog = cyto_catalog;
    base_server.rnaseq_region = rnaseq_region;
    base_server.discovery = discovery;
    let factory = move || Ok(base_server.clone());
    let mcp_cfg = StreamableHttpServerConfig::default()
        .with_allowed_hosts(cfg.allowed_hosts())
        .with_allowed_origins(cfg.allowed_origins())
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(1024 * 1024);
    let mcp =
        StreamableHttpService::new(factory, Arc::new(NeverSessionManager::default()), mcp_cfg);
    let prom = prometheus();
    telemetry::record_build_info(&cfg.release);
    Ok(Router::new()
        .nest_service("/mcp", mcp)
        .route("/health", get(move || health(health_state.clone())))
        .route(
            "/metrics",
            get(move || {
                let prom = prom.clone();
                async move { prom.map(|h| h.render()).unwrap_or_default() }
            }),
        )
        .layer(middleware::from_fn(telemetry::http_metrics_middleware)))
}

pub async fn run(cfg: Config) -> anyhow::Result<()> {
    let chado = Chado::connect(&cfg).await?;
    chado.startup_check(&crate::migrate::names()).await?;
    let app = app(&cfg, chado)?;
    let listener = tokio::net::TcpListener::bind(cfg.bind).await?;
    tracing::info!(bind = %cfg.bind, release = %cfg.release, "flybase-mcp listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    tracing::info!("flybase-mcp stopped");
    Ok(())
}

/// Resolve on Ctrl-C or SIGTERM (the binary is PID 1 in a container).
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => tracing::info!("received Ctrl-C, shutting down"),
        _ = terminate => tracing::info!("received SIGTERM, shutting down"),
    }
}

/// Strip redundant schemars/draft-2020-12 metadata and inline single-use `$defs` across every
/// registered tool schema once at router construction time.
fn compact_tool_schemas(router: &mut ToolRouter<FlyBaseServer>) {
    for route in router.map.values_mut() {
        let mut obj = (*route.attr.input_schema).clone();
        compact_schema_root(&mut obj);
        route.attr.input_schema = Arc::new(obj);
    }
}

fn compact_schema_root(root: &mut serde_json::Map<String, serde_json::Value>) {
    use serde_json::Value;
    root.remove("$schema");
    let mut val = Value::Object(std::mem::take(root));
    strip_schema_noise(&mut val);

    // Inline any `$defs` entry referenced only once so callers do not pay `$ref`/`$defs` overhead.
    if let Value::Object(map) = &mut val
        && let Some(Value::Object(mut defs)) = map.remove("$defs")
    {
        let mut ref_counts: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        count_refs(&Value::Object(map.clone()), &mut ref_counts);
        for v in defs.values() {
            count_refs(v, &mut ref_counts);
        }
        let mut single_use = serde_json::Map::new();
        defs.retain(|k, v| {
            let key = format!("#/$defs/{k}");
            if ref_counts.get(&key).copied().unwrap_or(0) <= 1 {
                single_use.insert(key, v.clone());
                false
            } else {
                true
            }
        });
        if !single_use.is_empty() {
            let mut body = Value::Object(std::mem::take(map));
            inline_refs(&mut body, &single_use);
            if let Value::Object(m) = body {
                *map = m;
            }
            for v in defs.values_mut() {
                inline_refs(v, &single_use);
            }
        }
        if !defs.is_empty() {
            map.insert("$defs".into(), Value::Object(defs));
        }
    }

    if let Value::Object(m) = val {
        *root = m;
    }
}

fn strip_schema_noise(v: &mut serde_json::Value) {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            // Keep validation keywords (`additionalProperties: false`, `minimum`, `maximum`)
            // aligned with Serde, and strip only non-validating numeric `format` hints.
            if let Some(Value::String(fmt)) = map.get("format")
                && matches!(
                    fmt.as_str(),
                    "uint"
                        | "uint8"
                        | "uint16"
                        | "uint32"
                        | "uint64"
                        | "int8"
                        | "int16"
                        | "int32"
                        | "int64"
                        | "float"
                        | "double"
                )
            {
                map.remove("format");
            }
            for child in map.values_mut() {
                strip_schema_noise(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_schema_noise(item);
            }
        }
        _ => {}
    }
}

fn count_refs(v: &serde_json::Value, counts: &mut std::collections::HashMap<String, usize>) {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get("$ref") {
                *counts.entry(r.clone()).or_insert(0) += 1;
            }
            for child in map.values() {
                count_refs(child, counts);
            }
        }
        Value::Array(items) => {
            for item in items {
                count_refs(item, counts);
            }
        }
        _ => {}
    }
}

fn inline_refs(v: &mut serde_json::Value, defs: &serde_json::Map<String, serde_json::Value>) {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get("$ref").cloned()
                && let Some(target) = defs.get(&r)
            {
                map.remove("$ref");
                if let Value::Object(target_map) = target {
                    for (tk, tv) in target_map {
                        map.entry(tk.clone()).or_insert_with(|| tv.clone());
                    }
                }
                // Recursively inline nested single-use refs inside the just-inlined target.
                inline_refs(v, defs);
                return;
            }
            for child in map.values_mut() {
                inline_refs(child, defs);
            }
        }
        Value::Array(items) => {
            for item in items {
                inline_refs(item, defs);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_tool_schemas_strips_noise_and_preserves_valid_refs() {
        let router = FlyBaseServer::all_tool_routers();
        let tools = router.list_all();
        assert_eq!(tools.len(), 37);
        for t in &tools {
            let s = serde_json::to_string(&t.input_schema).unwrap();
            assert!(!s.contains("\"$schema\""), "{} kept $schema", t.name);
            assert!(
                !s.contains("\"format\":\"uint"),
                "{} kept numeric format",
                t.name
            );
            assert!(
                s.contains("\"additionalProperties\":false"),
                "{} must preserve additionalProperties:false to match Serde deny_unknown_fields",
                t.name
            );
        }
    }
}
