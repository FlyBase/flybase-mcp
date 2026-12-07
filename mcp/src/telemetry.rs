//! Privacy-preserving aggregate Prometheus metrics and strictly scrubbed Sentry/GlitchTip error capture.
//!
//! Design boundaries:
//! - Prometheus metrics use strictly bounded, deterministic, low-cardinality labels (no user IDs,
//!   IPs, raw URLs, query arguments, or unbounded client strings/versions).
//! - Error capture (optional, enabled only when `SENTRY_DSN` is set) sends only unexpected server
//!   faults (panics, non-timeout database errors, unexpected upstream/protocol faults) — never
//!   expected client outcomes (`invalid_input`, `not_found`, `limit_exceeded`) or routine throttling.
//! - Every outbound error event is rebuilt from scratch in `scrub_event` from allowlisted fields
//!   only: known fixed fault summaries, domain-validated tags, and selected stack-frame metadata
//!   (function/file/line/module only — zero contexts, zero local variables, zero raw panic payloads,
//!   zero request/user/IP/breadcrumb/extra fields).
//! - Panic capture uses an enqueue-only hook (never calling `client.flush(None)`) and the HTTP
//!   transport enforces no redirects plus short connect/request timeouts aligned with the shutdown
//!   budget so an offline or blackholed collector never stalls Tokio workers or graceful shutdown.

use axum::{
    body::{Body, HttpBody, to_bytes},
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::Response,
};
use rmcp::model::ProtocolVersion;
use sentry::protocol::{Event, Exception, Frame, Stacktrace, Thread};
use std::collections::HashSet;
use std::sync::{Arc, Once, OnceLock};
use std::time::Duration;

pub const SERVER_NAME: &str = "flybase-mcp";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const MAX_CLIENT_MAJOR: u16 = 5;
const MAX_BAD_REQUEST_PEEK_BYTES: usize = 8192;

const ALLOWED_UPSTREAMS: &[&str] = &[
    "chado",
    "blast",
    "wiki",
    "website",
    "rmcp",
    "panic",
    "discovery",
];
const ALLOWED_ERROR_CODES: &[&str] = &["backend_unavailable", "internal_error", "panic"];
const ALLOWED_FAULT_SUMMARIES: &[&str] = &[
    "unhandled panic",
    "unexpected PostgreSQL error",
    "unexpected database client or connection error",
    "PostgreSQL pool backend connection error",
    "BLAST service unavailable",
    "FlyBase wiki backend unavailable",
    "unexpected FlyBase website content type",
    "unexpected FlyBase website HTTP status",
    "incomplete FlyBase website response",
    "FlyBase website transport error",
    "unexpected MCP protocol error during call_tool",
    "capability embedding inference error",
];

/// Set the static build-info gauge once at startup so dashboards can distinguish server and data releases.
pub fn record_build_info(data_release: &str) {
    metrics::gauge!(
        "flybase_mcp_build_info",
        "version" => SERVER_VERSION.to_string(),
        "data_release" => data_release.to_string()
    )
    .set(1.0);
}

/// Map an arbitrary MCP `clientInfo.name` string into a bounded allowlist of recognized client families.
pub fn classify_client_family(raw_name: &str) -> &'static str {
    let lower = raw_name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "unknown";
    }
    if lower.contains("claude-code") || lower.contains("claude code") {
        "claude-code"
    } else if lower.contains("claude-desktop") || lower.contains("claude desktop") {
        "claude-desktop"
    } else if lower == "claude" || lower.contains("claude-ai") || lower.contains("claude.ai") {
        "claude-ai"
    } else if lower.contains("codex") {
        "codex"
    } else if lower.contains("antigravity") {
        "antigravity"
    } else if lower.contains("cursor") {
        "cursor"
    } else if lower.contains("windsurf") {
        "windsurf"
    } else if lower.contains("vscode")
        || lower.contains("visual studio code")
        || lower.contains("copilot")
    {
        "vscode"
    } else if lower.contains("zed") {
        "zed"
    } else if lower.contains("cline") {
        "cline"
    } else if lower.contains("roo") {
        "roo-code"
    } else if lower.contains("inspector") {
        "mcp-inspector"
    } else if lower.contains("rmcp") {
        "rmcp"
    } else if lower.contains("fastmcp") || lower.contains("mcp-python") || lower == "mcp" {
        "python-mcp"
    } else if lower.contains("typescript") || lower.contains("mcp-client") {
        "typescript-mcp"
    } else {
        "other"
    }
}

/// Deterministic, strictly bounded coarse version bucket (`"0.x"`..`"5.x"`, `"other"`, or `"unknown"`).
pub fn normalize_client_version(raw_version: &str) -> &'static str {
    let trimmed = raw_version.trim();
    if trimmed.is_empty() {
        return "unknown";
    }
    let trimmed = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let major_str = trimmed.split('.').next().unwrap_or("");
    let major_digits: String = major_str
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if major_digits.is_empty() || major_digits.len() != major_str.len() {
        return "unknown";
    }
    match major_digits.parse::<u16>() {
        Ok(0) => "0.x",
        Ok(1) => "1.x",
        Ok(2) => "2.x",
        Ok(3) => "3.x",
        Ok(4) => "4.x",
        Ok(m) if m == MAX_CLIENT_MAJOR => "5.x",
        _ => "other",
    }
}

/// Allow only known MCP protocol revisions supported by `rmcp`; bucket anything else as `"other"`.
pub fn normalize_protocol_version(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    match trimmed {
        s if s == ProtocolVersion::V_2024_11_05.as_str() => "2024-11-05",
        s if s == ProtocolVersion::V_2025_03_26.as_str() => "2025-03-26",
        s if s == ProtocolVersion::V_2025_06_18.as_str() => "2025-06-18",
        s if s == ProtocolVersion::V_2025_11_25.as_str() => "2025-11-25",
        s if s == ProtocolVersion::V_2026_07_28.as_str() => "2026-07-28",
        _ => "other",
    }
}

/// Count an MCP `initialize` handshake by allowlisted client family, deterministic coarse major
/// version (`0.x`..`5.x`), and known protocol revision.
pub fn record_initialize(client_name: &str, client_version: &str, protocol_version: &str) {
    let family = classify_client_family(client_name);
    let version = if family == "other" || family == "unknown" {
        "unknown"
    } else {
        normalize_client_version(client_version)
    };
    let protocol = normalize_protocol_version(protocol_version);
    metrics::counter!(
        "flybase_mcp_client_initializations_total",
        "client_family" => family,
        "client_version" => version,
        "protocol_version" => protocol,
    )
    .increment(1);
}

/// Count MCP protocol-level rejections (`unknown_tool`, `invalid_params`, `bad_request`,
/// `internal_error`). `tool` must be a registered tool name or `"unknown"`.
pub fn record_protocol_error(kind: &'static str, tool: &str) {
    metrics::counter!(
        "flybase_mcp_protocol_errors_total",
        "kind" => kind,
        "tool" => tool.to_string(),
    )
    .increment(1);
}

/// Count `invalid_input` tool rejections by compile-time tool and schema argument name.
/// Both labels are static schema identifiers — never raw caller values.
pub fn record_invalid_input(tool: &'static str, arg: &'static str) {
    metrics::counter!(
        "flybase_mcp_invalid_input_total",
        "tool" => tool,
        "arg" => arg,
    )
    .increment(1);
}

/// Classify an `rmcp`/serde parameter deserialization error into a strictly bounded static
/// reason bucket without retaining any caller-supplied field names or values.
pub fn classify_invalid_params_reason(raw_message: &str) -> &'static str {
    let msg = raw_message.trim();
    let msg = msg
        .strip_prefix("failed to deserialize parameters:")
        .map(str::trim)
        .unwrap_or(msg);
    if msg.starts_with("unknown field ") {
        "unknown_field"
    } else if msg.starts_with("missing field ") {
        "missing_field"
    } else if msg.starts_with("invalid type:") || msg.starts_with("invalid value:") {
        "wrong_type"
    } else if msg.starts_with("unknown variant ") {
        "unknown_variant"
    } else if msg.starts_with("data did not match any variant") {
        "unmatched_variant"
    } else {
        "other"
    }
}

/// Extract a missing schema field name from a serde `missing field \`foo\`` error ONLY if it
/// matches a registered property in the tool's compile-time JSON schema (`input_schema`).
/// Any non-matching or non-`missing_field` input returns `"unknown"`, guaranteeing zero user data.
pub fn extract_missing_schema_arg(
    raw_message: &str,
    input_schema: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let msg = raw_message.trim();
    let msg = msg
        .strip_prefix("failed to deserialize parameters:")
        .map(str::trim)
        .unwrap_or(msg);
    let Some(rest) = msg.strip_prefix("missing field `") else {
        return "unknown".to_string();
    };
    let Some((field, _)) = rest.split_once('`') else {
        return "unknown".to_string();
    };
    let is_known_prop = input_schema
        .get("properties")
        .and_then(|v| v.as_object())
        .is_some_and(|props| props.contains_key(field));
    if is_known_prop {
        field.to_string()
    } else {
        "unknown".to_string()
    }
}

/// Count protocol-level `invalid_params` rejections by registered tool, bounded serde reason,
/// and schema-allowlisted argument name (`"unknown"` when not a registered missing field).
pub fn record_invalid_params_reason(tool: &str, reason: &'static str, arg: &str) {
    tracing::info!(tool, kind = "invalid_params", reason, arg, "protocol error");
    metrics::counter!(
        "flybase_mcp_invalid_params_total",
        "tool" => tool.to_string(),
        "reason" => reason,
        "arg" => arg.to_string(),
    )
    .increment(1);
}

/// Count notable response flags (`"truncated"`, `"partial"`) on delivered tool responses.
pub fn record_response_flag(tool: &'static str, flag: &'static str) {
    metrics::counter!(
        "flybase_mcp_tool_responses_total",
        "tool" => tool,
        "flag" => flag,
    )
    .increment(1);
}

/// Count per-section failures inside `get_report` without losing the section/error breakdown.
pub fn record_report_section_error(report_type: &'static str, section: &str, error: &'static str) {
    metrics::counter!(
        "flybase_mcp_report_section_errors_total",
        "report_type" => report_type,
        "section" => section.to_string(),
        "error" => error,
    )
    .increment(1);
}

/// Count capability discovery lookups by retrieval mode (`hybrid`, `bm25_only`, `bm25_fallback`,
/// `unconfigured`) and outcome status (`matched`, `no_match`, `unconfigured`).
pub fn record_discovery_call(mode: &'static str, status: &'static str) {
    metrics::counter!(
        "flybase_mcp_discovery_calls_total",
        "mode" => mode,
        "status" => status,
    )
    .increment(1);
}

/// Bucket HTTP request paths to fixed route labels so attacker-chosen paths never enter metrics.
pub fn route_bucket(path: &str) -> &'static str {
    match path {
        "/mcp" => "/mcp",
        "/health" => "/health",
        "/metrics" => "/metrics",
        _ => "other",
    }
}

/// Axum middleware recording aggregate HTTP status-code counts by bounded route bucket, plus
/// pre-dispatch `/mcp` HTTP 400 rejections (distinguishing JSON-RPC `-32602` `invalid_params`
/// from other `bad_request` rejections).
pub async fn http_metrics_middleware(req: Request, next: Next) -> Response {
    let route = route_bucket(req.uri().path());
    let resp = next.run(req).await;
    let status = resp.status();
    metrics::counter!(
        "flybase_mcp_http_responses_total",
        "route" => route,
        "status" => status.as_u16().to_string(),
    )
    .increment(1);
    if route == "/mcp" && status == StatusCode::BAD_REQUEST {
        let (parts, body) = resp.into_parts();
        let peekable = body
            .size_hint()
            .upper()
            .is_some_and(|n| n <= MAX_BAD_REQUEST_PEEK_BYTES as u64);
        if peekable {
            match to_bytes(body, MAX_BAD_REQUEST_PEEK_BYTES).await {
                Ok(bytes) => {
                    let is_invalid_params = serde_json::from_slice::<serde_json::Value>(&bytes)
                        .ok()
                        .and_then(|v| v.get("error")?.get("code")?.as_i64())
                        == Some(-32602);
                    let kind = if is_invalid_params {
                        "invalid_params"
                    } else {
                        "bad_request"
                    };
                    record_protocol_error(kind, "unknown");
                    return Response::from_parts(parts, Body::from(bytes));
                }
                Err(_) => {
                    record_protocol_error("bad_request", "unknown");
                    return Response::from_parts(parts, Body::empty());
                }
            }
        }
        record_protocol_error("bad_request", "unknown");
        return Response::from_parts(parts, body);
    }
    resp
}

/// Custom Sentry transport factory enforcing no HTTP redirects (so `X-Sentry-Auth` cannot leak on
/// cross-host redirects) and short connect/request timeouts aligned with the shutdown budget.
struct TimedTransportFactory {
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl TimedTransportFactory {
    fn new(connect_timeout: Duration, request_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            request_timeout,
        }
    }
}

impl sentry::TransportFactory for TimedTransportFactory {
    fn create_transport_with_options(
        &self,
        options: sentry::TransportOptions,
    ) -> Arc<dyn sentry::Transport> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(self.connect_timeout)
            .timeout(self.request_timeout)
            .build()
            .expect("build reqwest client for error tracking");
        Arc::new(
            sentry::transports::ReqwestHttpTransportOptions::from(options)
                .with_client(client)
                .build(),
        )
    }
}

/// Build `sentry::ClientOptions` with strict allowlist scrubbing, disabled redirects, and bounded
/// HTTP timeouts aligned with `shutdown_timeout`.
pub fn build_sentry_options(
    dsn: &str,
    environment: &str,
    data_release: &str,
) -> Option<sentry::ClientOptions> {
    build_sentry_options_with_timeouts(
        dsn,
        environment,
        data_release,
        Duration::from_millis(500),
        Duration::from_millis(800),
        Duration::from_secs(1),
    )
}

fn build_sentry_options_with_timeouts(
    dsn: &str,
    environment: &str,
    data_release: &str,
    connect_timeout: Duration,
    request_timeout: Duration,
    shutdown_timeout: Duration,
) -> Option<sentry::ClientOptions> {
    let parsed: sentry::types::Dsn = match dsn.trim().parse() {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "invalid SENTRY_DSN; error tracking disabled");
            return None;
        }
    };
    let release_tag = data_release.to_string();
    let env_name = if environment.trim().is_empty() {
        "production".to_string()
    } else {
        environment.trim().to_string()
    };
    let mut opts = sentry::ClientOptions::default();
    opts.dsn = Some(parsed);
    opts.release = Some(format!("{SERVER_NAME}@{SERVER_VERSION}").into());
    opts.environment = Some(env_name.into());
    opts.send_default_pii = false;
    opts.attach_stacktrace = true;
    opts.max_breadcrumbs = 0;
    opts.shutdown_timeout = shutdown_timeout;
    opts.before_send = Some(Arc::new(move |event| {
        Some(scrub_event(event, &release_tag))
    }));
    opts.transport = Some(Arc::new(TimedTransportFactory::new(
        connect_timeout,
        request_timeout,
    )));
    Some(opts)
}

/// Install an enqueue-only panic hook (chaining the previous hook) so panics are reported with
/// redacted payloads and stack traces without calling blocking `client.flush(None)` on a Tokio worker.
fn install_nonblocking_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            capture_panic_nonblocking();
            prev(info);
        }));
    });
}

fn capture_panic_nonblocking() {
    if sentry::Hub::current().client().is_none() {
        return;
    }
    let mut ev = Event::new();
    ev.level = sentry::Level::Fatal;
    ev.message = Some("unhandled panic".into());
    ev.tags.insert("error_code".into(), "panic".into());
    ev.tags.insert("upstream".into(), "panic".into());
    ev.exception = vec![Exception {
        ty: "panic".into(),
        value: Some("redacted; see stacktrace".into()),
        stacktrace: sentry::integrations::backtrace::current_stacktrace(),
        ..Default::default()
    }]
    .into();
    sentry::capture_event(ev);
}

/// Initialize optional Sentry/GlitchTip error tracking. Returns `None` if `SENTRY_DSN` is unset or invalid.
pub fn init_error_tracking(
    dsn: Option<&str>,
    environment: &str,
    data_release: &str,
) -> Option<sentry::ClientInitGuard> {
    let raw = dsn.map(str::trim).filter(|s| !s.is_empty())?;
    let options = build_sentry_options(raw, environment, data_release)?;
    let guard = sentry::init(options);
    install_nonblocking_panic_hook();
    tracing::info!(
        release = %format!("{SERVER_NAME}@{SERVER_VERSION}"),
        environment = %environment,
        "error tracking enabled"
    );
    Some(guard)
}

/// Rebuild a brand-new outbound error event strictly from domain-validated allowlisted fields.
/// Drops all contexts, raw panic payloads, arbitrary messages, stack-frame locals/source context,
/// thread IDs/names, request metadata, user/IP info, breadcrumbs, extra maps, transaction names,
/// culprits, modules, and custom fingerprints.
pub fn scrub_event(event: Event<'static>, data_release: &str) -> Event<'static> {
    let mut clean = Event::new();
    clean.event_id = event.event_id;
    clean.level = event.level;
    clean.timestamp = event.timestamp;
    clean.platform = event.platform;
    clean.release = event.release;
    clean.environment = event.environment;

    for (k, v) in event.tags {
        if let Some(valid) = validate_tag(&k, &v) {
            clean.tags.insert(k, valid);
        }
    }
    clean
        .tags
        .insert("data_release".into(), sanitize_release_tag(data_release));
    clean.tags.insert(
        "server_version".into(),
        sanitize_release_tag(SERVER_VERSION),
    );

    if let Some(msg) = event.message {
        let fixed = ALLOWED_FAULT_SUMMARIES
            .iter()
            .copied()
            .find(|&allowed| allowed == msg.as_str())
            .unwrap_or("server fault (message redacted)");
        clean.message = Some(fixed.into());
    }

    let clean_exceptions: Vec<Exception> = event
        .exception
        .values
        .into_iter()
        .map(|exc| {
            let ty = if exc.ty == "panic" { "panic" } else { "error" };
            Exception {
                ty: ty.into(),
                value: Some("redacted; see stacktrace".into()),
                stacktrace: exc.stacktrace.map(scrub_stacktrace),
                ..Default::default()
            }
        })
        .collect();
    if !clean_exceptions.is_empty() {
        clean.exception = clean_exceptions.into();
    }

    // `sentry::capture_message` with `attach_stacktrace = true` places frames on `event.threads`.
    // Preserve only the scrubbed stacktrace and boolean flags, dropping thread IDs and names.
    let clean_threads: Vec<Thread> = event
        .threads
        .values
        .into_iter()
        .filter_map(|th| {
            let stacktrace = th.stacktrace.map(scrub_stacktrace)?;
            Some(Thread {
                current: th.current,
                crashed: th.crashed,
                stacktrace: Some(stacktrace),
                ..Default::default()
            })
        })
        .collect();
    if !clean_threads.is_empty() {
        clean.threads = clean_threads.into();
    }

    clean
}

fn allowed_tools() -> &'static HashSet<String> {
    static TOOLS: OnceLock<HashSet<String>> = OnceLock::new();
    TOOLS.get_or_init(|| {
        let mut set: HashSet<String> = crate::server::FlyBaseServer::all_tool_routers()
            .list_all()
            .into_iter()
            .map(|t| t.name.into_owned())
            .collect();
        set.insert("mcp_protocol".into());
        set.insert("health".into());
        set
    })
}

fn validate_tag(key: &str, value: &str) -> Option<String> {
    let trimmed = value.trim();
    match key {
        "tool" => allowed_tools()
            .contains(trimmed)
            .then(|| trimmed.to_string()),
        "upstream" => ALLOWED_UPSTREAMS
            .contains(&trimmed)
            .then(|| trimmed.to_string()),
        "error_code" => ALLOWED_ERROR_CODES
            .contains(&trimmed)
            .then(|| trimmed.to_string()),
        "sqlstate" => (trimmed.len() == 5 && trimmed.bytes().all(|b| b.is_ascii_alphanumeric()))
            .then(|| trimmed.to_string()),
        "http_status" => trimmed
            .parse::<u16>()
            .ok()
            .filter(|code| (100..=599).contains(code))
            .map(|code| code.to_string()),
        _ => None,
    }
}

fn sanitize_release_tag(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        .take(32)
        .collect();
    if clean.is_empty() {
        "unknown".into()
    } else {
        clean
    }
}

fn scrub_stacktrace(trace: Stacktrace) -> Stacktrace {
    let frames = trace
        .frames
        .into_iter()
        .map(|f| Frame {
            function: f.function,
            filename: f.filename,
            module: f.module,
            lineno: f.lineno,
            colno: f.colno,
            in_app: f.in_app,
            ..Default::default()
        })
        .collect();
    Stacktrace {
        frames,
        ..Default::default()
    }
}

/// Capture an unexpected server/backend fault to Sentry/GlitchTip with allowlisted tags only.
/// `summary` must be one of `ALLOWED_FAULT_SUMMARIES` — never user inputs, IDs, or raw bodies.
pub fn capture_backend_error(
    tool: &'static str,
    upstream: &'static str,
    error_code: &'static str,
    summary: &'static str,
    sqlstate: Option<&str>,
    http_status: Option<u16>,
) {
    if sentry::Hub::current().client().is_none() {
        return;
    }
    let mut ev = Event::new();
    ev.level = sentry::Level::Error;
    ev.message = Some(summary.into());
    ev.tags.insert("tool".into(), tool.into());
    ev.tags.insert("upstream".into(), upstream.into());
    ev.tags.insert("error_code".into(), error_code.into());
    if let Some(code) = sqlstate {
        ev.tags.insert("sqlstate".into(), code.into());
    }
    if let Some(status) = http_status {
        ev.tags.insert("http_status".into(), status.to_string());
    }
    if let Some(trace) = sentry::integrations::backtrace::current_stacktrace() {
        ev.threads = vec![Thread {
            current: true,
            crashed: false,
            stacktrace: Some(trace),
            ..Default::default()
        }]
        .into();
    }
    sentry::capture_event(ev);
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::collections::BTreeMap;
    use std::io::Read;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

    #[test]
    fn client_classification_and_version_normalization_are_deterministic_and_bounded() {
        assert_eq!(classify_client_family("claude-code"), "claude-code");
        assert_eq!(classify_client_family("Claude Desktop"), "claude-desktop");
        assert_eq!(classify_client_family("OpenAI Codex CLI"), "codex");
        assert_eq!(classify_client_family("Google Antigravity"), "antigravity");
        assert_eq!(classify_client_family("cursor-vscode"), "cursor");
        assert_eq!(classify_client_family("my-custom-bio-bot-999"), "other");
        assert_eq!(classify_client_family("   "), "unknown");

        assert_eq!(normalize_client_version("0.14.2"), "0.x");
        assert_eq!(normalize_client_version("v01.002.3-beta.2"), "1.x");
        assert_eq!(normalize_client_version("2.1.45"), "2.x");
        assert_eq!(normalize_client_version("5.0.0"), "5.x");
        assert_eq!(normalize_client_version("6.0.0"), "other");
        assert_eq!(normalize_client_version("9999.1"), "other");
        assert_eq!(normalize_client_version("dev-build"), "unknown");
        assert_eq!(normalize_client_version("   "), "unknown");

        assert_eq!(normalize_protocol_version("2025-11-25"), "2025-11-25");
        assert_eq!(normalize_protocol_version("2026-07-28"), "2026-07-28");
        assert_eq!(normalize_protocol_version("2099-12-31"), "other");
        assert_eq!(normalize_protocol_version("arbitrary"), "other");

        assert_eq!(route_bucket("/mcp"), "/mcp");
        assert_eq!(route_bucket("/health"), "/health");
        assert_eq!(route_bucket("/metrics"), "/metrics");
        assert_eq!(route_bucket("/wp-login.php"), "other");
    }

    #[test]
    fn scrub_event_enforces_domain_allowlists_and_drops_contexts_and_arbitrary_text() {
        let mut vars = BTreeMap::new();
        vars.insert(
            "user_query".into(),
            serde_json::json!("secret_unpublished_gene"),
        );

        let mut ev = Event::new();
        // Arbitrary message containing short sequence, email, IPv6, and auth token:
        ev.message = Some("arbitrary ACGT researcher@uni.edu 2001:db8::1 Bearer tok_1".into());
        ev.transaction = Some("/mcp?secret=123".into());
        ev.culprit = Some("secret_culprit".into());
        ev.fingerprint = vec!["secret-fp".into()].into();
        ev.request = Some(sentry::protocol::Request {
            url: Some("https://mcp.flybase.org/mcp?secret=abc".parse().unwrap()),
            ..Default::default()
        });
        ev.user = Some(sentry::protocol::User {
            ip_address: Some(sentry::protocol::IpAddress::Exact(
                "198.51.100.42".parse().unwrap(),
            )),
            email: Some("scientist@example.org".into()),
            ..Default::default()
        });
        ev.server_name = Some("internal-host-01".into());
        ev.contexts.insert(
            "os".into(),
            sentry::protocol::Context::Other({
                let mut m = BTreeMap::new();
                m.insert("name".into(), serde_json::json!("secret-os-info"));
                m
            }),
        );
        ev.extra.insert(
            "arguments".into(),
            serde_json::json!({"gene": "secret_gene"}),
        );
        // Arbitrary snake_case secret/sequence stuffed into `tool` tag must be rejected too!
        ev.tags
            .insert("tool".into(), "acgtacgt_private_token".into());
        ev.tags.insert("upstream".into(), "chado".into());
        ev.tags.insert("sqlstate".into(), "08006".into());
        ev.tags.insert("http_status".into(), "503".into());
        ev.tags
            .insert("user_query".into(), "unpublished gene".into());
        ev.threads = vec![Thread {
            id: Some("worker-secret-id".into()),
            name: Some("secret-thread-name".into()),
            current: true,
            crashed: false,
            stacktrace: Some(Stacktrace {
                frames: vec![Frame {
                    function: Some("flybase_mcp::error::ToolError::db".into()),
                    filename: Some("src/error.rs".into()),
                    lineno: Some(58),
                    context_line: Some("let secret = 1;".into()),
                    vars: vars.clone(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }]
        .into();

        let scrubbed = scrub_event(ev, "FB2026_03");
        assert_eq!(
            scrubbed.message.as_deref(),
            Some("server fault (message redacted)")
        );
        assert!(scrubbed.contexts.is_empty());
        assert!(scrubbed.request.is_none());
        assert!(scrubbed.user.is_none());
        assert!(scrubbed.server_name.is_none());
        assert!(scrubbed.transaction.is_none());
        assert!(scrubbed.culprit.is_none());
        assert!(!scrubbed.fingerprint.iter().any(|s| s.contains("secret-fp")));
        assert!(scrubbed.extra.is_empty());
        assert!(scrubbed.breadcrumbs.is_empty());
        // IP in `tool` tag rejected; valid `upstream`, `sqlstate`, `http_status` kept:
        assert!(!scrubbed.tags.contains_key("tool"));
        assert!(!scrubbed.tags.contains_key("user_query"));
        assert_eq!(
            scrubbed.tags.get("upstream").map(String::as_str),
            Some("chado")
        );
        assert_eq!(
            scrubbed.tags.get("sqlstate").map(String::as_str),
            Some("08006")
        );
        assert_eq!(
            scrubbed.tags.get("http_status").map(String::as_str),
            Some("503")
        );
        // Thread stacktrace kept without thread id/name or frame vars/context:
        assert_eq!(scrubbed.threads.values.len(), 1);
        let th = &scrubbed.threads.values[0];
        assert!(th.id.is_none());
        assert!(th.name.is_none());
        let frame = &th.stacktrace.as_ref().unwrap().frames[0];
        assert_eq!(
            frame.function.as_deref(),
            Some("flybase_mcp::error::ToolError::db")
        );
        assert!(frame.vars.is_empty());
        assert!(frame.context_line.is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backend_message_and_panic_envelopes_deliver_stack_frames_with_zero_secrets() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&server)
            .await;

        let addr = server.address();
        let dsn = format!("http://publickey@{addr}/1");
        let opts = build_sentry_options(&dsn, "test", "FB_TEST").expect("valid mock dsn");
        let client = sentry::Client::from_config(opts);

        let mut vars = BTreeMap::new();
        vars.insert(
            "secret_local".into(),
            serde_json::json!("NESTED_FRAME_SECRET_776655"),
        );

        let mut panic_ev = Event::new();
        panic_ev.level = sentry::Level::Fatal;
        panic_ev.message = Some("unhandled panic".into());
        panic_ev.transaction = Some("/mcp?token=TX_SECRET_11".into());
        panic_ev.culprit = Some("CULPRIT_SECRET_22".into());
        panic_ev.fingerprint = vec!["FP_SECRET_33".into()].into();
        panic_ev.user = Some(sentry::protocol::User {
            ip_address: Some(sentry::protocol::IpAddress::Exact(
                "203.0.113.77".parse().unwrap(),
            )),
            email: Some("scientist@example.org".into()),
            ..Default::default()
        });
        panic_ev.request = Some(sentry::protocol::Request {
            url: Some(
                "https://mcp.flybase.org/mcp?api_key=REQ_SECRET_44"
                    .parse()
                    .unwrap(),
            ),
            ..Default::default()
        });
        panic_ev.extra.insert(
            "payload".into(),
            serde_json::json!({"blast_token": "EXTRA_SECRET_55"}),
        );
        panic_ev.tags.insert("tool".into(), "blast_submit".into());
        panic_ev.tags.insert("error_code".into(), "panic".into());
        panic_ev
            .tags
            .insert("leaked_tag".into(), "TAG_SECRET_66".into());
        panic_ev.exception = vec![Exception {
            ty: "panic".into(),
            value: Some("panicked on short sequence ACGTACGT and PANIC_PAYLOAD_SECRET_99".into()),
            stacktrace: Some(Stacktrace {
                frames: vec![Frame {
                    function: Some("flybase_mcp::tools::blast::submit".into()),
                    filename: Some("src/tools/blast.rs".into()),
                    lineno: Some(123),
                    context_line: Some("SOURCE_CONTEXT_SECRET_00".into()),
                    vars,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }]
        .into();

        tokio::task::spawn_blocking(move || {
            let hub = Arc::new(sentry::Hub::new(
                Some(Arc::new(client)),
                Arc::new(sentry::Scope::default()),
            ));
            sentry::Hub::run(hub, || {
                // 1. Real production backend message path (exercises AttachStacktraceIntegration -> event.threads)
                capture_backend_error(
                    "get_report",
                    "chado",
                    "backend_unavailable",
                    "unexpected PostgreSQL error",
                    Some("08006"),
                    None,
                );
                // 2. Panic-shaped event stuffed with sensitive fields
                sentry::capture_event(panic_ev);
                if let Some(c) = sentry::Hub::current().client() {
                    c.flush(Some(Duration::from_secs(3)));
                }
            });
        })
        .await
        .expect("capture task completed");

        let received = server.received_requests().await.expect("requests recorded");
        assert!(
            received.len() >= 2,
            "expected both backend message and panic envelopes, got {}",
            received.len()
        );

        let mut bodies = Vec::new();
        for req in &received {
            let is_gzip = req
                .headers
                .get("content-encoding")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
            let mut s = String::new();
            if is_gzip {
                let mut dec = GzDecoder::new(req.body.as_slice());
                dec.read_to_string(&mut s).expect("valid gzip envelope");
            } else {
                s.push_str(&String::from_utf8_lossy(&req.body));
            }
            bodies.push(s);
        }
        let combined = bodies.join("\n");

        // Backend message envelope carries release, allowlisted tags, AND thread stack frames!
        let backend_env = bodies
            .iter()
            .find(|b| b.contains("unexpected PostgreSQL error"))
            .expect("backend message envelope received");
        assert!(
            backend_env.contains("\"tool\":\"get_report\""),
            "{backend_env}"
        );
        assert!(
            backend_env.contains("\"sqlstate\":\"08006\""),
            "{backend_env}"
        );
        assert!(
            backend_env.contains("\"threads\":") && backend_env.contains("\"frames\":["),
            "backend message missing scrubbed stack frames: {backend_env}"
        );

        assert!(
            combined.contains(&format!("{SERVER_NAME}@{SERVER_VERSION}")),
            "release missing: {combined}"
        );
        assert!(
            combined.contains("\"data_release\":\"FB_TEST\""),
            "{combined}"
        );
        assert!(
            combined.contains("flybase_mcp::tools::blast::submit"),
            "panic frame missing: {combined}"
        );

        for forbidden in [
            "TX_SECRET_11",
            "CULPRIT_SECRET_22",
            "FP_SECRET_33",
            "REQ_SECRET_44",
            "EXTRA_SECRET_55",
            "TAG_SECRET_66",
            "NESTED_FRAME_SECRET_776655",
            "PANIC_PAYLOAD_SECRET_99",
            "SOURCE_CONTEXT_SECRET_00",
            "203.0.113.77",
            "scientist@example.org",
            "ACGTACGT",
            "leaked_tag",
            "\"user\":",
            "\"request\":",
            "\"extra\":",
            "\"vars\":",
            "\"contexts\":",
        ] {
            assert!(
                !combined.contains(forbidden),
                "forbidden data `{forbidden}` leaked into Sentry envelope: {combined}"
            );
        }
    }

    #[test]
    fn offline_collector_and_panic_capture_do_not_block() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        drop(listener);

        let dsn = format!("http://publickey@127.0.0.1:{port}/1");
        let opts = build_sentry_options(&dsn, "test", "FB_TEST").expect("valid dsn");
        let client = sentry::Client::from_config(opts);

        let hub = Arc::new(sentry::Hub::new(
            Some(Arc::new(client)),
            Arc::new(sentry::Scope::default()),
        ));
        let started = std::time::Instant::now();
        sentry::Hub::run(hub.clone(), || {
            for _ in 0..3 {
                capture_backend_error(
                    "get_report",
                    "chado",
                    "backend_unavailable",
                    "unexpected PostgreSQL error",
                    Some("08006"),
                    None,
                );
            }
            capture_panic_nonblocking();
        });
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "offline collector stalled capture for {:?}",
            started.elapsed()
        );
        drop(hub);
    }

    #[test]
    fn blackholed_collector_close_completes_within_production_shutdown_budget() {
        // Accept TCP connections and hold them silently without writing any HTTP response.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind blackhole");
        let port = listener.local_addr().expect("local addr").port();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept() {
                let _ = tx.send(());
                held.push(stream);
            }
        });

        let dsn = format!("http://publickey@127.0.0.1:{port}/1");
        let opts = build_sentry_options(&dsn, "test", "FB_TEST").expect("valid dsn");
        let client = Arc::new(sentry::Client::from_config(opts));

        let hub = Arc::new(sentry::Hub::new(
            Some(client.clone()),
            Arc::new(sentry::Scope::default()),
        ));
        sentry::Hub::run(hub.clone(), || {
            // Saturate the 30-slot transport queue to exercise worst-case production close(None).
            for _ in 0..35 {
                capture_backend_error(
                    "get_report",
                    "chado",
                    "backend_unavailable",
                    "unexpected PostgreSQL error",
                    None,
                    None,
                );
            }
        });
        rx.recv_timeout(Duration::from_secs(2))
            .expect("transport must connect to blackhole listener");

        let close_started = std::time::Instant::now();
        client.close(None);
        drop(hub);
        assert!(
            close_started.elapsed() < Duration::from_secs(3),
            "blackholed collector hung production close(None) for {:?}",
            close_started.elapsed()
        );
    }

    #[test]
    fn invalid_params_reason_classifier_is_bounded_and_scrubs_user_text() {
        assert_eq!(
            classify_invalid_params_reason(
                "failed to deserialize parameters: unknown field `record_class`, expected `data_class`"
            ),
            "unknown_field"
        );
        assert_eq!(
            classify_invalid_params_reason("failed to deserialize parameters: missing field `id`"),
            "missing_field"
        );
        assert_eq!(
            classify_invalid_params_reason(
                "failed to deserialize parameters: invalid type: string \"Hsap\", expected a sequence"
            ),
            "wrong_type"
        );
        assert_eq!(
            classify_invalid_params_reason(
                "failed to deserialize parameters: invalid value: integer `-5`, expected u32"
            ),
            "wrong_type"
        );
        assert_eq!(
            classify_invalid_params_reason(
                "failed to deserialize parameters: unknown variant `rpkm`, expected `log_rpkm` or `expression_bins`"
            ),
            "unknown_variant"
        );
        assert_eq!(
            classify_invalid_params_reason(
                "failed to deserialize parameters: data did not match any variant of untagged enum Region"
            ),
            "unmatched_variant"
        );
        assert_eq!(
            classify_invalid_params_reason("some unexpected parser message with SECRET_GENE"),
            "other"
        );

        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "term_id": { "type": "string" }
            }
        });
        let schema_map = schema.as_object().unwrap();
        assert_eq!(
            extract_missing_schema_arg(
                "failed to deserialize parameters: missing field `term_id`",
                schema_map
            ),
            "term_id"
        );
        assert_eq!(
            extract_missing_schema_arg(
                "failed to deserialize parameters: missing field `SECRET_NOT_IN_SCHEMA`",
                schema_map
            ),
            "unknown"
        );
        assert_eq!(
            extract_missing_schema_arg(
                "failed to deserialize parameters: unknown field `term_id`",
                schema_map
            ),
            "unknown"
        );
    }
}
