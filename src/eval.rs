use anyhow::{anyhow, bail, Result};

use crate::config::Criteria;
use crate::sources::{Coin, DexInfo, Series};

pub const DAY: i64 = 86_400;
/// Minimal jumlah hari berisi data di tiap jendela 7 hari, biar data bolong tidak menipu.
const MIN_POINTS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Window {
    pub last_avg: f64,
    pub prev_avg: f64,
    pub growth_pct: Option<f64>,
}

/// Dari total 7 hari terakhir dan total 7 hari sebelumnya (dipakai untuk data massal DefiLlama).
pub fn window_from_sums(last7: f64, prev7: f64) -> Window {
    Window {
        last_avg: last7 / 7.0,
        prev_avg: prev7 / 7.0,
        growth_pct: (prev7 > 0.0).then(|| (last7 / prev7 - 1.0) * 100.0),
    }
}

/// Dari deret harian: rata-rata 7 hari penuh terakhir vs 7 hari sebelumnya.
/// Hari berjalan (UTC) dibuang karena belum lengkap.
pub fn window_stats(series: &Series, now_ts: i64) -> Option<Window> {
    let end = now_ts.div_euclid(DAY) * DAY;
    let pick = |from: i64, to: i64| -> (f64, usize) {
        series
            .iter()
            .filter(|(t, _)| *t >= from && *t < to)
            .fold((0.0, 0usize), |(s, n), (_, v)| (s + v, n + 1))
    };
    let (last_sum, last_n) = pick(end - 7 * DAY, end);
    let (prev_sum, prev_n) = pick(end - 14 * DAY, end - 7 * DAY);
    if last_n < MIN_POINTS || prev_n < MIN_POINTS {
        return None;
    }
    let last_avg = last_sum / last_n as f64;
    let prev_avg = prev_sum / prev_n as f64;
    let growth_pct = (prev_avg > 0.0).then(|| (last_avg / prev_avg - 1.0) * 100.0);
    Some(Window {
        last_avg,
        prev_avg,
        growth_pct,
    })
}

#[derive(Debug, Clone)]
pub struct Check {
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct Verdict {
    pub revenue: Check,
    pub users: Check,
    pub buyback: Check,
}

impl Verdict {
    pub fn passed(&self) -> usize {
        [&self.revenue, &self.users, &self.buyback]
            .iter()
            .filter(|c| c.ok)
            .count()
    }

    pub fn all_ok(&self) -> bool {
        self.passed() == 3
    }
}

fn no_data() -> Check {
    Check {
        ok: false,
        detail: "data tidak tersedia / tidak cukup".into(),
    }
}

fn growth_check(
    w: Option<Window>,
    min_growth: f64,
    min_level: f64,
    fmt: fn(f64) -> String,
) -> Check {
    let Some(w) = w else { return no_data() };
    let growth = w.growth_pct;
    let ok = growth.is_some_and(|g| g >= min_growth) && w.last_avg >= min_level;
    let growth_txt = match growth {
        Some(g) => format!("{g:+.1}%"),
        None => "n/a".into(),
    };
    Check {
        ok,
        detail: format!(
            "{}/hari, {} vs 7d sebelumnya (min {:+.0}% & {})",
            fmt(w.last_avg),
            growth_txt,
            min_growth,
            fmt(min_level)
        ),
    }
}

pub fn revenue_check(c: &Criteria, revenue: Option<Window>) -> Check {
    growth_check(revenue, c.revenue_growth_pct, c.revenue_min_daily_usd, fmt_usd)
}

pub fn users_check(c: &Criteria, users: Option<Window>) -> Check {
    growth_check(users, c.users_growth_pct, c.users_min_daily, fmt_compact)
}

pub fn buyback_check(c: &Criteria, holders: Option<Window>, revenue: Option<Window>) -> Check {
    match (holders, revenue) {
        (Some(h), Some(r)) => {
            let total_7d = h.last_avg * 7.0;
            let pct = if r.last_avg > 0.0 {
                h.last_avg / r.last_avg * 100.0
            } else {
                0.0
            };
            Check {
                ok: total_7d >= c.buyback_min_usd_7d && pct >= c.buyback_min_pct_of_revenue,
                detail: format!(
                    "{} dalam 7d = {:.0}% dari revenue (min {} & {:.0}%)",
                    fmt_usd(total_7d),
                    pct,
                    fmt_usd(c.buyback_min_usd_7d),
                    c.buyback_min_pct_of_revenue
                ),
            }
        }
        _ => no_data(),
    }
}

pub fn fmt_compact(v: f64) -> String {
    let a = v.abs();
    if a >= 1e9 {
        format!("{:.2}B", v / 1e9)
    } else if a >= 1e6 {
        format!("{:.2}M", v / 1e6)
    } else if a >= 1e3 {
        format!("{:.1}K", v / 1e3)
    } else {
        format!("{v:.0}")
    }
}

pub fn fmt_usd(v: f64) -> String {
    format!("${}", fmt_compact(v))
}

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn line(icon: &str, label: &str, c: &Check) -> String {
    let mark = if c.ok { "✅" } else { "❌" };
    format!("{icon} <b>{label}</b> {mark}\n    {}", esc(&c.detail))
}

/// Pesan Telegram (parse_mode HTML). `asset` = kode asset Coin Metrics yang dipakai untuk data user.
pub fn render_message(coin: &Coin, asset: Option<&str>, v: &Verdict) -> String {
    let rank = coin.rank.map(|r| format!(" · rank #{r}")).unwrap_or_default();
    let users_src = match asset {
        Some(a) => format!(
            "Users = active addresses token ini sendiri (Coin Metrics, asset: {}), bukan user protocol.",
            esc(a)
        ),
        None => "Users = active addresses token ini sendiri (Coin Metrics).".to_string(),
    };
    format!(
        "🚨 <b>{} ({})</b>{}: {}/3 kriteria terpenuhi\n\n{}\n{}\n{}\n\n\
         <i>{}\nBuyback = proxy holders revenue DefiLlama. Data harian, rata-rata 7 hari penuh terakhir.</i>\n\
         https://www.coingecko.com/en/coins/{}\n\
         <i>Data: DefiLlama, Coin Metrics, CoinGecko</i>",
        esc(&coin.name),
        esc(&coin.symbol.to_uppercase()),
        rank,
        v.passed(),
        line("💰", "Revenue", &v.revenue),
        line("👥", "Users", &v.users),
        line("🔥", "Buyback", &v.buyback),
        users_src,
        esc(&coin.id),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyState {
    Pass,
    Fail,
    /// Riwayat snapshot belum cukup untuk membandingkan 7 hari vs 7 hari sebelumnya.
    Collecting,
    Unavailable,
}

impl ProxyState {
    pub fn icon(self) -> &'static str {
        match self {
            ProxyState::Pass => "✅",
            ProxyState::Fail => "❌",
            ProxyState::Collecting => "⏳",
            ProxyState::Unavailable => "❓",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProxyCheck {
    pub state: ProxyState,
    pub detail: String,
}

/// Proxy "users" dari jumlah TRANSAKSI DEX harian (snapshot yang dicatat bot sendiri). Ini BUKAN jumlah user.
pub fn dex_proxy_check(c: &Criteria, series: &Series, days_collected: usize, now_ts: i64) -> ProxyCheck {
    if days_collected == 0 {
        return ProxyCheck {
            state: ProxyState::Unavailable,
            detail: "belum ada data DEX untuk koin ini (token tidak ketemu di DEX, atau DexScreener sedang error)".into(),
        };
    }
    let Some(w) = window_stats(series, now_ts) else {
        return ProxyCheck {
            state: ProxyState::Collecting,
            detail: format!(
                "baru {days_collected} hari data terkumpul, perlu sekitar 14 hari untuk membandingkan 7 hari vs 7 hari sebelumnya"
            ),
        };
    };
    let ok = w.growth_pct.is_some_and(|g| g >= c.users_growth_pct) && w.last_avg >= c.dex_txns_min_daily;
    let growth = w.growth_pct.map(|g| format!("{g:+.1}%")).unwrap_or_else(|| "n/a".into());
    ProxyCheck {
        state: if ok { ProxyState::Pass } else { ProxyState::Fail },
        detail: format!(
            "{} transaksi/hari, {} vs 7d sebelumnya (min {:+.0}% & {})",
            fmt_compact(w.last_avg),
            growth,
            c.users_growth_pct,
            fmt_compact(c.dex_txns_min_daily)
        ),
    }
}

/// Gabungan semua proxy user yang tersedia (holder dan transaksi DEX).
#[derive(Debug, Clone)]
pub struct Proxies {
    pub txns: ProxyCheck,
    /// Hanya ada kalau pernah tercatat jumlah holder (butuh COINGECKO_API_KEY).
    pub holders: Option<ProxyCheck>,
    pub state: ProxyState,
}

/// Proxy dari jumlah HOLDER: bandingkan angka terbaru dengan angka sekitar 7 hari sebelumnya.
/// None kalau belum pernah ada data holder, atau data terakhirnya sudah usang (misalnya key CoinGecko dicabut):
/// menilai pakai angka lama itu menyesatkan.
pub fn holders_proxy_check(c: &Criteria, series: &Series, now_ts: i64) -> Option<ProxyCheck> {
    let &(t1, v1) = series.last()?;
    if t1 < now_ts.div_euclid(DAY) * DAY - 3 * DAY {
        return None;
    }
    let base = series
        .iter()
        .rev()
        .find(|(t, _)| *t <= t1 - 7 * DAY && *t >= t1 - 9 * DAY);
    let Some(&(t0, v0)) = base else {
        return Some(ProxyCheck {
            state: ProxyState::Collecting,
            detail: format!(
                "baru {} hari data holder terkumpul, perlu sekitar 8 hari untuk membandingkan dengan 7 hari lalu",
                series.len()
            ),
        });
    };
    let growth = (v0 > 0.0).then(|| (v1 / v0 - 1.0) * 100.0);
    let ok = growth.is_some_and(|g| g >= c.holders_growth_pct) && v1 >= c.holders_min;
    let growth_txt = growth.map(|g| format!("{g:+.1}%")).unwrap_or_else(|| "n/a".into());
    Some(ProxyCheck {
        state: if ok { ProxyState::Pass } else { ProxyState::Fail },
        detail: format!(
            "{} holder, {} dalam {} hari (min {:+.0}% & {})",
            fmt_compact(v1),
            growth_txt,
            (t1 - t0) / DAY,
            c.holders_growth_pct,
            fmt_compact(c.holders_min)
        ),
    })
}

/// Lolos hanya kalau SEMUA proxy yang tersedia lolos; satu saja gagal = gagal; masih menunggu data = ⏳.
fn combine_states(list: &[&ProxyCheck]) -> ProxyState {
    let live: Vec<ProxyState> = list
        .iter()
        .map(|p| p.state)
        .filter(|s| *s != ProxyState::Unavailable)
        .collect();
    if live.is_empty() {
        ProxyState::Unavailable
    } else if live.contains(&ProxyState::Fail) {
        ProxyState::Fail
    } else if live.contains(&ProxyState::Collecting) {
        ProxyState::Collecting
    } else {
        ProxyState::Pass
    }
}

pub fn proxies(
    c: &Criteria,
    txn_series: &Series,
    txn_days: usize,
    holder_series: &Series,
    now_ts: i64,
) -> Proxies {
    let txns = dex_proxy_check(c, txn_series, txn_days, now_ts);
    let holders = holders_proxy_check(c, holder_series, now_ts);
    let state = combine_states(&std::iter::once(&txns).chain(holders.iter()).collect::<Vec<_>>());
    Proxies { txns, holders, state }
}

/// Blok info aktivitas DEX (hanya pelengkap untuk dinilai manual, bukan kriteria).
fn dex_block(d: &DexInfo) -> String {
    let n = |x: Option<u64>| x.map(|v| v.to_string()).unwrap_or_else(|| "?".into());
    let usd = |x: Option<f64>| x.map(fmt_usd).unwrap_or_else(|| "?".into());
    let change = d
        .change_h24
        .map(|c| format!(" · harga 24j {c:+.1}%"))
        .unwrap_or_default();
    let link = d.url.as_deref().map(|u| format!("\n    {}", esc(u))).unwrap_or_default();
    let holders = d
        .holders
        .map(|h| {
            let top10 = d
                .holders_top10_pct
                .map(|p| format!(" (10 teratas pegang {p:.0}% supply)"))
                .unwrap_or_default();
            format!("\n    Holders: {h}{top10}")
        })
        .unwrap_or_default();
    format!(
        "\n\n📊 <b>Aktivitas DEX</b> (DexScreener, pool terbesar: {} di {})\n    24j: {} buy / {} sell · volume {} · likuiditas {}{}\n    Semua pool: {} transaksi/24j ({} pool){}{}\n    <i>Ini hitungan transaksi, bukan jumlah user, dan bisa dipompa bot.</i>",
        esc(&d.dex),
        esc(&d.chain),
        n(d.buys_h24),
        n(d.sells_h24),
        usd(d.volume_h24),
        usd(d.liquidity_usd),
        change,
        d.total_txns_h24,
        d.pools,
        holders,
        link,
    )
}

/// Pesan "perlu dicek manual": koin lolos revenue & buyback, tapi data user resmi tidak bisa diverifikasi.
/// `dex` = info aktivitas DEX saat ini; `proxy` = penilaian proxy user dari transaksi DEX (kalau dihitung).
pub fn render_unverified(
    coin: &Coin,
    why: &str,
    revenue: &Check,
    buyback: &Check,
    dex: Option<&DexInfo>,
    proxy: Option<&Proxies>,
) -> String {
    let rank = coin.rank.map(|r| format!(" · rank #{r}")).unwrap_or_default();
    let users_status = match proxy {
        Some(p) => format!("Users (proxy DEX) {}", p.state.icon()),
        None => "Users ❓ belum bisa dinilai".to_string(),
    };
    let proxy_block = proxy
        .map(|p| {
            let mut b = String::new();
            if let Some(h) = &p.holders {
                b += &format!("\n👥 <b>Holders (proxy user)</b> {}\n    {}", h.state.icon(), esc(&h.detail));
            }
            b += &format!(
                "\n👥 <b>Transaksi DEX (proxy user)</b> {}\n    {}",
                p.txns.state.icon(),
                esc(&p.txns.detail)
            );
            b
        })
        .unwrap_or_default();
    let proxy_note = match proxy.map(|p| p.state) {
        Some(ProxyState::Pass) => {
            "\n\n<i>Users (proxy) lolos, tapi holder dan transaksi bukan user sungguhan: bisa dipompa lewat airdrop, wallet baru, bot, atau buyback otomatis.</i>"
        }
        _ => "",
    };
    format!(
        "⚠️ <b>Perlu dicek manual: {} ({})</b>{}\n\n\
         <b>Status:</b> Revenue ✅ · Buyback ✅ · {}\n\n\
         Data Users resmi tidak bisa diverifikasi otomatis:\n    {}\n\n{}\n{}{}{}{}\n\n\
         <i>Ini bukan alert 3/3. Cek user/aktivitasnya sendiri sebelum menilai.</i>\n\
         https://www.coingecko.com/en/coins/{}",
        esc(&coin.name),
        esc(&coin.symbol.to_uppercase()),
        rank,
        users_status,
        esc(why),
        line("💰", "Revenue", revenue),
        line("🔥", "Buyback", buyback),
        proxy_block,
        dex.map(dex_block).unwrap_or_default(),
        proxy_note,
        esc(&coin.id),
    )
}

/// Penanda yang boleh dipakai di template pesan, ditulis seperti {name}.
pub const PLACEHOLDERS: &[&str] = &[
    "name",
    "symbol",
    "rank",
    "id",
    "link",
    "passed",
    "asset",
    "revenue",
    "users",
    "buyback",
    "revenue_daily",
    "revenue_prev",
    "revenue_growth",
    "users_daily",
    "users_prev",
    "users_growth",
    "buyback_7d",
    "buyback_pct",
];

/// Semua data yang bisa dimasukkan ke template.
pub struct MsgData<'a> {
    pub coin: &'a Coin,
    pub asset: Option<&'a str>,
    pub verdict: &'a Verdict,
    pub revenue: Option<Window>,
    pub holders: Option<Window>,
    pub users: Option<Window>,
}

fn value_of(key: &str, d: &MsgData) -> Option<String> {
    let na = || "n/a".to_string();
    let growth = |w: Option<Window>| {
        w.and_then(|w| w.growth_pct)
            .map(|g| format!("{g:+.1}%"))
            .unwrap_or_else(na)
    };
    Some(match key {
        "name" => d.coin.name.clone(),
        "symbol" => d.coin.symbol.to_uppercase(),
        "rank" => d.coin.rank.map(|r| r.to_string()).unwrap_or_else(|| "?".into()),
        "id" => d.coin.id.clone(),
        "link" => format!("https://www.coingecko.com/en/coins/{}", d.coin.id),
        "passed" => d.verdict.passed().to_string(),
        "asset" => d.asset.unwrap_or("n/a").to_string(),
        "revenue" => d.verdict.revenue.detail.clone(),
        "users" => d.verdict.users.detail.clone(),
        "buyback" => d.verdict.buyback.detail.clone(),
        "revenue_daily" => d.revenue.map(|w| fmt_usd(w.last_avg)).unwrap_or_else(na),
        "revenue_prev" => d.revenue.map(|w| fmt_usd(w.prev_avg)).unwrap_or_else(na),
        "revenue_growth" => growth(d.revenue),
        "users_daily" => d.users.map(|w| fmt_compact(w.last_avg)).unwrap_or_else(na),
        "users_prev" => d.users.map(|w| fmt_compact(w.prev_avg)).unwrap_or_else(na),
        "users_growth" => growth(d.users),
        "buyback_7d" => d.holders.map(|w| fmt_usd(w.last_avg * 7.0)).unwrap_or_else(na),
        "buyback_pct" => match (d.holders, d.revenue) {
            (Some(h), Some(r)) if r.last_avg > 0.0 => format!("{:.0}%", h.last_avg / r.last_avg * 100.0),
            _ => na(),
        },
        _ => return None,
    })
}

/// Ganti {penanda} di template. `{{` dan `}}` menghasilkan kurung kurawal biasa.
/// `lookup` mengembalikan nilai (sudah aman untuk HTML) atau None kalau penandanya tidak dikenal;
/// `literal` memproses teks biasa di antara penanda.
fn expand(
    tpl: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
    literal: &dyn Fn(&str) -> String,
) -> Result<String> {
    let mut out = String::new();
    let mut text = String::new();
    let mut it = tpl.chars().peekable();
    while let Some(ch) = it.next() {
        match ch {
            '{' if it.peek() == Some(&'{') => {
                it.next();
                text.push('{');
            }
            '}' if it.peek() == Some(&'}') => {
                it.next();
                text.push('}');
            }
            '{' => {
                let mut key = String::new();
                loop {
                    match it.next() {
                        Some('}') => break,
                        Some(c) => key.push(c),
                        None => bail!("ada tanda {{ yang tidak ditutup dengan }}"),
                    }
                }
                let key = key.trim();
                let val = lookup(key).ok_or_else(|| {
                    anyhow!(
                        "penanda {{{key}}} tidak dikenal. Yang tersedia: {}",
                        PLACEHOLDERS.iter().map(|p| format!("{{{p}}}")).collect::<Vec<_>>().join(" ")
                    )
                })?;
                out.push_str(&literal(&text));
                text.clear();
                out.push_str(&val);
            }
            '}' => bail!("ada tanda }} nyasar tanpa {{ (kalau mau menulis kurung kurawal, ketik dobel: {{{{ atau }}}})"),
            c => text.push(c),
        }
    }
    out.push_str(&literal(&text));
    Ok(out)
}

/// Cek template waktu config dibaca, supaya salah ketik ketahuan sebelum ada alert.
pub fn validate_template(tpl: &str) -> Result<()> {
    if tpl.trim().is_empty() {
        bail!("template kosong");
    }
    expand(
        tpl,
        &|k| PLACEHOLDERS.contains(&k).then(String::new),
        &|t| t.to_string(),
    )
    .map(|_| ())
}

/// Render template buatan sendiri. Nilai data selalu di-escape. Teks ketikan lo di-escape juga kalau
/// `html` = false (tampil persis seperti diketik); kalau `html` = true dikirim apa adanya (boleh <b>, <i>).
pub fn render_template(tpl: &str, html: bool, d: &MsgData) -> Result<String> {
    let lookup = |k: &str| value_of(k, d).map(|v| esc(&v));
    let literal = |t: &str| if html { t.to_string() } else { esc(t) };
    Ok(expand(tpl, &lookup, &literal)?.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // "Sekarang" = 2026-12-03 10:00 UTC. end = 2026-12-03 00:00 UTC.
    const NOW: i64 = 1_796_292_000;
    const END: i64 = NOW - NOW % DAY;

    /// Deret harian ke belakang dari kemarin: `last7` untuk 7 hari terakhir, `prev7` untuk 7 hari sebelumnya.
    fn series(last7: f64, prev7: f64) -> Series {
        let mut s: Series = (1..=7).map(|i| (END - i * DAY, last7)).collect();
        s.extend((8..=14).map(|i| (END - i * DAY, prev7)));
        // hari berjalan harus diabaikan walau nilainya ekstrem
        s.push((END, 1e12));
        s.sort_by_key(|p| p.0);
        s
    }

    fn criteria() -> Criteria {
        Criteria {
            revenue_growth_pct: 10.0,
            revenue_min_daily_usd: 100_000.0,
            users_growth_pct: 5.0,
            users_min_daily: 1_000.0,
            buyback_min_usd_7d: 50_000.0,
            buyback_min_pct_of_revenue: 20.0,
            dex_txns_min_daily: 500.0,
            holders_growth_pct: 2.0,
            holders_min: 500.0,
        }
    }

    fn coin() -> Coin {
        Coin {
            id: "aave".into(),
            symbol: "aave".into(),
            name: "A<ave>&Co".into(),
            rank: Some(52),
        }
    }

    #[test]
    fn window_from_sums_math() {
        let w = window_from_sums(1_400_000.0, 1_050_000.0);
        assert!((w.last_avg - 200_000.0).abs() < 1e-6);
        assert!((w.growth_pct.unwrap() - 33.333333).abs() < 1e-3);
        assert!(window_from_sums(10.0, 0.0).growth_pct.is_none());
    }

    #[test]
    fn window_ignores_today_and_computes_growth() {
        let w = window_stats(&series(120.0, 100.0), NOW).unwrap();
        assert!((w.last_avg - 120.0).abs() < 1e-9);
        assert!((w.growth_pct.unwrap() - 20.0).abs() < 1e-9);
    }

    #[test]
    fn window_needs_enough_points() {
        let s: Series = (1..=3).map(|i| (END - i * DAY, 1.0)).collect();
        assert!(window_stats(&s, NOW).is_none());
    }

    #[test]
    fn all_three_pass() {
        let rev = Some(window_from_sums(1_400_000.0, 1_050_000.0)); // +33%, $200K/hari
        let hold = Some(window_from_sums(420_000.0, 350_000.0)); // $420K/7d = 30% dari revenue
        let users = window_stats(&series(5_000.0, 4_000.0), NOW); // +25%
        let c = criteria();
        assert!(revenue_check(&c, rev).ok);
        assert!(buyback_check(&c, hold, rev).ok);
        assert!(users_check(&c, users).ok);
    }

    #[test]
    fn declining_users_fail() {
        let users = window_stats(&series(5_000.0, 5_200.0), NOW);
        assert!(!users_check(&criteria(), users).ok);
    }

    #[test]
    fn revenue_floor_and_growth_both_required() {
        let c = criteria();
        // tumbuh 50% tapi cuma $10K/hari
        assert!(!revenue_check(&c, Some(window_from_sums(70_000.0, 46_666.0))).ok);
        // $200K/hari tapi turun
        assert!(!revenue_check(&c, Some(window_from_sums(1_400_000.0, 1_500_000.0))).ok);
    }

    #[test]
    fn small_buyback_ratio_fails() {
        let rev = Some(window_from_sums(1_400_000.0, 1_050_000.0));
        let hold = Some(window_from_sums(70_000.0, 70_000.0)); // 5% dari revenue
        assert!(!buyback_check(&criteria(), hold, rev).ok);
    }

    #[test]
    fn missing_data_counts_as_not_met() {
        let c = criteria();
        assert!(!revenue_check(&c, None).ok);
        assert!(!users_check(&c, None).ok);
        assert!(!buyback_check(&c, None, None).ok);
    }

    #[test]
    fn message_escapes_html_and_lists_checks() {
        let ok = Check { ok: true, detail: "x".into() };
        let v = Verdict { revenue: ok.clone(), users: ok.clone(), buyback: ok };
        assert!(v.all_ok());
        let msg = render_message(&coin(), Some("aave"), &v);
        assert!(msg.contains("A&lt;ave&gt;&amp;Co (AAVE)"));
        assert!(msg.contains("rank #52"));
        assert!(msg.contains("Revenue") && msg.contains("Users") && msg.contains("Buyback"));
        assert!(msg.contains("asset: aave"));
        assert!(msg.contains("https://www.coingecko.com/en/coins/aave"));
    }

    #[test]
    fn unverified_message_is_clearly_not_a_full_alert() {
        let ok = Check { ok: true, detail: "x & y".into() };
        let msg = render_unverified(&coin(), "asset 'ape' tidak tersedia", &ok, &ok, None, None);
        assert!(msg.contains("Perlu dicek manual"));
        assert!(msg.contains("Revenue ✅ · Buyback ✅ · Users ❓ belum bisa dinilai"));
        assert!(!msg.contains("Aktivitas DEX"), "tanpa data DEX tidak ada blok DEX");
        assert!(msg.contains("bukan alert 3/3"));
        assert!(msg.contains("tidak tersedia"));
        assert!(msg.contains("x &amp; y"));
        assert!(!msg.contains("3/3 kriteria terpenuhi"));
    }

    #[test]
    fn unverified_message_includes_dex_block_when_available() {
        let ok = Check { ok: true, detail: "x".into() };
        let dex = DexInfo {
            chain: "base".into(),
            dex: "aerodrome".into(),
            url: Some("https://dexscreener.com/base/0xpair".into()),
            buys_h24: Some(1272),
            sells_h24: Some(1851),
            volume_h24: Some(259_960.0),
            liquidity_usd: Some(126_200.0),
            change_h24: Some(-3.25),
            total_txns_h24: 5000,
            pools: 3,
            token_address: "0xabc".into(),
            holders: Some(19_901),
            holders_top10_pct: Some(32.95),
        };
        let msg = render_unverified(&coin(), "alasan", &ok, &ok, Some(&dex), None);
        assert!(msg.contains("Semua pool: 5000 transaksi/24j (3 pool)"));
        assert!(msg.contains("Holders: 19901 (10 teratas pegang 33% supply)"));
        assert!(msg.contains("aerodrome di base"));
        assert!(msg.contains("1272 buy / 1851 sell"));
        assert!(msg.contains("volume $260.0K · likuiditas $126.2K"));
        assert!(msg.contains("harga 24j -3.2%") || msg.contains("harga 24j -3.3%"));
        assert!(msg.contains("https://dexscreener.com/base/0xpair"));
        assert!(msg.contains("bukan jumlah user"));

        let sparse = DexInfo { buys_h24: None, sells_h24: None, volume_h24: None, liquidity_usd: None, change_h24: None, url: None, holders: None, holders_top10_pct: None, ..dex };
        let msg = render_unverified(&coin(), "alasan", &ok, &ok, Some(&sparse), None);
        assert!(msg.contains("? buy / ? sell · volume ? · likuiditas ?"));
    }

    #[test]
    fn dex_proxy_states() {
        let c = criteria();
        // belum ada data sama sekali
        let p = dex_proxy_check(&c, &Series::new(), 0, NOW);
        assert_eq!(p.state, ProxyState::Unavailable);
        // baru 3 hari
        let few: Series = (1..=3).map(|i| (END - i * DAY, 1000.0)).collect();
        let p = dex_proxy_check(&c, &few, 3, NOW);
        assert_eq!(p.state, ProxyState::Collecting);
        assert!(p.detail.contains("baru 3 hari"));
        // cukup data, naik 25% dan di atas lantai
        let p = dex_proxy_check(&c, &series(5_000.0, 4_000.0), 15, NOW);
        assert_eq!(p.state, ProxyState::Pass, "{}", p.detail);
        assert!(p.detail.contains("5.0K transaksi/hari") && p.detail.contains("+25.0%"));
        // turun
        assert_eq!(dex_proxy_check(&c, &series(4_000.0, 5_000.0), 15, NOW).state, ProxyState::Fail);
        // naik tapi di bawah lantai 500 transaksi/hari
        assert_eq!(dex_proxy_check(&c, &series(300.0, 100.0), 15, NOW).state, ProxyState::Fail);
    }

    #[test]
    fn unverified_message_shows_proxy_status_and_warns_when_it_passes() {
        let ok = Check { ok: true, detail: "x".into() };
        let txns = ProxyCheck { state: ProxyState::Pass, detail: "5.0K transaksi/hari, +25.0% vs 7d sebelumnya".into() };
        let pass = Proxies { txns: txns.clone(), holders: None, state: ProxyState::Pass };
        let msg = render_unverified(&coin(), "alasan", &ok, &ok, None, Some(&pass));
        assert!(msg.contains("Revenue ✅ · Buyback ✅ · Users (proxy DEX) ✅"));
        assert!(msg.contains("Transaksi DEX (proxy user)</b> ✅"));
        assert!(!msg.contains("Holders (proxy user)"), "tanpa data holder tidak ada barisnya");
        assert!(msg.contains("bukan user sungguhan"));

        let holders = ProxyCheck { state: ProxyState::Pass, detail: "19.9K holder, +5.6% dalam 7 hari".into() };
        let both = Proxies { txns: txns.clone(), holders: Some(holders), state: ProxyState::Pass };
        let msg = render_unverified(&coin(), "alasan", &ok, &ok, None, Some(&both));
        assert!(msg.contains("Holders (proxy user)</b> ✅") && msg.contains("19.9K holder, +5.6% dalam 7 hari"));

        let wait = Proxies {
            txns: ProxyCheck { state: ProxyState::Collecting, detail: "baru 3 hari".into() },
            holders: None,
            state: ProxyState::Collecting,
        };
        let msg = render_unverified(&coin(), "alasan", &ok, &ok, None, Some(&wait));
        assert!(msg.contains("Users (proxy DEX) ⏳"));
        assert!(!msg.contains("bukan user sungguhan"));
    }

    #[test]
    fn holders_proxy_compares_latest_with_about_seven_days_ago() {
        let c = criteria();
        let day = |k: i64| END - k * DAY;
        assert!(holders_proxy_check(&c, &Series::new(), NOW).is_none(), "tanpa data = tidak ada proxy holder");
        // data terakhir sudah 10 hari lalu (misalnya key dicabut): diabaikan, bukan dinilai
        let stale: Series = (10..=17).map(|k| (day(k), 18_000.0)).collect();
        assert!(holders_proxy_check(&c, &stale, NOW).is_none(), "data usang tidak boleh dinilai");

        // baru 3 hari data
        let few: Series = vec![(day(3), 1000.0), (day(2), 1010.0), (day(1), 1020.0)];
        let p = holders_proxy_check(&c, &few, NOW).unwrap();
        assert_eq!(p.state, ProxyState::Collecting);
        assert!(p.detail.contains("baru 3 hari"));

        // 8 hari data, naik 5.6%
        let up: Series = (1..=8).map(|k| (day(9 - k), if k == 8 { 19_000.0 } else { 18_000.0 })).collect();
        let p = holders_proxy_check(&c, &up, NOW).unwrap();
        assert_eq!(p.state, ProxyState::Pass, "{}", p.detail);
        assert!(p.detail.contains("19.0K holder, +5.6% dalam 7 hari"), "{}", p.detail);

        // turun
        let down: Series = (1..=8).map(|k| (day(9 - k), if k == 8 { 17_000.0 } else { 18_000.0 })).collect();
        assert_eq!(holders_proxy_check(&c, &down, NOW).unwrap().state, ProxyState::Fail);
        // naik tapi di bawah lantai 500 holder
        let tiny: Series = (1..=8).map(|k| (day(9 - k), if k == 8 { 300.0 } else { 100.0 })).collect();
        assert_eq!(holders_proxy_check(&c, &tiny, NOW).unwrap().state, ProxyState::Fail);
    }

    #[test]
    fn combined_proxy_requires_all_available_signals_to_pass() {
        let mk = |s| ProxyCheck { state: s, detail: String::new() };
        use ProxyState::*;
        let all = |a: ProxyState, b: ProxyState| combine_states(&[&mk(a), &mk(b)]);
        assert_eq!(all(Pass, Pass), Pass);
        assert_eq!(all(Pass, Fail), Fail, "satu gagal = gagal");
        assert_eq!(all(Pass, Collecting), Collecting, "masih menunggu data = belum lolos");
        assert_eq!(all(Fail, Collecting), Fail);
        assert_eq!(all(Unavailable, Pass), Pass, "sinyal yang tidak tersedia diabaikan");
        assert_eq!(all(Unavailable, Unavailable), Unavailable);
    }

    #[test]
    fn number_formatting() {
        assert_eq!(fmt_usd(1_234_567.0), "$1.23M");
        assert_eq!(fmt_usd(45_600.0), "$45.6K");
        assert_eq!(fmt_compact(999.0), "999");
    }

    fn sample_data<'a>(coin: &'a Coin, v: &'a Verdict) -> MsgData<'a> {
        MsgData {
            coin,
            asset: Some("aave"),
            verdict: v,
            revenue: Some(window_from_sums(1_400_000.0, 1_050_000.0)),
            holders: Some(window_from_sums(420_000.0, 350_000.0)),
            users: Some(Window { last_avg: 5_000.0, prev_avg: 4_000.0, growth_pct: Some(25.0) }),
        }
    }

    fn passing_verdict() -> Verdict {
        let c = Check { ok: true, detail: "ok & bagus".into() };
        Verdict { revenue: c.clone(), users: c.clone(), buyback: c }
    }

    #[test]
    fn template_fills_every_placeholder() {
        let (coin, v) = (coin(), passing_verdict());
        let d = sample_data(&coin, &v);
        for key in PLACEHOLDERS {
            assert!(value_of(key, &d).is_some(), "penanda {key} tidak punya nilai");
        }
        let tpl = "{symbol} #{rank} lolos {passed}/3 | rev {revenue_daily} {revenue_growth} | \
                   user {users_daily} {users_growth} | bb {buyback_7d} ({buyback_pct}) | {asset} | {link}";
        let out = render_template(tpl, false, &d).unwrap();
        assert_eq!(
            out,
            "AAVE #52 lolos 3/3 | rev $200.0K +33.3% | user 5.0K +25.0% | bb $420.0K (30%) | aave | https://www.coingecko.com/en/coins/aave"
        );
    }

    #[test]
    fn plain_mode_escapes_typed_text_html_mode_keeps_tags() {
        let (coin, v) = (coin(), passing_verdict());
        let d = sample_data(&coin, &v);
        let plain = render_template("Rev < 5 & <b>{name}</b>", false, &d).unwrap();
        assert_eq!(plain, "Rev &lt; 5 &amp; &lt;b&gt;A&lt;ave&gt;&amp;Co&lt;/b&gt;");
        let html = render_template("<b>{name}</b> {revenue}", true, &d).unwrap();
        assert_eq!(html, "<b>A&lt;ave&gt;&amp;Co</b> ok &amp; bagus");
    }

    #[test]
    fn template_errors_are_clear() {
        let e = validate_template("halo {nama}").unwrap_err().to_string();
        assert!(e.contains("{nama}") && e.contains("{name}"), "{e}");
        assert!(validate_template("halo {name").is_err());
        assert!(validate_template("halo name}").is_err());
        assert!(validate_template("   ").is_err());
        assert!(validate_template("{name} {symbol} {{literal}}").is_ok());
        assert_eq!(
            render_template("{{kurung}} {symbol}", false, &sample_data(&coin(), &passing_verdict())).unwrap(),
            "{kurung} AAVE"
        );
    }

    #[test]
    fn missing_numbers_show_na() {
        let (coin, v) = (coin(), passing_verdict());
        let d = MsgData { coin: &coin, asset: None, verdict: &v, revenue: None, holders: None, users: None };
        let out = render_template("{revenue_daily}|{users_growth}|{buyback_pct}|{asset}", false, &d).unwrap();
        assert_eq!(out, "n/a|n/a|n/a|n/a");
    }

    #[test]
    fn renders_the_hyperliquid_style_example() {
        // Angka dari contoh yang diminta user.
        let coin = Coin { id: "hyperliquid".into(), symbol: "hype".into(), name: "Hyperliquid".into(), rank: Some(10) };
        let ok = Check { ok: true, detail: String::new() };
        let v = Verdict { revenue: ok.clone(), users: ok.clone(), buyback: ok };
        let d = MsgData {
            coin: &coin,
            asset: Some("hype"),
            verdict: &v,
            revenue: Some(window_from_sums(32_760_000.0, 17_823_721.0)),
            holders: Some(window_from_sums(32_770_000.0, 30_000_000.0)),
            users: Some(Window { last_avg: 54_800.0, prev_avg: 43_800.0, growth_pct: Some((54.8 / 43.8 - 1.0) * 100.0) }),
        };
        let tpl = "
🚨 {name} ({symbol}) · rank #{rank}: {passed}/3 kriteria terpenuhi

💰 Revenue ✅
    {revenue_daily}/hari, {revenue_growth} vs 7d sebelumnya
👥 Users ✅
    {users_daily}/hari, {users_growth} vs 7d sebelumnya {users_prev} -> {users_daily}
🔥 Buyback ✅
    {buyback_7d} dalam 7d = ~{buyback_pct} dari revenue

Data source: DefiLlama, Coin Metrics, CoinGecko.
";
        validate_template(tpl).unwrap();
        let out = render_template(tpl, false, &d).unwrap();
        // "->" di-escape jadi "-&gt;", Telegram menampilkannya sebagai "->"
        let shown = out.replace("&gt;", ">");
        assert_eq!(
            shown,
            "🚨 Hyperliquid (HYPE) · rank #10: 3/3 kriteria terpenuhi\n\n\
             💰 Revenue ✅\n    $4.68M/hari, +83.8% vs 7d sebelumnya\n\
             👥 Users ✅\n    54.8K/hari, +25.1% vs 7d sebelumnya 43.8K -> 54.8K\n\
             🔥 Buyback ✅\n    $32.77M dalam 7d = ~100% dari revenue\n\n\
             Data source: DefiLlama, Coin Metrics, CoinGecko."
        );
    }
}