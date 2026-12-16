use std::collections::HashMap;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub general: General,
    #[serde(default)]
    pub universe: Universe,
    #[serde(default)]
    pub message: Message,
    #[serde(default)]
    pub subscribers: SubscribersConfig,
    pub criteria: Criteria,
}

/// Pelanggan: siapa pun yang mengirim /start ke bot otomatis menerima alert.
#[derive(Debug, Clone, Deserialize)]
pub struct SubscribersConfig {
    /// false = alert hanya ke pemilik bot, /start diabaikan.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// File daftar pelanggan (berisi chat ID orang lain: simpan di repo PRIVATE).
    #[serde(default = "default_subs_file")]
    pub file: String,
    /// Batas jumlah pelanggan.
    #[serde(default = "default_max_subs")]
    pub max_subscribers: usize,
    /// Sapaan saat /start (teks biasa; {name} diganti nama pelanggan). Kosong = sapaan bawaan.
    pub welcome: Option<String>,
}

impl Default for SubscribersConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            file: default_subs_file(),
            max_subscribers: default_max_subs(),
            welcome: None,
        }
    }
}

fn default_subs_file() -> String {
    "subscribers.json".into()
}
fn default_max_subs() -> usize {
    100
}

/// Pesan alert buatan sendiri. Kalau `template` kosong, dipakai pesan bawaan.
#[derive(Debug, Default, Deserialize)]
pub struct Message {
    pub template: Option<String>,
    #[serde(default)]
    pub format: MessageFormat,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageFormat {
    /// Teks tampil persis seperti diketik (aman, tidak bisa bikin Telegram error).
    #[default]
    Plain,
    /// Boleh pakai tag HTML Telegram seperti <b>tebal</b> dan <i>miring</i>.
    Html,
}

#[derive(Debug, Deserialize)]
pub struct General {
    #[serde(default = "default_interval")]
    pub interval_minutes: u64,
    #[serde(default = "default_realert")]
    pub realert_hours: u64,
    #[serde(default = "default_state_file")]
    pub state_file: String,
    /// Kirim pesan "perlu dicek manual" untuk koin yang lolos revenue & buyback tapi data user-nya tidak tersedia.
    #[serde(default = "default_true")]
    pub notify_unverified: bool,
    /// Tambahkan ringkasan aktivitas DEX (DexScreener) ke pesan "perlu dicek manual".
    #[serde(default = "default_true")]
    pub dex_context: bool,
    /// File riwayat snapshot aktivitas DEX (dicatat bot sendiri, dipakai untuk proxy user).
    #[serde(default = "default_dex_history_file")]
    pub dex_history_file: String,
}

impl Default for General {
    fn default() -> Self {
        Self {
            interval_minutes: default_interval(),
            realert_hours: default_realert(),
            state_file: default_state_file(),
            notify_unverified: default_true(),
            dex_context: default_true(),
            dex_history_file: default_dex_history_file(),
        }
    }
}

fn default_interval() -> u64 {
    60
}
fn default_realert() -> u64 {
    168
}
fn default_dex_history_file() -> String {
    "dex_history.json".into()
}
fn default_dex_txns_min() -> f64 {
    500.0
}
fn default_holders_growth() -> f64 {
    2.0
}
fn default_holders_min() -> f64 {
    500.0
}
fn default_true() -> bool {
    true
}
fn default_state_file() -> String {
    "state.json".into()
}

/// Koin apa yang dipindai.
#[derive(Debug, Deserialize)]
pub struct Universe {
    /// Top N koin berdasarkan market cap (CoinGecko).
    #[serde(default = "default_top_n")]
    pub top_n: usize,
    /// ID CoinGecko yang selalu dilewati.
    #[serde(default)]
    pub ignore: Vec<String>,
    /// Paksa pemetaan ID CoinGecko -> kode asset Coin Metrics (kalau tebakan otomatis salah/tidak ketemu).
    #[serde(default)]
    pub coinmetrics_asset: HashMap<String, String>,
    /// Paksa pemetaan ID CoinGecko -> slug DefiLlama (dari URL defillama.com/fees/<slug>), untuk koin yang
    /// gagal dicocokkan otomatis. Slug induk (contoh "aave") otomatis mencakup semua versinya.
    #[serde(default)]
    pub defillama_slugs: HashMap<String, Vec<String>>,
}

impl Default for Universe {
    fn default() -> Self {
        Self {
            top_n: default_top_n(),
            ignore: Vec::new(),
            coinmetrics_asset: HashMap::new(),
            defillama_slugs: HashMap::new(),
        }
    }
}

fn default_top_n() -> usize {
    500
}

#[derive(Debug, Clone, Deserialize)]
pub struct Criteria {
    pub revenue_growth_pct: f64,
    pub revenue_min_daily_usd: f64,
    pub users_growth_pct: f64,
    pub users_min_daily: f64,
    pub buyback_min_usd_7d: f64,
    pub buyback_min_pct_of_revenue: f64,
    /// Proxy user (hanya untuk koin yang data user resminya tidak ada): rata-rata transaksi DEX per hari minimal segini.
    /// Pertumbuhannya memakai `users_growth_pct`.
    #[serde(default = "default_dex_txns_min")]
    pub dex_txns_min_daily: f64,
    /// Proxy user dari jumlah holder token (butuh COINGECKO_API_KEY): pertumbuhan 7 hari minimal segini...
    #[serde(default = "default_holders_growth")]
    pub holders_growth_pct: f64,
    /// ...dan jumlah holder minimal segini.
    #[serde(default = "default_holders_min")]
    pub holders_min: f64,
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("gagal baca {path} (copy dari config.example.toml dulu)"))?;
        Self::parse(&raw).with_context(|| format!("isi {path} tidak valid"))
    }

    pub fn parse(raw: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(raw)?;
        if cfg.universe.top_n == 0 || cfg.universe.top_n > 1000 {
            bail!("universe.top_n harus 1..=1000");
        }
        if cfg.general.interval_minutes == 0 {
            bail!("interval_minutes harus > 0");
        }
        if let Some(tpl) = &cfg.message.template {
            crate::eval::validate_template(tpl).context("[message] template tidak valid")?;
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CRITERIA: &str = r#"
        [criteria]
        revenue_growth_pct = 1.0
        revenue_min_daily_usd = 1.0
        users_growth_pct = 1.0
        users_min_daily = 1.0
        buyback_min_usd_7d = 1.0
        buyback_min_pct_of_revenue = 1.0
    "#;

    #[test]
    fn defaults_to_top_500() {
        let cfg = Config::parse(CRITERIA).unwrap();
        assert_eq!(cfg.universe.top_n, 500);
        assert!(cfg.universe.ignore.is_empty());
    }

    #[test]
    fn old_config_with_protocols_list_still_loads() {
        let raw = format!(
            r#"{CRITERIA}
            [[protocols]]
            name = "Aave"
            slug = "aave"
            users = {{ source = "coinmetrics", asset = "eth" }}
        "#
        );
        let cfg = Config::parse(&raw).unwrap();
        assert_eq!(cfg.universe.top_n, 500);
    }

    #[test]
    fn example_config_parses() {
        let cfg = Config::parse(include_str!("../config.example.toml")).unwrap();
        assert_eq!(cfg.universe.top_n, 500);
        assert!(cfg.universe.coinmetrics_asset.is_empty());
    }

    #[test]
    fn safety_net_options_parse_with_sane_defaults() {
        let cfg = Config::parse(CRITERIA).unwrap();
        assert!(cfg.general.notify_unverified);
        assert!(cfg.general.dex_context);
        assert_eq!(cfg.general.dex_history_file, "dex_history.json");
        assert_eq!(cfg.criteria.dex_txns_min_daily, 500.0);
        assert_eq!((cfg.criteria.holders_growth_pct, cfg.criteria.holders_min), (2.0, 500.0));
        assert!(cfg.universe.defillama_slugs.is_empty());

        let raw = format!(
            "{CRITERIA}\n[general]\nnotify_unverified = false\ndex_context = false\n[universe.defillama_slugs]\nhyperliquid = [\"hyperliquid\"]\n"
        );
        let cfg = Config::parse(&raw).unwrap();
        assert!(!cfg.general.notify_unverified);
        assert!(!cfg.general.dex_context);
        assert_eq!(cfg.universe.defillama_slugs["hyperliquid"], vec!["hyperliquid".to_string()]);
    }

    #[test]
    fn subscribers_defaults_and_overrides() {
        let cfg = Config::parse(CRITERIA).unwrap();
        assert!(cfg.subscribers.enabled);
        assert_eq!(cfg.subscribers.file, "subscribers.json");
        assert_eq!(cfg.subscribers.max_subscribers, 100);
        assert!(cfg.subscribers.welcome.is_none());

        let raw = format!(
            "{CRITERIA}\n[subscribers]\nenabled = false\nmax_subscribers = 5\nwelcome = \"Halo {{name}}!\"\n"
        );
        let cfg = Config::parse(&raw).unwrap();
        assert!(!cfg.subscribers.enabled);
        assert_eq!(cfg.subscribers.max_subscribers, 5);
        assert_eq!(cfg.subscribers.welcome.as_deref(), Some("Halo {name}!"));
    }

    #[test]
    fn rejects_bad_top_n() {
        let raw = format!("{CRITERIA}\n[universe]\ntop_n = 5000\n");
        assert!(Config::parse(&raw).is_err());
    }

    #[test]
    fn message_template_is_validated_at_load() {
        let ok = format!("{CRITERIA}\n[message]\nformat = \"html\"\ntemplate = \"<b>{{name}}</b> lolos\"\n");
        let cfg = Config::parse(&ok).unwrap();
        assert_eq!(cfg.message.format, MessageFormat::Html);
        assert!(cfg.message.template.is_some());

        let typo = format!("{CRITERIA}\n[message]\ntemplate = \"halo {{nama}}\"\n");
        let err = format!("{:#}", Config::parse(&typo).unwrap_err());
        assert!(err.contains("{nama}"), "{err}");

        let plain_default = Config::parse(CRITERIA).unwrap();
        assert!(plain_default.message.template.is_none());
        assert_eq!(plain_default.message.format, MessageFormat::Plain);
    }
}