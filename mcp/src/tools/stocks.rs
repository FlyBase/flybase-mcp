use crate::backends::cache::ResponseCache;
use crate::{
    backends::chado::Chado,
    error::{ToolError, ToolResult},
    limits::clamp_limit,
    output::{Envelope, complete, report_link},
    report::strip_markup,
    server::FlyBaseServer,
    tools::{
        resolve::{looks_like_fb_id, normalize_fb_prefix, resolve_ids, resolve_symbol_to_id},
        search::MAX_OFFSET,
    },
};
use rmcp::{
    ErrorData, handler::server::wrapper::Parameters, model::CallToolResult, tool, tool_router,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize, Serialize, JsonSchema, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Bloomington,
    Kyoto,
    Vdrc,
    NigFly,
    Korea,
    Flyorf,
    Ndssc,
}

impl Provider {
    pub const ALL: &[Provider] = &[
        Self::Bloomington,
        Self::Kyoto,
        Self::Vdrc,
        Self::NigFly,
        Self::Korea,
        Self::Flyorf,
        Self::Ndssc,
    ];
    /// The `stockcollection.uniquename` the stock report uses for the same centre.
    pub fn collection(self) -> &'static str {
        match self {
            Self::Bloomington => "Bloomington Drosophila Stock Center",
            Self::Kyoto => "Kyoto Stock Center",
            Self::Vdrc => "Vienna Drosophila Resource Center",
            Self::NigFly => "National Institute of Genetics Fly Stocks",
            Self::Korea => "Korea Drosophila Resource Center",
            Self::Flyorf => "FlyORF",
            Self::Ndssc => "National Drosophila Species Stock Center",
        }
    }
    /// The provider whose stockcollection name this is, so the FBst path speaks the same `provider` vocabulary.
    pub fn from_collection(name: &str) -> Option<Provider> {
        Self::ALL.iter().copied().find(|p| p.collection() == name)
    }
    /// The `center` value in gene.allele_stock and flybase.get_stocks.
    pub fn center(self) -> &'static str {
        match self {
            Self::Bloomington => "Bloomington",
            Self::Kyoto => "Kyoto",
            Self::Vdrc => "VDRC",
            Self::NigFly => "NIG-Fly",
            Self::Korea => "Korea",
            Self::Flyorf => "FlyORF",
            Self::Ndssc => "NDSSC",
        }
    }
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StocksParams {
    /// Gene, allele, insertion, aberration, balancer, construct, or stock ID (or unambiguous Dmel symbol, synonym, or CG/CR ID like dpp, rut, Notch, FM7c).
    pub id: String,
    /// GAL4 driver stocks only (ignored for a stock ID).
    pub gal4_only: Option<bool>,
    /// Stock centre filter.
    pub provider: Option<Provider>,
    /// Include up to 200 split-system combinations (default false: first page returns top 10 + total).
    pub include_split_systems: Option<bool>,
    /// Stocks per page (default 25, max 100).
    pub limit: Option<u32>,
    /// Stocks to skip (offset + limit <= 10,000).
    pub offset: Option<u32>,
}

fn stock_row(r: &tokio_postgres::Row) -> Value {
    let mut obj = serde_json::Map::new();
    if let Some(id) = r.get::<_, Option<String>>("id") {
        obj.insert("id".into(), json!(id));
    }
    if let Some(p) = r.get::<_, Option<String>>("provider") {
        obj.insert("provider".into(), json!(p));
    }
    if let Some(n) = r.get::<_, Option<String>>("stock_number") {
        obj.insert("stock_number".into(), json!(n));
    }
    if let Some(g) = r.get::<_, Option<String>>("genotype") {
        obj.insert("genotype".into(), json!(strip_markup(&g)));
    }
    if r.columns().iter().any(|c| c.name() == "allele_id") {
        if let Some(aid) = r.get::<_, Option<String>>("allele_id") {
            obj.insert("allele_id".into(), json!(aid));
        }
        if let Some(asym) = r.get::<_, Option<String>>("allele_symbol") {
            obj.insert("allele_symbol".into(), json!(strip_markup(&asym)));
        }
        if r.get::<_, Option<bool>>("via_regulatory_region") == Some(true) {
            obj.insert("via_regulatory_region".into(), json!(true));
        }
    }
    Value::Object(obj)
}

#[tool_router(router = tool_router_stocks, vis = "pub")]
impl FlyBaseServer {
    #[tool(
        name = "get_stocks",
        description = "Fly stocks from Bloomington, Kyoto, VDRC, NIG-Fly, Korea, FlyORF, and NDSSC for a gene, allele, insertion, aberration, balancer, construct, or stock (ID or unambiguous symbol), with optional GAL4-only or provider filter."
    )]
    pub async fn get_stocks(
        &self,
        Parameters(p): Parameters<StocksParams>,
    ) -> Result<CallToolResult, ErrorData> {
        const T: &str = "get_stocks";
        let started = std::time::Instant::now();
        let res = async {
            let key = ResponseCache::key(T, &p);
            self.caches
                .response
                .get_or_else(key, async {
                    let _permit = self.limits.light(T).await?;
                    self.stocks_impl(p).await
                })
                .await
        }
        .await;
        Ok(complete(T, started, res))
    }

    async fn stocks_impl(&self, p: StocksParams) -> ToolResult<CallToolResult> {
        const T: &str = "get_stocks";
        const CLASSES: &[&str] = &["FBgn", "FBal", "FBti", "FBab", "FBba", "FBtp", "FBst"];
        let input = normalize_fb_prefix(p.id.trim()).into_owned();
        if input.is_empty() || input.len() > 200 {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "id",
                message: "must be 1 to 200 characters".into(),
            });
        }
        let limit = clamp_limit(p.limit);
        let offset = i64::from(p.offset.unwrap_or(0));
        if offset + limit > MAX_OFFSET {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "offset",
                message: format!("offset + limit may not exceed {MAX_OFFSET}"),
            });
        }
        let fetch = limit + 1;
        let gal4 = p.gal4_only.unwrap_or(false);
        let provider: Option<String> = p.provider.map(|x| x.center().to_string());
        // A balancer symbol (FM7c, CyO, TM3) resolves through the name index before the ID path.
        let id = if looks_like_fb_id(&input) {
            if !CLASSES.contains(&&input[..4]) {
                return Err(ToolError::InvalidInput {
                    tool: T,
                    arg: "id",
                    message: format!(
                        "{input} is not a gene, allele, insertion, aberration, balancer, construct, or stock"
                    ),
                });
            }
            let st = resolve_ids(&self.chado, T, std::slice::from_ref(&input))
                .await?
                .remove(0);
            match st.status {
                "current" | "updated" => st.current_ids[0].clone(),
                _ => {
                    return Err(ToolError::NotFound {
                        tool: T,
                        message: format!("{input} is not a current FlyBase ID; use resolve"),
                    });
                }
            }
        } else {
            const ALLOWED_NAMES: &[&str] = &[
                "gene",
                "allele",
                "insertion",
                "aberration",
                "balancer",
                "construct",
                "stock",
            ];
            match resolve_symbol_to_id(
                &self.chado,
                T,
                "id",
                &input,
                Some("Dmel"),
                Some(ALLOWED_NAMES),
                false,
            )
            .await?
            {
                Some(resolved) => resolved,
                None => {
                    return Err(ToolError::NotFound {
                        tool: T,
                        message: format!(
                            "'{input}' did not match a FlyBase gene, allele, balancer, or stock; use resolve first"
                        ),
                    });
                }
            }
        };
        let class = &id[..4];
        if !CLASSES.contains(&class) {
            return Err(ToolError::InvalidInput {
                tool: T,
                arg: "id",
                message: format!(
                    "{id} is not a gene, allele, insertion, aberration, balancer, construct, or stock"
                ),
            });
        }
        let conn = self.chado.get(T).await?;
        let mut env = Envelope::new(T, &self.release)
            .link("report", report_link(&id))
            .field("id", json!(id))
            .field("offset", json!(offset));
        let (rows, total): (Vec<tokio_postgres::Row>, Option<i64>) = match class {
            "FBgn" => {
                let rows = Chado::query_on(
                    &conn,
                    T,
                    "stocks/gene",
                    &[&id, &gal4, &provider, &fetch, &offset],
                )
                .await?;
                let n = Chado::query_on(&conn, T, "stocks/gene_count", &[&id, &gal4, &provider])
                    .await?;
                (rows, n.first().map(|r| r.get::<_, i64>("n")))
            }
            "FBal" => (
                Chado::query_on(
                    &conn,
                    T,
                    "stocks/allele",
                    &[&id, &gal4, &provider, &fetch, &offset],
                )
                .await?,
                None,
            ),
            "FBst" => {
                // The stock report knows the collection name; map it to the same `provider` word the other paths use,
                // apply the provider filter, and say that gal4_only has no meaning for a single stock.
                let rows = Chado::query_on(&conn, T, "report/stock/identity", &[&id]).await?;
                let r = rows.first().ok_or_else(|| ToolError::NotFound {
                    tool: T,
                    message: format!("{id} not found"),
                })?;
                let collection = r.get::<_, Option<String>>("provider");
                let center = collection
                    .as_deref()
                    .and_then(Provider::from_collection)
                    .map(Provider::center);
                let stocks: Vec<Value> = if provider
                    .as_deref()
                    .is_some_and(|want| center != Some(want))
                {
                    Vec::new()
                } else {
                    vec![json!({
                        "id": id, "provider": center, "provider_name": collection,
                        "stock_number": r.get::<_, Option<String>>("stock_number"),
                        "genotype": r.get::<_, Option<String>>("genotype").map(|s| strip_markup(&s)),
                    })]
                };
                let summary = match stocks.first() {
                    Some(st) => format!(
                        "{id} is stock {} at {}.{}",
                        st["stock_number"].as_str().unwrap_or("?"),
                        st["provider"].as_str().unwrap_or("?"),
                        if gal4 {
                            " gal4_only does not apply to a stock ID."
                        } else {
                            ""
                        }
                    ),
                    None => format!(
                        "{id} is not held by {}.",
                        provider.as_deref().unwrap_or("?")
                    ),
                };
                return Ok(env
                    .summary(summary)
                    .field("stocks", json!(stocks))
                    .field("has_more", json!(false))
                    .finish());
            }
            _ => (
                Chado::query_on(
                    &conn,
                    T,
                    "stocks/feature",
                    &[&id, &gal4, &provider, &fetch, &offset],
                )
                .await?,
                None,
            ),
        };
        let has_more = rows.len() as i64 > limit;
        let stocks: Vec<Value> = rows.iter().take(limit as usize).map(stock_row).collect();
        if matches!(class, "FBgn" | "FBal")
            && (offset == 0 || p.include_split_systems.unwrap_or(false))
        {
            let r = Chado::query_on(&conn, T, "stocks/split_system", &[&id]).await?;
            let cap = if p.include_split_systems.unwrap_or(false) {
                r.len()
            } else {
                10
            };
            let combos: Vec<Value> = r
                .iter()
                .take(cap)
                .map(|r| {
                    let cid: String = r.get("id");
                    json!({
                        "id": cid, "symbol": r.get::<_, Option<String>>("symbol").map(|s| strip_markup(&s)),
                        "stocks_count": r.get::<_, Option<i64>>("stocks_count"),
                    })
                })
                .collect();
            let total_combos = r
                .first()
                .map(|row| row.get::<_, i64>("total_combos") as usize)
                .unwrap_or(0);
            if !combos.is_empty() {
                env = env.field("split_system_combinations", json!(combos));
                if total_combos > combos.len() {
                    env = env.field("split_system_total", json!(total_combos));
                }
            }
        }
        let filters = [
            gal4.then(|| "GAL4 drivers only".to_string()),
            provider.as_ref().map(|c| format!("provider {c}")),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(", ");
        let summary = format!(
            "{} stock(s) shown for {id}{}{}{}.",
            stocks.len(),
            match total {
                Some(n) => format!(" of {n}"),
                None => String::new(),
            },
            if has_more { " (more with offset)" } else { "" },
            if filters.is_empty() {
                String::new()
            } else {
                format!("; {filters}")
            }
        );
        if let Some(n) = total {
            env = env.field("total", json!(n));
        }
        Ok(env
            .summary(summary)
            .field("stocks", json!(stocks))
            .field("has_more", json!(has_more))
            .finish())
    }
}
