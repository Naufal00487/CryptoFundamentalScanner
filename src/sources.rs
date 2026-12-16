use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;
use tracing::warn;

use crate::eval::{window_from_sums, Window};

/// Deret harian: (unix timestamp 00:00 UTC, nilai), urut naik.
pub type Series = Vec<(i64, f64)>;

#[derive(Debug, Clone)]
pub struct Coin {
    /// ID CoinGecko, contoh "aave".
    pub id: String,
    /// Simbol huruf kecil, contoh "aave".
    pub symbol: String,
    pub name: String,
    pub rank: Option<u32>,
}

/// Satu baris dari `/protocols` DefiLlama (hanya field yang dipakai untuk mencocokkan koin).
#[derive(Debug, Clone)]
pub struct LlamaProto {
    pub id: String,
    pub gecko_id: Option<String>,
    pub parent: Option<String>,
}

/// Satu baris dari `/overview/fees` DefiLlama.
#[derive(Debug, Clone)]
pub struct FeeRow {
    pub is_parent: bool,
    /// slug DefiLlama (contoh "aave-v3"); untuk baris induk, slug induknya
    pub slug: Option<String>,
    /// slug induk, kalau baris ini anak dari sebuah parent protocol
    pub parent_slug: Option<String>,
    /// total 7 hari terakhir
    pub last7: Option<f64>,
    /// total 7 hari sebelumnya
    pub prev7: Option<f64>,
}

/// Koin top-N yang punya data fees di DefiLlama.
#[derive(Debug, Clone)]
pub struct Entry {
    pub coin: Coin,
    pub revenue: Option<Window>,
    pub holders: Option<Window>,
}

/// Ringkasan aktivitas DEX dari pool terbesar sebuah token (DexScreener). Hanya info tambahan, bukan kriteria.
#[derive(Debug, Clone, PartialEq)]
pub struct DexInfo {
    pub chain: String,
    pub dex: String,
    pub url: Option<String>,
    pub buys_h24: Option<u64>,
    pub sells_h24: Option<u64>,
    pub volume_h24: Option<f64>,
    pub liquidity_usd: Option<f64>,
    pub change_h24: Option<f64>,
    /// Total transaksi (buy + sell) 24 jam dari SEMUA pool token itu yang ketemu, bukan cuma pool terbesar.
    pub total_txns_h24: u64,
    /// Jumlah pool yang dijumlahkan.
    pub pools: usize,
    /// Alamat kontrak token (base token pool terbesar).
    pub token_address: String,
    /// Jumlah holder token di chain pool terbesar (CoinGecko/GeckoTerminal, beta). Hanya ada kalau COINGECKO_API_KEY terpasang.
    pub holders: Option<u64>,
    /// Persentase supply yang dipegang 10 holder teratas.
    pub holders_top10_pct: Option<f64>,
}

#[derive(Debug)]
pub struct HttpStatus {
    pub code: u16,
    pub body: String,
}

impl fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {} {}", self.code, self.body)
    }
}

impl std::error::Error for HttpStatus {}

/// Key ditolak (kadaluarsa, dicabut, atau salah): 401/403.
pub fn is_auth_error(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<HttpStatus>().is_some_and(|h| h.code == 401 || h.code == 403))
}

/// Error 4xx permanen (bukan rate limit/timeout): data memang tidak ada, bukan gangguan sesaat.
pub fn is_client_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<HttpStatus>()
            .is_some_and(|h| (400..500).contains(&h.code) && h.code != 429 && h.code != 408)
    })
}

pub struct Clients {
    http: reqwest::Client,
    cg_key: Option<String>,
    /// Jadi false kalau CoinGecko menolak key (kadaluarsa/dicabut); setelah itu bot jalan tanpa key.
    cg_key_ok: AtomicBool,
    cg_base: String,
    llama_base: String,
    cm_base: String,
    dex_base: String,
}

impl Clients {
    pub fn new(cg_key: Option<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .user_agent(concat!("crypto-fundamental-alert/", env!("CARGO_PKG_VERSION")))
            .build()?;
        // Bisa di-override lewat env, dipakai untuk tes dengan server tiruan.
        let base = |var: &str, default: &str| {
            std::env::var(var)
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| default.to_string())
        };
        Ok(Self {
            http,
            cg_key,
            cg_key_ok: AtomicBool::new(true),
            cg_base: base("COINGECKO_API_BASE", "https://api.coingecko.com/api/v3"),
            llama_base: base("LLAMA_API_BASE", "https://api.llama.fi"),
            cm_base: base("COINMETRICS_API_BASE", "https://api.coinmetrics.io/v4"),
            dex_base: base("DEXSCREENER_API_BASE", "https://api.dexscreener.com"),
        })
    }

    /// Key CoinGecko yang masih dianggap berlaku (None kalau tidak ada, atau sudah ditolak).
    fn active_cg_key(&self) -> Option<&str> {
        if self.cg_key_ok.load(Ordering::Relaxed) {
            self.cg_key.as_deref()
        } else {
            None
        }
    }

    /// True kalau key CoinGecko terpasang tapi ditolak, sehingga bot berjalan tanpa key.
    pub fn cg_key_rejected(&self) -> bool {
        self.cg_key.is_some() && !self.cg_key_ok.load(Ordering::Relaxed)
    }

    /// GET ke CoinGecko dengan key (kalau ada). Kalau key ditolak (401/403), langsung dicoba lagi tanpa key dan
    /// seterusnya jalan tanpa key, supaya key yang kadaluarsa tidak mematikan seluruh pemindaian.
    async fn cg_get(&self, url: String, query: &[(&str, &str)], retry_wait: Duration) -> Result<Value> {
        let build = |key: Option<&str>| {
            let mut r = self.http.get(&url).query(query);
            if let Some(k) = key {
                r = r.header("x-cg-demo-api-key", k);
            }
            r
        };
        let key = self.active_cg_key();
        match self.get_json(build(key), retry_wait).await {
            Err(e) if key.is_some() && is_auth_error(&e) => {
                if self.cg_key_ok.swap(false, Ordering::Relaxed) {
                    warn!("key CoinGecko ditolak ({e:#}); lanjut tanpa key (batas lebih ketat, data holders mati)");
                }
                self.get_json(build(None), retry_wait).await
            }
            other => other,
        }
    }

    /// GET JSON. Kena rate limit (429) dicoba ulang sekali setelah `retry_wait`.
    /// URL selalu dibuang dari error supaya API key tidak bocor ke log.
    async fn get_json(&self, req: reqwest::RequestBuilder, retry_wait: Duration) -> Result<Value> {
        let retry = req.try_clone();
        match self.get_json_once(req).await {
            Err(e) if e.downcast_ref::<HttpStatus>().is_some_and(|h| h.code == 429) => {
                tokio::time::sleep(retry_wait).await;
                match retry {
                    Some(r) => self.get_json_once(r).await,
                    None => Err(e),
                }
            }
            other => other,
        }
    }

    async fn get_json_once(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let resp = req.send().await.map_err(|e| e.without_url())?;
        let status = resp.status();
        if !status.is_success() {
            let mut body = resp.text().await.unwrap_or_default();
            if let Some(k) = &self.cg_key {
                body = body.replace(k.as_str(), "***");
            }
            let body: String = body.chars().take(200).collect();
            return Err(HttpStatus {
                code: status.as_u16(),
                body,
            }
            .into());
        }
        Ok(resp.json::<Value>().await.map_err(|e| e.without_url())?)
    }

    // ---------------------------------------------------------------- CoinGecko

    /// Top-N koin berdasarkan market cap. Endpoint publik CoinGecko tanpa key (~5 request/menit);
    /// dengan COINGECKO_API_KEY (Demo, gratis) lebih longgar.
    pub async fn top_coins(&self, n: usize) -> Result<Vec<Coin>> {
        const PER_PAGE: usize = 250;
        let pages = n.div_ceil(PER_PAGE);
        let gap = if self.active_cg_key().is_some() {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(13)
        };
        let mut out: Vec<Coin> = Vec::with_capacity(n);
        for page in 1..=pages {
            if page > 1 {
                tokio::time::sleep(gap).await;
            }
            let page_s = page.to_string();
            let v = self
                .cg_get(
                    format!("{}/coins/markets", self.cg_base),
                    &[
                        ("vs_currency", "usd"),
                        ("order", "market_cap_desc"),
                        ("per_page", "250"),
                        ("page", page_s.as_str()),
                        ("sparkline", "false"),
                    ],
                    Duration::from_secs(65),
                )
                .await
                .with_context(|| format!("coingecko coins/markets halaman {page}"))?;
            let rows = parse_coins(&v)?;
            let short = rows.len() < PER_PAGE;
            out.extend(rows);
            if short {
                break;
            }
        }
        if out.is_empty() {
            bail!("coingecko tidak mengembalikan koin sama sekali");
        }
        out.truncate(n);
        Ok(out)
    }

    // ---------------------------------------------------------------- DefiLlama

    pub async fn llama_protocols(&self) -> Result<Vec<LlamaProto>> {
        let v = self
            .get_json(
                self.http.get(format!("{}/protocols", self.llama_base)),
                Duration::from_secs(20),
            )
            .await
            .context("defillama /protocols")?;
        parse_llama_protocols(&v)
    }

    /// `data_type`: "dailyRevenue" atau "dailyHoldersRevenue". Semua protocol sekaligus, tanpa grafik.
    pub async fn fees_overview(&self, data_type: &str) -> Result<HashMap<String, FeeRow>> {
        let v = self
            .get_json(
                self.http
                    .get(format!("{}/overview/fees", self.llama_base))
                    .query(&[
                        ("excludeTotalDataChart", "true"),
                        ("excludeTotalDataChartBreakdown", "true"),
                        ("dataType", data_type),
                    ]),
                Duration::from_secs(20),
            )
            .await
            .with_context(|| format!("defillama overview/fees ({data_type})"))?;
        parse_fee_rows(&v).with_context(|| format!("defillama overview/fees ({data_type})"))
    }

    // ---------------------------------------------------------------- DexScreener

    /// Alamat kontrak token (semua chain) dari CoinGecko. Koin native (BTC, ETH, ...) tidak punya.
    async fn coin_contracts(&self, coin_id: &str) -> Result<Vec<String>> {
        let v = self
            .cg_get(
                format!("{}/coins/{coin_id}", self.cg_base),
                &[
                    ("localization", "false"),
                    ("tickers", "false"),
                    ("market_data", "false"),
                    ("community_data", "false"),
                    ("developer_data", "false"),
                    ("sparkline", "false"),
                ],
                Duration::from_secs(20),
            )
            .await
            .with_context(|| format!("coingecko coins/{coin_id}"))?;
        Ok(parse_platforms(&v))
    }

    /// Pool terbesar (berdasarkan likuiditas) dari semua alamat kontrak yang diberikan.
    async fn dex_info(&self, contracts: &[String]) -> Result<Option<DexInfo>> {
        let mut best: Option<DexInfo> = None;
        let mut total_txns = 0u64;
        let mut pools = 0usize;
        let mut last_err = None;
        let mut any_ok = false;
        for (i, addr) in contracts.iter().enumerate() {
            if i > 0 {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            let res = self
                .get_json(
                    self.http
                        .get(format!("{}/latest/dex/search", self.dex_base))
                        .query(&[("q", addr.as_str())]),
                    Duration::from_secs(10),
                )
                .await;
            match res {
                Ok(v) => {
                    any_ok = true;
                    if let Some(info) = pick_best_pair(&v, addr) {
                        total_txns += info.total_txns_h24;
                        pools += info.pools;
                        let better = match &best {
                            None => true,
                            Some(b) => info.liquidity_usd.unwrap_or(0.0) > b.liquidity_usd.unwrap_or(0.0),
                        };
                        if better {
                            best = Some(info);
                        }
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
        if let Some(b) = best.as_mut() {
            b.total_txns_h24 = total_txns;
            b.pools = pools;
        }
        match (best, any_ok, last_err) {
            (Some(b), _, _) => Ok(Some(b)),
            (None, true, _) => Ok(None),
            (None, false, Some(e)) => Err(e).context("dexscreener search"),
            (None, false, None) => Ok(None),
        }
    }

    /// Info aktivitas DEX untuk sebuah koin. Hanya pelengkap pesan, jadi gagal apa pun = None (tidak mengganggu alur utama).
    pub async fn dex_activity(&self, coin_id: &str) -> Option<DexInfo> {
        let contracts = match self.coin_contracts(coin_id).await {
            Ok(c) if !c.is_empty() => c,
            Ok(_) => return None,
            Err(e) => {
                warn!(coin = %coin_id, "info DEX dilewati (kontrak): {e:#}");
                return None;
            }
        };
        let mut info = match self.dex_info(&contracts).await {
            Ok(Some(info)) => info,
            Ok(None) => return None,
            Err(e) => {
                warn!(coin = %coin_id, "info DEX dilewati: {e:#}");
                return None;
            }
        };
        // Jumlah holder (beta). Hanya kalau ada key CoinGecko dan chain-nya dikenal; gagal = abaikan saja.
        if let Some(net) = onchain_network(&info.chain) {
            match self.holders_count(net, &info.token_address).await {
                Ok(Some((count, top10))) => {
                    info.holders = Some(count);
                    info.holders_top10_pct = top10;
                }
                Ok(None) => {}
                Err(e) => warn!(coin = %coin_id, "jumlah holder dilewati: {e:#}"),
            }
        }
        Some(info)
    }

    /// Jumlah holder token dari endpoint onchain CoinGecko (GeckoTerminal). Perlu Demo key (gratis); tanpa key = None.
    async fn holders_count(&self, network: &str, address: &str) -> Result<Option<(u64, Option<f64>)>> {
        if self.active_cg_key().is_none() {
            return Ok(None);
        }
        let v = self
            .cg_get(
                format!("{}/onchain/networks/{network}/tokens/{address}/info", self.cg_base),
                &[],
                Duration::from_secs(20),
            )
            .await
            .with_context(|| format!("coingecko onchain token info ({network})"))?;
        Ok(parse_holders(&v))
    }

    // -------------------------------------------------------------- Coin Metrics

    /// Active addresses harian (AdrActCnt) dari Coin Metrics Community API. Bisa kosong kalau asset tidak punya data.
    pub async fn users_series(&self, asset: &str) -> Result<Series> {
        let v = self
            .get_json(
                self.http
                    .get(format!("{}/timeseries/asset-metrics", self.cm_base))
                    .query(&[
                        ("assets", asset),
                        ("metrics", "AdrActCnt"),
                        ("frequency", "1d"),
                        ("paging_from", "end"),
                        ("page_size", "40"),
                        ("format", "json"),
                    ]),
                Duration::from_secs(7),
            )
            .await
            .with_context(|| format!("coinmetrics AdrActCnt ({asset})"))?;
        parse_coinmetrics(&v, "AdrActCnt")
    }

    /// Nama lengkap asset di Coin Metrics, untuk memastikan simbol tidak menunjuk proyek lain.
    pub async fn coinmetrics_full_name(&self, asset: &str) -> Result<Option<String>> {
        let v = self
            .get_json(
                self.http
                    .get(format!("{}/reference-data/assets", self.cm_base))
                    .query(&[("assets", asset)]),
                Duration::from_secs(7),
            )
            .await
            .with_context(|| format!("coinmetrics reference-data ({asset})"))?;
        Ok(v.pointer("/data/0/full_name")
            .and_then(Value::as_str)
            .map(str::to_string))
    }
}

// ------------------------------------------------------------------ parsing

fn lenient_f64(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn id_string(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

pub fn parse_coins(v: &Value) -> Result<Vec<Coin>> {
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow!("coingecko: respons bukan array"))?;
    Ok(arr
        .iter()
        .filter_map(|c| {
            let id = c.get("id")?.as_str()?.to_string();
            let symbol = c.get("symbol")?.as_str()?.to_lowercase();
            let name = c
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_string();
            let rank = c
                .get("market_cap_rank")
                .and_then(Value::as_u64)
                .map(|r| r as u32);
            Some(Coin {
                id,
                symbol,
                name,
                rank,
            })
        })
        .collect())
}

pub fn parse_llama_protocols(v: &Value) -> Result<Vec<LlamaProto>> {
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow!("defillama /protocols: respons bukan array"))?;
    let out: Vec<LlamaProto> = arr
        .iter()
        .filter_map(|p| {
            Some(LlamaProto {
                id: id_string(p.get("id"))?,
                gecko_id: p
                    .get("gecko_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
                parent: p
                    .get("parentProtocol")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            })
        })
        .collect();
    if !out.iter().any(|p| p.gecko_id.is_some()) {
        bail!("defillama /protocols: tidak ada satupun gecko_id, format API mungkin berubah");
    }
    Ok(out)
}

/// Baris fees dari `protocols[]`. Kalau ada `childProtocols`, anak-anaknya ikut dikumpulkan.
pub fn parse_fee_rows(v: &Value) -> Result<HashMap<String, FeeRow>> {
    let arr = v
        .get("protocols")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("field protocols tidak ada"))?;
    let mut out = HashMap::new();
    for p in arr {
        collect_fee_row(p, &mut out, None);
    }
    if out.is_empty() {
        bail!("daftar protocols kosong");
    }
    Ok(out)
}

fn collect_fee_row(p: &Value, out: &mut HashMap<String, FeeRow>, parent_hint: Option<&str>) {
    let children = p.get("childProtocols").and_then(Value::as_array);
    let own_slug = p.get("slug").and_then(Value::as_str).map(str::to_string);
    let mut my_slug = own_slug.clone();
    if let Some(id) = id_string(p.get("defillamaId").or_else(|| p.get("id"))) {
        let is_parent = id.starts_with("parent#") || children.is_some_and(|c| !c.is_empty());
        if my_slug.is_none() {
            my_slug = id.strip_prefix("parent#").map(str::to_string);
        }
        let parent_slug = p
            .get("parentProtocol")
            .and_then(Value::as_str)
            .and_then(|x| x.strip_prefix("parent#"))
            .map(str::to_string)
            .or_else(|| parent_hint.map(str::to_string));
        out.entry(id).or_insert(FeeRow {
            is_parent,
            slug: my_slug.clone(),
            parent_slug,
            last7: p.get("total7d").and_then(lenient_f64),
            prev7: p.get("total14dto7d").and_then(lenient_f64),
        });
    }
    if let Some(ch) = children {
        for c in ch.iter().filter(|c| c.is_object()) {
            collect_fee_row(c, out, my_slug.as_deref());
        }
    }
}

/// ID chain DexScreener -> ID network di endpoint onchain CoinGecko/GeckoTerminal. None = chain tidak dikenal.
pub fn onchain_network(dex_chain: &str) -> Option<&'static str> {
    Some(match dex_chain {
        "ethereum" => "eth",
        "bsc" => "bsc",
        "base" => "base",
        "solana" => "solana",
        "polygon" => "polygon_pos",
        "arbitrum" => "arbitrum",
        "optimism" => "optimism",
        "avalanche" => "avax",
        "linea" => "linea",
        "zksync" => "zksync",
        "unichain" => "unichain",
        "hyperevm" => "hyperevm",
        "ton" => "ton",
        "sui" => "sui-network",
        "ronin" => "ronin",
        _ => return None,
    })
}

/// `data.attributes.holders` dari token info: (jumlah holder, persen supply milik top 10). None kalau datanya belum ada.
pub fn parse_holders(v: &Value) -> Option<(u64, Option<f64>)> {
    let h = v.pointer("/data/attributes/holders")?;
    let count = match h.get("count")? {
        Value::Number(n) => n.as_u64()?,
        Value::String(s) => s.trim().parse().ok()?,
        _ => return None,
    };
    let top10 = h.pointer("/distribution_percentage/top_10").and_then(lenient_f64);
    Some((count, top10))
}

/// `platforms` dari `/coins/{id}`: {"ethereum": "0x...", "base": "0x...", "": ""}. Maksimal 5 alamat unik.
pub fn parse_platforms(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(map) = v.get("platforms").and_then(Value::as_object) {
        for addr in map.values().filter_map(Value::as_str) {
            let addr = addr.trim();
            if !addr.is_empty() && !out.iter().any(|a| a == addr) {
                out.push(addr.to_string());
            }
        }
    }
    out.truncate(5);
    out
}

/// Dari hasil pencarian DexScreener, ambil pool dengan likuiditas terbesar yang BASE token-nya persis `address`
/// (pool lain yang cuma kebetulan memuat alamat itu, atau token tiruan, diabaikan).
pub fn pick_best_pair(v: &Value, address: &str) -> Option<DexInfo> {
    let liq = |p: &Value| p.pointer("/liquidity/usd").and_then(lenient_f64).unwrap_or(0.0);
    let txns = |p: &Value| {
        p.pointer("/txns/h24/buys").and_then(Value::as_u64).unwrap_or(0)
            + p.pointer("/txns/h24/sells").and_then(Value::as_u64).unwrap_or(0)
    };
    let matched: Vec<&Value> = v
        .get("pairs")?
        .as_array()?
        .iter()
        .filter(|p| {
            p.pointer("/baseToken/address")
                .and_then(Value::as_str)
                .is_some_and(|a| a.eq_ignore_ascii_case(address))
        })
        .collect();
    let p = matched.iter().copied().max_by(|a, b| liq(a).total_cmp(&liq(b)))?;
    Some(DexInfo {
        chain: p.get("chainId")?.as_str()?.to_string(),
        dex: p.get("dexId").and_then(Value::as_str).unwrap_or("?").to_string(),
        url: p.get("url").and_then(Value::as_str).map(str::to_string),
        buys_h24: p.pointer("/txns/h24/buys").and_then(Value::as_u64),
        sells_h24: p.pointer("/txns/h24/sells").and_then(Value::as_u64),
        volume_h24: p.pointer("/volume/h24").and_then(lenient_f64),
        liquidity_usd: p.pointer("/liquidity/usd").and_then(lenient_f64),
        change_h24: p.pointer("/priceChange/h24").and_then(lenient_f64),
        total_txns_h24: matched.iter().map(|p| txns(p)).sum(),
        pools: matched.len(),
        token_address: p
            .pointer("/baseToken/address")
            .and_then(Value::as_str)
            .unwrap_or(address)
            .to_string(),
        holders: None,
        holders_top10_pct: None,
    })
}

/// Respons Coin Metrics: `{"data":[{"asset":"eth","time":"2026-11-30T00:00:00.000000000Z","AdrActCnt":"812345"}]}`
/// (nilai berupa string; baris tanpa metrik dilewati). Hasil kosong = asset tidak punya data.
pub fn parse_coinmetrics(v: &Value, metric: &str) -> Result<Series> {
    let rows = v
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("coinmetrics: field data tidak ada"))?;
    let mut out: Series = rows
        .iter()
        .filter_map(|r| {
            let ts = r.get("time")?.as_str().and_then(parse_date_prefix)?;
            let val = lenient_f64(r.get(metric)?)?;
            Some((ts, val))
        })
        .collect();
    out.sort_by_key(|p| p.0);
    Ok(out)
}

/// "2026-11-30" atau "2026-11-30T00:00:00Z" -> unix timestamp 00:00 UTC.
fn parse_date_prefix(s: &str) -> Option<i64> {
    let d = s.get(..10)?;
    let mut it = d.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let day: i64 = it.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&day) {
        return None;
    }
    Some(days_from_civil(y, m, day) * 86_400)
}

// Algoritma Howard Hinnant: tanggal kalender -> hari sejak 1970-01-01.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

// ------------------------------------------------------------ gabung data

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Nama dianggap sama kalau identik atau salah satunya memuat yang lain (contoh "Lido DAO" vs "Lido DAO Token").
pub fn names_match(a: &str, b: &str) -> bool {
    let (a, b) = (normalize(a), normalize(b));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b || (a.len() >= 3 && b.len() >= 3 && (a.contains(&b) || b.contains(&a)))
}

fn sum_rows<'a>(rows: impl Iterator<Item = &'a FeeRow>) -> Option<(f64, f64)> {
    let (mut n, mut a, mut b) = (0usize, 0.0, 0.0);
    for r in rows {
        if let (Some(x), Some(y)) = (r.last7, r.prev7) {
            a += x;
            b += y;
            n += 1;
        }
    }
    (n > 0).then_some((a, b))
}

/// Jumlahkan semua produk protocol milik satu token. Pakai baris "anak" (leaf); kalau yang tersedia
/// hanya baris induk (agregat), pakai itu. Baris induk tidak ikut dijumlah bersama anaknya (anti dobel hitung).
fn aggregate(
    ids: &HashSet<&str>,
    parents: &HashSet<&str>,
    rows: &HashMap<String, FeeRow>,
) -> Option<Window> {
    let leaves = ids
        .iter()
        .filter_map(|id| rows.get(*id))
        .filter(|r| !r.is_parent);
    let (a, b) = sum_rows(leaves).or_else(|| {
        let ps = ids
            .iter()
            .chain(parents.iter())
            .filter_map(|id| rows.get(*id))
            .filter(|r| r.is_parent);
        sum_rows(ps)
    })?;
    Some(window_from_sums(a, b))
}

/// Jumlahkan baris fees berdasarkan slug DefiLlama yang ditentukan sendiri (untuk koin yang gagal dicocokkan otomatis).
/// Slug induk (contoh "aave") ikut mengambil semua anaknya; baris induk tidak dijumlah bersama anaknya.
fn aggregate_by_slugs(slugs: &[String], rows: &HashMap<String, FeeRow>) -> Option<Window> {
    let named = |x: &Option<String>| x.as_deref().is_some_and(|x| slugs.iter().any(|s| s == x));
    let leaves = rows
        .values()
        .filter(|r| !r.is_parent && (named(&r.slug) || named(&r.parent_slug)));
    let (a, b) = sum_rows(leaves)
        .or_else(|| sum_rows(rows.values().filter(|r| r.is_parent && named(&r.slug))))?;
    Some(window_from_sums(a, b))
}

/// Cocokkan top-N koin (CoinGecko) ke data fees DefiLlama lewat `gecko_id`.
/// `slug_overrides` (ID CoinGecko -> slug DefiLlama) menggantikan pencocokan otomatis untuk koin tertentu.
/// Hanya koin yang punya data revenue atau holders revenue yang dikembalikan, urut sesuai ranking.
pub fn build_universe(
    coins: &[Coin],
    protos: &[LlamaProto],
    revenue: &HashMap<String, FeeRow>,
    holders: &HashMap<String, FeeRow>,
    slug_overrides: &HashMap<String, Vec<String>>,
) -> Vec<Entry> {
    let mut groups: HashMap<&str, (HashSet<&str>, HashSet<&str>)> = HashMap::new();
    for p in protos {
        if let Some(g) = p.gecko_id.as_deref() {
            let e = groups.entry(g).or_default();
            e.0.insert(p.id.as_str());
            if let Some(par) = p.parent.as_deref() {
                e.1.insert(par);
            }
        }
    }
    coins
        .iter()
        .filter_map(|c| {
            let (rev, hold) = if let Some(slugs) = slug_overrides.get(&c.id) {
                (aggregate_by_slugs(slugs, revenue), aggregate_by_slugs(slugs, holders))
            } else {
                let (ids, parents) = groups.get(c.id.as_str())?;
                (aggregate(ids, parents, revenue), aggregate(ids, parents, holders))
            };
            if rev.is_none() && hold.is_none() {
                return None;
            }
            Some(Entry {
                coin: c.clone(),
                revenue: rev,
                holders: hold,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn civil_dates() {
        assert_eq!(parse_date_prefix("1970-01-01"), Some(0));
        assert_eq!(parse_date_prefix("2000-03-01"), Some(11_017 * 86_400));
        assert_eq!(
            parse_date_prefix("2026-12-03T00:00:00.000000000Z"),
            parse_date_prefix("2026-12-03")
        );
        assert_eq!(parse_date_prefix("bukan tanggal"), None);
    }

    #[test]
    fn parses_coinmetrics_response() {
        let v = json!({"data": [
            {"asset": "eth", "time": "2026-11-30T00:00:00.000000000Z", "AdrActCnt": "812345"},
            {"asset": "eth", "time": "2026-11-29T00:00:00.000000000Z", "AdrActCnt": "790000"},
            {"asset": "eth", "time": "2026-11-28T00:00:00.000000000Z"}
        ]});
        let s = parse_coinmetrics(&v, "AdrActCnt").unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].1, 790_000.0); // terurut naik
        assert_eq!(s[1], (parse_date_prefix("2026-11-30").unwrap(), 812_345.0));

        // kosong = asset tanpa data (bukan error); tanpa field data = format salah
        assert!(parse_coinmetrics(&json!({"data": []}), "AdrActCnt").unwrap().is_empty());
        assert!(parse_coinmetrics(&json!({"error": {"type": "forbidden"}}), "AdrActCnt").is_err());
    }

    #[test]
    fn parses_coins() {
        let v = json!([
            {"id": "bitcoin", "symbol": "BTC", "name": "Bitcoin", "market_cap_rank": 1},
            {"id": "x", "symbol": "x"},
            {"symbol": "tanpa-id"}
        ]);
        let c = parse_coins(&v).unwrap();
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].symbol, "btc");
        assert_eq!(c[0].rank, Some(1));
        assert_eq!(c[1].name, "x");
        assert!(parse_coins(&json!({})).is_err());
    }

    #[test]
    fn name_matching() {
        assert!(names_match("Aave", "AAVE"));
        assert!(names_match("Lido DAO", "Lido DAO Token"));
        assert!(names_match("Maker", "MakerDAO"));
        assert!(!names_match("ApeCoin", "Ape Finance Something"));
        assert!(!names_match("", "Aave"));
    }

    fn proto(id: &str, gecko: &str, parent: Option<&str>) -> LlamaProto {
        LlamaProto {
            id: id.into(),
            gecko_id: Some(gecko.into()),
            parent: parent.map(str::to_string),
        }
    }

    fn row(parent: bool, last: f64, prev: f64) -> FeeRow {
        FeeRow {
            is_parent: parent,
            slug: None,
            parent_slug: None,
            last7: Some(last),
            prev7: Some(prev),
        }
    }

    fn coin(id: &str, rank: u32) -> Coin {
        Coin {
            id: id.into(),
            symbol: id.into(),
            name: id.into(),
            rank: Some(rank),
        }
    }

    #[test]
    fn universe_sums_children_without_double_counting_parent() {
        let coins = vec![coin("bitcoin", 1), coin("aave", 2)];
        let protos = vec![
            proto("111", "aave", Some("parent#aave")),
            proto("222", "aave", Some("parent#aave")),
            proto("9", "tidak-ada-di-top", None),
        ];
        let mut rev = HashMap::new();
        rev.insert("111".to_string(), row(false, 700.0, 500.0));
        rev.insert("222".to_string(), row(false, 700.0, 550.0));
        // baris induk agregat tidak boleh ikut dijumlah
        rev.insert("parent#aave".to_string(), row(true, 1400.0, 1050.0));

        let u = build_universe(&coins, &protos, &rev, &HashMap::new(), &HashMap::new());
        assert_eq!(u.len(), 1, "bitcoin tidak punya data fees");
        let w = u[0].revenue.unwrap();
        assert!((w.last_avg - 200.0).abs() < 1e-9);
        assert!((w.prev_avg - 150.0).abs() < 1e-9);
        assert!(u[0].holders.is_none());
    }

    #[test]
    fn universe_falls_back_to_parent_row_when_no_leaf_rows() {
        let coins = vec![coin("uniswap", 5)];
        let protos = vec![proto("301", "uniswap", Some("parent#uniswap"))];
        let mut rev = HashMap::new();
        rev.insert("parent#uniswap".to_string(), row(true, 700.0, 350.0));
        let u = build_universe(&coins, &protos, &rev, &HashMap::new(), &HashMap::new());
        assert_eq!(u.len(), 1);
        assert!((u[0].revenue.unwrap().last_avg - 100.0).abs() < 1e-9);
    }

    #[test]
    fn parses_fee_rows_flat_and_nested() {
        let v = json!({"protocols": [
            {"defillamaId": "3", "name": "Curve DEX", "parentProtocol": "parent#curve-finance",
             "total7d": 70.0, "total14dto7d": 35.0},
            {"defillamaId": "parent#uniswap", "total7d": 300.0, "total14dto7d": 200.0, "childProtocols": [
                {"defillamaId": "301", "total7d": 100.0, "total14dto7d": 80.0},
                {"id": "302", "total7d": null, "total14dto7d": 120.0}
            ]}
        ]});
        let r = parse_fee_rows(&v).unwrap();
        assert_eq!(r.len(), 4);
        assert!(!r["3"].is_parent);
        assert!(r["parent#uniswap"].is_parent);
        assert!(!r["301"].is_parent);
        assert_eq!(r["302"].last7, None);
        assert!(parse_fee_rows(&json!({"protocols": []})).is_err());
    }

    #[test]
    fn fee_rows_carry_slugs_and_parent_hints() {
        let v = json!({"protocols": [
            {"defillamaId": "10", "slug": "aave-v3", "parentProtocol": "parent#aave", "total7d": 1.0, "total14dto7d": 1.0},
            {"defillamaId": "parent#uniswap", "slug": "uniswap", "total7d": 3.0, "total14dto7d": 2.0, "childProtocols": [
                {"defillamaId": "301", "slug": "uniswap-v3", "total7d": 1.0, "total14dto7d": 1.0},
                {"defillamaId": "302", "total7d": 2.0, "total14dto7d": 1.0}
            ]}
        ]});
        let r = parse_fee_rows(&v).unwrap();
        assert_eq!(r["10"].slug.as_deref(), Some("aave-v3"));
        assert_eq!(r["10"].parent_slug.as_deref(), Some("aave"));
        assert_eq!(r["parent#uniswap"].slug.as_deref(), Some("uniswap"));
        // anak bersarang tanpa parentProtocol mewarisi slug induknya
        assert_eq!(r["301"].parent_slug.as_deref(), Some("uniswap"));
        assert_eq!(r["302"].parent_slug.as_deref(), Some("uniswap"));
    }

    #[test]
    fn slug_override_rescues_coins_that_gecko_join_misses() {
        let coins = vec![coin("hyperliquid", 10), coin("uniswap", 20), coin("ghost", 30)];
        let protos: Vec<LlamaProto> = vec![]; // tidak ada pencocokan otomatis sama sekali
        let mk = |slug: &str, parent: Option<&str>, is_parent: bool, last: f64, prev: f64| FeeRow {
            is_parent,
            slug: Some(slug.into()),
            parent_slug: parent.map(str::to_string),
            last7: Some(last),
            prev7: Some(prev),
        };
        let mut rev = HashMap::new();
        rev.insert("7777".into(), mk("hyperliquid", None, false, 700.0, 350.0));
        rev.insert("301".into(), mk("uniswap-v3", Some("uniswap"), false, 70.0, 70.0));
        rev.insert("302".into(), mk("uniswap-v4", Some("uniswap"), false, 70.0, 70.0));
        rev.insert("parent#uniswap".into(), mk("uniswap", None, true, 140.0, 140.0)); // jangan dobel

        let none = build_universe(&coins, &protos, &rev, &HashMap::new(), &HashMap::new());
        assert!(none.is_empty(), "tanpa override tidak ada yang cocok");

        let mut ov = HashMap::new();
        ov.insert("hyperliquid".to_string(), vec!["hyperliquid".to_string()]);
        ov.insert("uniswap".to_string(), vec!["uniswap".to_string()]);
        let u = build_universe(&coins, &protos, &rev, &HashMap::new(), &ov);
        assert_eq!(u.len(), 2);
        assert!((u[0].revenue.unwrap().last_avg - 100.0).abs() < 1e-9);
        assert!((u[0].revenue.unwrap().growth_pct.unwrap() - 100.0).abs() < 1e-9);
        assert!((u[1].revenue.unwrap().last_avg - 20.0).abs() < 1e-9, "anak dijumlah 140/7, induk tidak ikut");
    }

    #[test]
    fn platforms_are_deduped_and_empty_ones_skipped() {
        let v = json!({"platforms": {"": "", "ethereum": "0xAAA", "base": "0xAAA", "solana": " So111 "}});
        let p = parse_platforms(&v);
        assert_eq!(p.len(), 2);
        assert!(p.contains(&"0xAAA".to_string()) && p.contains(&"So111".to_string()));
        assert!(parse_platforms(&json!({"platforms": {"": ""}})).is_empty());
        assert!(parse_platforms(&json!({})).is_empty());
    }

    #[test]
    fn best_pair_is_biggest_pool_of_the_exact_token() {
        let v = json!({"pairs": [
            {"chainId": "ethereum", "dexId": "uniswap", "url": "https://dexscreener.com/ethereum/0xkecil",
             "baseToken": {"address": "0xAbC"}, "txns": {"h24": {"buys": 5, "sells": 6}},
             "volume": {"h24": 100.0}, "liquidity": {"usd": 5000.0}},
            {"chainId": "base", "dexId": "aerodrome", "url": "https://dexscreener.com/base/0xbesar",
             "baseToken": {"address": "0xabc"}, "txns": {"h24": {"buys": 1272, "sells": 1851}},
             "volume": {"h24": 259960.5}, "liquidity": {"usd": 126200.0}, "priceChange": {"h24": 14.5}},
            {"chainId": "bsc", "dexId": "pancake", "baseToken": {"address": "0xTOKENPALSU"},
             "liquidity": {"usd": 9000000.0}}
        ]});
        let b = pick_best_pair(&v, "0xABC").unwrap();
        assert_eq!((b.chain.as_str(), b.dex.as_str()), ("base", "aerodrome"));
        assert_eq!((b.buys_h24, b.sells_h24), (Some(1272), Some(1851)));
        assert_eq!(b.liquidity_usd, Some(126_200.0));
        assert_eq!(b.change_h24, Some(14.5));
        // total mencakup SEMUA pool token yang sama (5+6 dan 1272+1851), token palsu tidak ikut
        assert_eq!((b.total_txns_h24, b.pools), (3134, 2));
        assert_eq!(b.token_address, "0xabc");
        assert_eq!(b.holders, None);
        assert!(pick_best_pair(&v, "0xtidakada").is_none());
        assert!(pick_best_pair(&json!({"pairs": null}), "0xabc").is_none());
        assert!(pick_best_pair(&json!({}), "0xabc").is_none());
    }

    #[test]
    fn auth_errors_are_only_401_and_403() {
        let mk = |code| -> anyhow::Error { HttpStatus { code, body: String::new() }.into() };
        assert!(is_auth_error(&mk(401)) && is_auth_error(&mk(403)));
        assert!(!is_auth_error(&mk(429)) && !is_auth_error(&mk(500)) && !is_auth_error(&mk(404)));
        assert!(is_auth_error(&mk(401).context("coingecko")), "tetap terdeteksi walau dibungkus context");
    }

    #[test]
    fn onchain_network_mapping_and_holders_parsing() {
        assert_eq!(onchain_network("ethereum"), Some("eth"));
        assert_eq!(onchain_network("base"), Some("base"));
        assert_eq!(onchain_network("polygon"), Some("polygon_pos"));
        assert_eq!(onchain_network("chain-asing"), None);

        let v = json!({"data": {"attributes": {"holders": {"count": 19901,
            "distribution_percentage": {"top_10": "32.9547", "rest": "50.4"}, "last_updated": "2026-09-29T03:08:40Z"}}}});
        assert_eq!(parse_holders(&v), Some((19901, Some(32.9547))));
        assert_eq!(parse_holders(&json!({"data": {"attributes": {"holders": {"count": "42"}}}})), Some((42, None)));
        assert_eq!(parse_holders(&json!({"data": {"attributes": {"holders": null}}})), None);
        assert_eq!(parse_holders(&json!({})), None);
    }

    #[test]
    fn llama_protocols_need_gecko_ids() {
        let ok = json!([{"id": "2269", "gecko_id": "aave"}, {"id": 5, "gecko_id": null, "parentProtocol": "parent#x"}]);
        let p = parse_llama_protocols(&ok).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[1].id, "5");
        assert_eq!(p[1].parent.as_deref(), Some("parent#x"));
        assert!(parse_llama_protocols(&json!([{"id": "1"}])).is_err());
    }
}