mod config;
mod eval;
mod sources;
mod state;
mod telegram;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use tokio::sync::Mutex;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use config::{Config, Criteria, MessageFormat};
use eval::{Check, MsgData, ProxyState, Verdict, Window};
use sources::{is_client_error, names_match, Clients, Coin, DexInfo, Entry};
use state::{should_alert, snapshot_day, startup_decision, DexHistory, DexSnap, State};
use telegram::{Subscribers, Telegram};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Kirim alert ke Telegram dan simpan state.
    Live,
    /// Cetak alert ke terminal, tidak kirim, tidak simpan state.
    DryRun,
    /// Cetak tabel koin yang punya data fundamental (buat kalibrasi threshold), tidak kirim apa-apa.
    Universe,
}

struct Args {
    config: String,
    once: bool,
    mode: Mode,
    test_telegram: bool,
}

fn parse_args() -> Result<Args> {
    let mut a = Args {
        config: "config.toml".into(),
        once: false,
        mode: Mode::Live,
        test_telegram: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" | "-c" => a.config = it.next().ok_or_else(|| anyhow::anyhow!("--config butuh path"))?,
            "--once" => a.once = true,
            "--dry-run" => {
                a.mode = Mode::DryRun;
                a.once = true;
            }
            "--universe" => {
                a.mode = Mode::Universe;
                a.once = true;
            }
            "--test-telegram" => a.test_telegram = true,
            "--help" | "-h" => {
                println!(
                    "crypto-fundamental-alert\n\n\
                     Pemakaian: crypto-fundamental-alert [opsi]\n\
                     \x20 -c, --config <path>   file config (default config.toml)\n\
                     \x20     --once            cek sekali lalu keluar\n\
                     \x20     --dry-run         cek sekali, cetak alert ke terminal, tidak kirim & tidak simpan state\n\
                     \x20     --universe        cetak tabel koin top-N yang punya data fundamental (buat atur threshold)\n\
                     \x20     --test-telegram   kirim pesan tes ke Telegram lalu keluar"
                );
                std::process::exit(0);
            }
            other => bail!("opsi tidak dikenal: {other} (coba --help)"),
        }
    }
    Ok(a)
}

fn now_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let args = parse_args()?;

    if args.test_telegram {
        let tg = Telegram::from_env()?;
        tg.send("✅ <b>crypto-fundamental-alert</b> terhubung ke Telegram.")
            .await?;
        match Config::load(&args.config) {
            Ok(cfg) => {
                tg.send(&sample_message(&cfg)).await?;
                info!("pesan tes + contoh alert terkirim");
            }
            Err(e) => {
                // Salah ketik di config langsung kelihatan di Telegram, tanpa perlu buka log.
                let msg = format!("⚠️ config.toml belum valid:\n{}", eval::esc(&format!("{e:#}")));
                tg.send(&msg).await?;
                warn!("config tidak valid: {e:#}");
            }
        }
        return Ok(());
    }

    let cfg = Config::load(&args.config)?;
    let cg_key = std::env::var("COINGECKO_API_KEY").ok().filter(|s| !s.is_empty());
    if cg_key.is_none() {
        warn!("COINGECKO_API_KEY kosong: pakai endpoint publik CoinGecko (limit ketat). Disarankan isi Demo key gratis.");
    }

    let tg = if args.mode == Mode::Live {
        Some(Arc::new(Telegram::from_env()?))
    } else {
        None
    };
    let has_key = cg_key.is_some();
    let clients = Clients::new(cg_key)?;
    let (mut state, state_warning) =
        State::load(&cfg.general.state_file, args.mode == Mode::Live).await?;
    if let Some(w) = &state_warning {
        warn!("{w}");
    }
    let mut hist = DexHistory::load(&cfg.general.dex_history_file).await?;

    // Pelanggan: siapa pun yang /start ke bot otomatis ikut menerima alert.
    let sub_cfg = cfg.subscribers.clone();
    let use_subs = sub_cfg.enabled && tg.is_some();
    let subs = Arc::new(Mutex::new(if use_subs {
        Subscribers::load(&sub_cfg.file).await?
    } else {
        Subscribers::default()
    }));
    if let (true, Some(t)) = (use_subs, &tg) {
        if args.once {
            // Sekali jalan: proses /start yang menumpuk selama bot mati, tanpa menunggu pesan baru.
            if let Err(e) = telegram::poll_once(t, &subs, &sub_cfg, 0).await {
                warn!("gagal memproses pesan masuk: {e:#}");
            }
        } else {
            tokio::spawn(telegram::poll_loop(t.clone(), subs.clone(), sub_cfg.clone()));
            info!(
                pelanggan = subs.lock().await.subscribers.len(),
                "mendengarkan /start dari calon pelanggan (long polling)"
            );
        }
    }

    // Pemberitahuan "bot aktif" ke pemilik (hanya mode jalan terus). Restart beruntun ditahan setelah 3 kali.
    if let (Some(t), false) = (&tg, args.once) {
        let (info, send_notice) = startup_decision(&state.startup, now_ts());
        let quick = info.quick_restarts;
        state.startup = info;
        if let Err(e) = state.save(&cfg.general.state_file).await {
            warn!("gagal simpan catatan penyalaan: {e:#}");
        }
        if send_notice || state_warning.is_some() {
            let n_subs = use_subs.then(|| subs.try_lock().map(|g| g.subscribers.len()).unwrap_or(0));
            let msg = startup_message(cfg.universe.top_n, cfg.general.interval_minutes, n_subs, has_key, quick, state_warning.as_deref());
            if let Err(e) = t.send(&msg).await {
                warn!("gagal kirim pemberitahuan bot aktif: {e:#}");
            }
        }
    }

    info!(top_n = cfg.universe.top_n, interval_min = cfg.general.interval_minutes, "mulai");

    let mut key_alerted = false;
    loop {
        let cycle = run_cycle(&cfg, &clients, tg.as_deref(), &mut state, &mut hist, &subs, args.mode);
        let failed = tokio::select! {
            r = cycle => {
                let failed = r.is_err();
                if let Err(e) = r {
                    if args.once {
                        return Err(e);
                    }
                    error!("putaran gagal, dicoba lagi lebih cepat: {e:#}");
                }
                failed
            }
            _ = shutdown_signal() => {
                info!("berhenti");
                break;
            }
        };
        // Key CoinGecko ditolak (kadaluarsa/dicabut): bot lanjut tanpa key; kabari pemilik sekali saja.
        if clients.cg_key_rejected() && !key_alerted {
            key_alerted = true;
            if let Some(t) = &tg {
                let msg = "⚠️ <b>Key CoinGecko ditolak</b> (kadaluarsa atau dicabut?). Bot tetap jalan tanpa key, \
                           jadi data holders mati dan batas CoinGecko lebih ketat. Buat key baru di \
                           coingecko.com/en/developers/dashboard, ganti baris COINGECKO_API_KEY di .env, lalu restart bot.";
                if let Err(e) = t.send(msg).await {
                    warn!("gagal kabari pemilik soal key: {e:#}");
                }
            }
        }
        if args.once {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(next_wait(failed, cfg.general.interval_minutes)) => {}
            _ = shutdown_signal() => {
                info!("berhenti");
                break;
            }
        }
    }
    Ok(())
}

/// Selesai saat menerima Ctrl+C atau SIGTERM (yang dikirim systemd saat `systemctl stop/restart`).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Pesan alert: template buatan sendiri kalau ada, kalau tidak pesan bawaan.
fn build_message(cfg: &Config, d: &MsgData) -> String {
    match &cfg.message.template {
        Some(tpl) => match eval::render_template(tpl, cfg.message.format == MessageFormat::Html, d) {
            Ok(m) => m,
            Err(e) => {
                error!("template pesan gagal dirender, pakai pesan bawaan: {e:#}");
                eval::render_message(d.coin, d.asset, d.verdict)
            }
        },
        None => eval::render_message(d.coin, d.asset, d.verdict),
    }
}

/// Contoh alert dengan data dummy, untuk melihat tampilan template di Telegram.
fn sample_message(cfg: &Config) -> String {
    let coin = Coin {
        id: "contoh-coin".into(),
        symbol: "contoh".into(),
        name: "Contoh Coin".into(),
        rank: Some(123),
    };
    let crit = &cfg.criteria;
    let revenue = Some(eval::window_from_sums(1_400_000.0, 1_050_000.0));
    let holders = Some(eval::window_from_sums(420_000.0, 350_000.0));
    let users = Some(Window {
        last_avg: 5_000.0,
        prev_avg: 4_000.0,
        growth_pct: Some(25.0),
    });
    let verdict = Verdict {
        revenue: eval::revenue_check(crit, revenue),
        users: eval::users_check(crit, users),
        buyback: eval::buyback_check(crit, holders, revenue),
    };
    let data = MsgData {
        coin: &coin,
        asset: Some("contoh"),
        verdict: &verdict,
        revenue,
        holders,
        users,
    };
    format!("🧪 CONTOH (data dummy, bukan sinyal asli)\n\n{}", build_message(cfg, &data))
}

/// Jeda sampai putaran berikutnya. Putaran yang gagal (misalnya CoinGecko sedang down) dicoba lagi paling lama 5 menit lagi,
/// bukan menunggu satu interval penuh.
fn next_wait(failed: bool, interval_minutes: u64) -> Duration {
    let full = interval_minutes * 60;
    Duration::from_secs(if failed { full.min(300) } else { full })
}

/// Pesan "bot aktif" untuk pemilik. `subs` = jumlah pelanggan, None kalau fitur pelanggan dimatikan.
fn startup_message(top_n: usize, interval_min: u64, subs: Option<usize>, has_key: bool, quick: u32, warning: Option<&str>) -> String {
    let subs = subs.map_or_else(|| "nonaktif".to_string(), |n| n.to_string());
    let mut m = format!(
        "✅ <b>Bot aktif</b> (v{})\nMemindai top {top_n} koin tiap {interval_min} menit.\nPelanggan: {subs} · Key CoinGecko: {}\nPutaran pertama sedang berjalan...",
        env!("CARGO_PKG_VERSION"),
        if has_key { "terpasang" } else { "tidak ada" },
    );
    if quick > 0 {
        m += &format!("\n\n⚠️ Ini penyalaan ke-{} dalam 5 menit terakhir.", quick + 1);
        if quick >= 3 {
            m += " Pemberitahuan berikutnya ditahan sampai bot stabil 5 menit.";
        }
    }
    if let Some(w) = warning {
        m += &format!("\n\n⚠️ {}", eval::esc(w));
    }
    m
}

enum UsersOutcome {
    Data { window: eval::Window, asset: String },
    /// Data user memang tidak ada / tidak bisa dipercaya untuk koin ini (kriteria dianggap tidak terpenuhi).
    NoData(String),
}

/// Active addresses token itu sendiri dari Coin Metrics. Error sementara (jaringan, rate limit) dikembalikan
/// sebagai Err supaya koin dilewati di putaran ini tanpa mengubah state.
async fn users_outcome(
    c: &Clients,
    coin: &Coin,
    overrides: &std::collections::HashMap<String, String>,
    now: i64,
) -> Result<UsersOutcome> {
    let (asset, forced) = match overrides.get(&coin.id) {
        Some(a) => (a.to_lowercase(), true),
        None => (coin.symbol.clone(), false),
    };

    if !forced {
        // Pastikan simbol ini di Coin Metrics memang proyek yang sama, bukan tabrakan ticker.
        match c.coinmetrics_full_name(&asset).await {
            Ok(Some(name)) if !names_match(&name, &coin.name) => {
                return Ok(UsersOutcome::NoData(format!(
                    "asset '{asset}' di Coin Metrics bernama '{name}', beda dengan '{}' (isi universe.coinmetrics_asset kalau salah)",
                    coin.name
                )));
            }
            Ok(_) => {}
            Err(e) if is_client_error(&e) => {}
            Err(e) => return Err(e),
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    match c.users_series(&asset).await {
        Ok(series) => match eval::window_stats(&series, now) {
            Some(window) => Ok(UsersOutcome::Data { window, asset }),
            None => Ok(UsersOutcome::NoData(format!(
                "data active addresses asset '{asset}' kurang dari 5 hari per jendela"
            ))),
        },
        Err(e) if is_client_error(&e) => Ok(UsersOutcome::NoData(format!(
            "asset '{asset}' tidak tersedia di Coin Metrics gratis"
        ))),
        Err(e) => Err(e),
    }
}

/// Tandai sebuah kunci state sebagai "tidak aktif lagi". True kalau ada yang berubah.
fn clear_flag(state: &mut State, key: &str) -> bool {
    match state.protocols.get_mut(key) {
        Some(s) if s.was_all_ok => {
            s.was_all_ok = false;
            true
        }
        _ => false,
    }
}

async fn run_cycle(
    cfg: &Config,
    c: &Clients,
    tg: Option<&Telegram>,
    state: &mut State,
    hist: &mut DexHistory,
    subs: &Mutex<Subscribers>,
    mode: Mode,
) -> Result<()> {
    let now = now_ts();

    let coins = c.top_coins(cfg.universe.top_n).await?;
    let protos = c.llama_protocols().await?;
    let rev_rows = c.fees_overview("dailyRevenue").await?;
    let hold_rows = c.fees_overview("dailyHoldersRevenue").await?;
    let universe = sources::build_universe(
        &coins,
        &protos,
        &rev_rows,
        &hold_rows,
        &cfg.universe.defillama_slugs,
    );
    info!(
        top = coins.len(),
        punya_data_fees = universe.len(),
        "universe siap (koin tanpa data fees di DefiLlama tidak bisa memenuhi kriteria revenue/buyback)"
    );

    if mode == Mode::Universe {
        print_universe(&universe, &coins, &cfg.criteria);
        return Ok(());
    }

    let ignore: HashSet<&str> = cfg.universe.ignore.iter().map(String::as_str).collect();
    let crit = &cfg.criteria;
    let (mut lolos_awal, mut alerts) = (0usize, 0usize);
    let mut dirty = false;

    for e in &universe {
        if ignore.contains(e.coin.id.as_str()) {
            continue;
        }

        // Tahap 1: revenue dan buyback dari data massal DefiLlama (tanpa panggilan tambahan).
        let revenue = eval::revenue_check(crit, e.revenue);
        let buyback = eval::buyback_check(crit, e.holders, e.revenue);
        let unv_key = format!("{}#unverified", e.coin.id);
        let proxy_key = format!("{}#dexproxy", e.coin.id);
        if !(revenue.ok && buyback.ok) {
            dirty |= clear_flag(state, &e.coin.id);
            dirty |= clear_flag(state, &unv_key);
            dirty |= clear_flag(state, &proxy_key);
            continue;
        }
        lolos_awal += 1;

        // Tahap 2: user, hanya untuk koin yang sudah lolos dua kriteria di atas.
        let mut unverified: Option<String> = None;
        let (users, asset, users_win) = match users_outcome(c, &e.coin, &cfg.universe.coinmetrics_asset, now).await {
            Ok(UsersOutcome::Data { window, asset }) => (eval::users_check(crit, Some(window)), Some(asset), Some(window)),
            Ok(UsersOutcome::NoData(why)) => {
                unverified = Some(why.clone());
                (Check { ok: false, detail: why }, None, None)
            }
            Err(err) => {
                warn!(coin = %e.coin.id, "dilewati: {err:#}");
                continue;
            }
        };
        let verdict = Verdict { revenue, users, buyback };
        info!(
            coin = %e.coin.id,
            "{}/3 (users: {})",
            verdict.passed(),
            if verdict.users.ok { "ok".to_string() } else { verdict.users.detail.clone() }
        );

        // Jaring pengaman: lolos revenue & buyback tapi data user resmi tidak ada -> jangan hilang diam-diam.
        match &unverified {
            Some(why) => {
                // Snapshot aktivitas DEX sekali per hari (UTC); dasar proxy user dari transaksi DEX.
                let day = snapshot_day(now);
                let mut dex: Option<DexInfo> = None;
                if cfg.general.dex_context && !hist.has(&e.coin.id, day) && hist.try_again(&e.coin.id, day) {
                    dex = c.dex_activity(&e.coin.id).await;
                    if let Some(d) = &dex {
                        hist.record(
                            &e.coin.id,
                            day,
                            DexSnap {
                                txns: d.total_txns_h24,
                                volume: d.volume_h24.unwrap_or(0.0),
                                holders: d.holders,
                            },
                        );
                        if mode == Mode::Live {
                            if let Err(err) = hist.save(&cfg.general.dex_history_file).await {
                                error!("gagal simpan riwayat DEX: {err:#}");
                            }
                        }
                    }
                }
                let proxy = cfg.general.dex_context.then(|| {
                    eval::proxies(
                        crit,
                        &hist.series(&e.coin.id),
                        hist.days(&e.coin.id),
                        &hist.holders_series(&e.coin.id),
                        now,
                    )
                });
                let proxy_pass = proxy.as_ref().is_some_and(|p| p.state == ProxyState::Pass);

                let prev_u = state.protocols.get(&unv_key).cloned().unwrap_or_default();
                let prev_p = state.protocols.get(&proxy_key).cloned().unwrap_or_default();
                let notify = cfg.general.notify_unverified;
                let want_manual = notify && should_alert(&prev_u, true, now, cfg.general.realert_hours);
                // Proxy baru saja lolos (atau pengingat berkala): kabari pemilik walau pesan cek-manual sudah pernah terkirim.
                let want_proxy = notify && proxy_pass && should_alert(&prev_p, true, now, cfg.general.realert_hours);

                if want_manual || want_proxy {
                    if dex.is_none() && cfg.general.dex_context {
                        dex = c.dex_activity(&e.coin.id).await;
                    }
                    let msg = eval::render_unverified(
                        &e.coin,
                        why,
                        &verdict.revenue,
                        &verdict.buyback,
                        dex.as_ref(),
                        proxy.as_ref(),
                    );
                    let sent = match tg {
                        Some(t) => match t.send(&msg).await {
                            Ok(()) => true,
                            Err(err) => {
                                error!(coin = %e.coin.id, "gagal kirim pesan cek-manual: {err:#}");
                                false
                            }
                        },
                        None => {
                            println!("{msg}\n----------");
                            true
                        }
                    };
                    if sent && mode == Mode::Live {
                        for (wanted, key) in [(want_manual, &unv_key), (want_proxy, &proxy_key)] {
                            if wanted {
                                let entry = state.protocols.entry(key.clone()).or_default();
                                entry.was_all_ok = true;
                                entry.last_alert_ts = now;
                            }
                        }
                        if let Err(err) = state.save(&cfg.general.state_file).await {
                            error!("gagal simpan state: {err:#}");
                        }
                    }
                }
                if !proxy_pass {
                    dirty |= clear_flag(state, &proxy_key);
                }
            }
            None => {
                dirty |= clear_flag(state, &unv_key);
                dirty |= clear_flag(state, &proxy_key);
            }
        }

        let prev = state.protocols.get(&e.coin.id).cloned().unwrap_or_default();
        let alert = should_alert(&prev, verdict.all_ok(), now, cfg.general.realert_hours);

        if alert {
            let data = MsgData {
                coin: &e.coin,
                asset: asset.as_deref(),
                verdict: &verdict,
                revenue: e.revenue,
                holders: e.holders,
                users: users_win,
            };
            let msg = build_message(cfg, &data);
            match tg {
                Some(t) => {
                    // Mode html: kalau Telegram menolak (tag/karakter salah), tiap penerima dikirimi versi teks biasa
                    // supaya alert tidak hilang diam-diam.
                    let fallback = match (cfg.message.format, cfg.message.template.as_deref()) {
                        (MessageFormat::Html, Some(tpl)) => eval::render_template(tpl, false, &data).ok(),
                        _ => None,
                    };
                    let n = telegram::broadcast(t, subs, &cfg.subscribers.file, &msg, fallback.as_deref()).await;
                    if n == 0 {
                        error!(coin = %e.coin.id, "tidak ada satupun penerima yang berhasil dikirimi, dicoba lagi putaran berikutnya");
                        continue;
                    }
                    info!(coin = %e.coin.id, penerima = n, "alert terkirim");
                }
                None => println!("{msg}\n----------"),
            }
            alerts += 1;
        }

        if mode == Mode::Live && (alert || prev.was_all_ok != verdict.all_ok()) {
            let entry = state.protocols.entry(e.coin.id.clone()).or_default();
            entry.was_all_ok = verdict.all_ok();
            if alert {
                entry.last_alert_ts = now;
            }
            if let Err(err) = state.save(&cfg.general.state_file).await {
                error!("gagal simpan state: {err:#}");
            }
            dirty = false;
        }
    }

    if dirty && mode == Mode::Live {
        if let Err(err) = state.save(&cfg.general.state_file).await {
            error!("gagal simpan state: {err:#}");
        }
    }
    info!(lolos_revenue_dan_buyback = lolos_awal, alert = alerts, "putaran selesai");
    Ok(())
}

fn print_universe(u: &[Entry], coins: &[Coin], crit: &Criteria) {
    println!(
        "{:>5}  {:<8} {:>10} {:>8} {:>10} {:>6}   rev  buyback",
        "rank", "simbol", "rev/hari", "Δ7d", "buyback7d", "%rev"
    );
    for e in u {
        let rev = e
            .revenue
            .map(|w| {
                (
                    eval::fmt_usd(w.last_avg),
                    w.growth_pct.map(|g| format!("{g:+.0}%")).unwrap_or_else(|| "n/a".into()),
                )
            })
            .unwrap_or_else(|| ("-".into(), "-".into()));
        let (bb, pct) = match (e.holders, e.revenue) {
            (Some(h), Some(r)) if r.last_avg > 0.0 => (
                eval::fmt_usd(h.last_avg * 7.0),
                format!("{:.0}%", h.last_avg / r.last_avg * 100.0),
            ),
            (Some(h), _) => (eval::fmt_usd(h.last_avg * 7.0), "-".into()),
            _ => ("-".into(), "-".into()),
        };
        let mark = |ok: bool| if ok { "✅" } else { "·" };
        println!(
            "{:>5}  {:<8} {:>10} {:>8} {:>10} {:>6}   {}    {}",
            e.coin.rank.map(|r| r.to_string()).unwrap_or_else(|| "?".into()),
            e.coin.symbol.to_uppercase(),
            rev.0,
            rev.1,
            bb,
            pct,
            mark(eval::revenue_check(crit, e.revenue).ok),
            mark(eval::buyback_check(crit, e.holders, e.revenue).ok),
        );
    }

    let matched: HashSet<&str> = u.iter().map(|e| e.coin.id.as_str()).collect();
    let missing: Vec<String> = coins
        .iter()
        .filter(|c| !matched.contains(c.id.as_str()))
        .map(|c| c.symbol.to_uppercase())
        .collect();
    println!(
        "\nTERCAKUP: {} koin. TIDAK TERCAKUP: {} koin (tidak punya data fees yang cocok di DefiLlama, jadi tidak akan pernah alert):",
        u.len(),
        missing.len()
    );
    println!("{}", missing.join(", "));
    println!(
        "\nAda koin di daftar itu yang seharusnya punya revenue? Tambahkan di config.toml:\n\
         [universe.defillama_slugs]\n\
         <id-coingecko> = [\"<slug dari defillama.com/fees/<slug>>\"]"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_cycles_retry_within_five_minutes() {
        assert_eq!(next_wait(false, 60), Duration::from_secs(3600));
        assert_eq!(next_wait(true, 60), Duration::from_secs(300));
        assert_eq!(next_wait(true, 2), Duration::from_secs(120), "interval pendek tidak diperpanjang");
    }

    #[test]
    fn startup_message_content() {
        let m = startup_message(500, 60, Some(3), true, 0, None);
        assert!(m.contains("Bot aktif") && m.contains("top 500 koin tiap 60 menit"));
        assert!(m.contains("Pelanggan: 3") && m.contains("Key CoinGecko: terpasang"));
        assert!(!m.contains("penyalaan ke-"));

        let m = startup_message(100, 30, None, false, 3, Some("state.json rusak <x> & y"));
        assert!(m.contains("Pelanggan: nonaktif") && m.contains("Key CoinGecko: tidak ada"));
        assert!(m.contains("penyalaan ke-4 dalam 5 menit"));
        assert!(m.contains("ditahan"));
        assert!(m.contains("state.json rusak &lt;x&gt; &amp; y"), "peringatan harus di-escape");
    }
}