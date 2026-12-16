use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::eval::DAY;
use crate::sources::Series;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub protocols: HashMap<String, ProtoState>,
    /// Catatan kapan bot terakhir dinyalakan (untuk pemberitahuan "bot aktif" dan deteksi restart beruntun).
    #[serde(default)]
    pub startup: StartupInfo,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartupInfo {
    pub last_start_ts: i64,
    /// Berapa kali bot menyala lagi dalam jarak kurang dari 5 menit dari penyalaan sebelumnya.
    pub quick_restarts: u32,
}

/// Restart yang jaraknya kurang dari ini dianggap beruntun.
const QUICK_RESTART_SECS: i64 = 300;
/// Setelah sekian restart beruntun, pemberitahuan "bot aktif" ditahan (cegah banjir pesan kalau bot crash-loop).
const MAX_QUICK_NOTICES: u32 = 3;

/// Hitung catatan penyalaan baru dan apakah pemberitahuan "bot aktif" boleh dikirim.
pub fn startup_decision(prev: &StartupInfo, now: i64) -> (StartupInfo, bool) {
    let quick = prev.last_start_ts > 0 && now - prev.last_start_ts < QUICK_RESTART_SECS;
    let quick_restarts = if quick { prev.quick_restarts + 1 } else { 0 };
    (
        StartupInfo {
            last_start_ts: now,
            quick_restarts,
        },
        quick_restarts <= MAX_QUICK_NOTICES,
    )
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ProtoState {
    pub was_all_ok: bool,
    pub last_alert_ts: i64,
}

impl State {
    /// File belum ada = kosong. File tidak bisa dibaca = error (jangan reset diam-diam).
    /// File ada tapi isinya rusak = dipindah ke `<file>.corrupt-<waktu>` (kalau `rename_corrupt`) dan mulai dari kosong,
    /// dengan pesan peringatan yang dikembalikan supaya bisa diberitahukan ke pemilik.
    pub async fn load(path: &str, rename_corrupt: bool) -> Result<(State, Option<String>)> {
        let raw = match tokio::fs::read_to_string(path).await {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((State::default(), None)),
            Err(e) => return Err(e).with_context(|| format!("gagal baca {path}")),
        };
        match serde_json::from_str(&raw) {
            Ok(state) => Ok((state, None)),
            Err(e) => {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let backup = format!("{path}.corrupt-{ts}");
                let moved = rename_corrupt && tokio::fs::rename(path, &backup).await.is_ok();
                let msg = if moved {
                    format!("{path} rusak ({e}); dipindah ke {backup}, riwayat alert dimulai dari kosong")
                } else {
                    format!("{path} rusak ({e}); riwayat alert dimulai dari kosong")
                };
                Ok((State::default(), Some(msg)))
            }
        }
    }

    /// Tulis ke file sementara lalu rename, supaya state tidak rusak kalau proses mati di tengah.
    pub async fn save(&self, path: &str) -> Result<()> {
        let tmp = format!("{path}.tmp");
        tokio::fs::write(&tmp, serde_json::to_vec_pretty(self)?).await?;
        tokio::fs::rename(&tmp, path).await?;
        Ok(())
    }
}

/// Snapshot aktivitas DEX satu koin pada satu hari.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DexSnap {
    /// Total transaksi (buy + sell) 24 jam dari semua pool token itu.
    pub txns: u64,
    pub volume: f64,
    /// Jumlah holder token pada hari itu (kalau datanya tersedia).
    #[serde(default)]
    pub holders: Option<u64>,
}

/// Riwayat snapshot DEX yang dicatat bot sendiri (DexScreener tidak menyediakan data historis).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DexHistory {
    /// koin -> (unix timestamp 00:00 UTC hari yang diwakili -> snapshot)
    #[serde(default)]
    pub coins: HashMap<String, BTreeMap<i64, DexSnap>>,
    /// Berapa kali pengambilan snapshot dicoba untuk (koin, hari). Hanya di memori.
    #[serde(skip)]
    attempts: HashMap<(String, i64), u8>,
}

/// Maksimal percobaan ambil snapshot per koin per hari (koin tanpa data DEX tidak perlu dicoba tiap jam).
const MAX_DEX_ATTEMPTS: u8 = 3;

const KEEP_DAYS: i64 = 45;

/// Snapshot bisa diambil kapan saja; hitungan "24 jam terakhir" paling mewakili hari KEMARIN (UTC),
/// jadi diberi label itu. Dengan begitu hari berjalan yang belum lengkap tidak ikut terhitung.
pub fn snapshot_day(now: i64) -> i64 {
    now.div_euclid(DAY) * DAY - DAY
}

impl DexHistory {
    /// File belum ada = kosong. File ada tapi rusak = error (jangan menimpa riwayat diam-diam).
    pub async fn load(path: &str) -> Result<Self> {
        match tokio::fs::read_to_string(path).await {
            Ok(s) => serde_json::from_str(&s)
                .with_context(|| format!("{path} bukan JSON yang valid; perbaiki atau hapus file itu")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("gagal baca {path}")),
        }
    }

    pub async fn save(&self, path: &str) -> Result<()> {
        let tmp = format!("{path}.tmp");
        tokio::fs::write(&tmp, serde_json::to_vec_pretty(self)?).await?;
        tokio::fs::rename(&tmp, path).await?;
        Ok(())
    }

    /// True kalau masih boleh mencoba ambil snapshot koin ini untuk hari ini (dan mencatat percobaannya).
    pub fn try_again(&mut self, coin: &str, day: i64) -> bool {
        let n = self.attempts.entry((coin.to_string(), day)).or_insert(0);
        if *n >= MAX_DEX_ATTEMPTS {
            false
        } else {
            *n += 1;
            true
        }
    }

    pub fn has(&self, coin: &str, day: i64) -> bool {
        self.coins.get(coin).is_some_and(|m| m.contains_key(&day))
    }

    pub fn record(&mut self, coin: &str, day: i64, snap: DexSnap) {
        let m = self.coins.entry(coin.to_string()).or_default();
        m.insert(day, snap);
        m.retain(|d, _| *d > day - KEEP_DAYS * DAY);
    }

    /// Deret harian jumlah transaksi, urut naik.
    pub fn series(&self, coin: &str) -> Series {
        self.coins
            .get(coin)
            .map(|m| m.iter().map(|(d, s)| (*d, s.txns as f64)).collect())
            .unwrap_or_default()
    }

    /// Deret harian jumlah holder (hanya hari yang punya datanya), urut naik.
    pub fn holders_series(&self, coin: &str) -> Series {
        self.coins
            .get(coin)
            .map(|m| m.iter().filter_map(|(d, s)| s.holders.map(|h| (*d, h as f64))).collect())
            .unwrap_or_default()
    }

    pub fn days(&self, coin: &str) -> usize {
        self.coins.get(coin).map_or(0, BTreeMap::len)
    }
}

/// Alert saat kriteria baru saja lengkap (transisi). Kalau terus lengkap, ingatkan lagi tiap `realert_hours` (0 = tidak).
pub fn should_alert(prev: &ProtoState, all_ok: bool, now: i64, realert_hours: u64) -> bool {
    if !all_ok {
        return false;
    }
    if !prev.was_all_ok {
        return true;
    }
    realert_hours > 0 && now - prev.last_alert_ts >= realert_hours as i64 * 3600
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_logic() {
        let fresh = ProtoState::default();
        assert!(should_alert(&fresh, true, 1000, 168));
        assert!(!should_alert(&fresh, false, 1000, 168));

        let already = ProtoState { was_all_ok: true, last_alert_ts: 0 };
        assert!(!should_alert(&already, true, 3600, 168)); // masih dalam cooldown
        assert!(should_alert(&already, true, 168 * 3600, 168)); // cooldown lewat
        assert!(!should_alert(&already, true, 999_999_999, 0)); // realert dimatikan
    }

    #[test]
    fn snapshot_day_is_yesterday_midnight_utc() {
        let now = 1_796_292_000; // 2026-12-03 10:00 UTC
        assert_eq!(snapshot_day(now), 1_796_256_000 - DAY);
        // jam berapa pun di hari yang sama, labelnya sama
        assert_eq!(snapshot_day(now), snapshot_day(1_796_256_000 + 5));
        assert_eq!(snapshot_day(now), snapshot_day(1_796_256_000 + DAY - 1));
    }

    #[test]
    fn dex_history_records_dedupes_and_prunes() {
        let mut h = DexHistory::default();
        let d0 = 1_796_169_600; // hari ke-0
        assert!(!h.has("x", d0));
        h.record("x", d0, DexSnap { txns: 10, volume: 1.0, holders: None });
        h.record("x", d0, DexSnap { txns: 20, volume: 2.0, holders: None }); // hari yang sama ditimpa, bukan ditambah
        assert!(h.has("x", d0));
        assert_eq!(h.days("x"), 1);
        assert_eq!(h.series("x"), vec![(d0, 20.0)]);
        assert_eq!(h.days("y"), 0);
        assert!(h.series("y").is_empty());

        for i in 1..=50 {
            h.record("x", d0 + i * DAY, DexSnap { txns: i as u64, volume: 0.0, holders: None });
        }
        assert!(h.days("x") <= 45, "riwayat lama dipangkas, sisa {}", h.days("x"));
        assert!(!h.has("x", d0));
    }

    #[test]
    fn startup_notice_is_throttled_for_crash_loops() {
        let first = startup_decision(&StartupInfo::default(), 1_000_000);
        assert_eq!(first, (StartupInfo { last_start_ts: 1_000_000, quick_restarts: 0 }, true));

        // restart manual beberapa kali dalam 5 menit: 3 pemberitahuan pertama masih dikirim
        let mut info = first.0;
        let mut sent = vec![];
        for i in 1..=6 {
            let (next, send) = startup_decision(&info, 1_000_000 + i * 30);
            sent.push(send);
            info = next;
        }
        assert_eq!(sent, vec![true, true, true, false, false, false]);
        assert_eq!(info.quick_restarts, 6);

        // bot stabil lebih dari 5 menit lalu menyala lagi: hitungan reset dan pemberitahuan dikirim
        let (after, send) = startup_decision(&info, info.last_start_ts + 301);
        assert!(send);
        assert_eq!(after.quick_restarts, 0);
    }

    #[test]
    fn dex_attempts_are_capped_per_coin_per_day() {
        let mut h = DexHistory::default();
        assert!(h.try_again("x", 10) && h.try_again("x", 10) && h.try_again("x", 10));
        assert!(!h.try_again("x", 10), "percobaan ke-4 di hari yang sama ditolak");
        assert!(h.try_again("x", 11), "hari baru = jatah baru");
        assert!(h.try_again("y", 10), "koin lain tidak terpengaruh");
    }

    #[tokio::test]
    async fn state_load_never_resets_silently() {
        let dir = std::env::temp_dir().join(format!("state-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let p = path.to_str().unwrap();

        // belum ada: kosong tanpa peringatan
        let (s, warn) = State::load(p, true).await.unwrap();
        assert!(s.protocols.is_empty() && warn.is_none());

        // file lama (tanpa field startup) tetap terbaca utuh
        std::fs::write(&path, r#"{"protocols": {"aave": {"was_all_ok": true, "last_alert_ts": 5}}}"#).unwrap();
        let (s, warn) = State::load(p, true).await.unwrap();
        assert!(warn.is_none() && s.protocols["aave"].was_all_ok);
        assert_eq!(s.startup, StartupInfo::default());

        // rusak + boleh rename: dipindah, ada peringatan, mulai kosong
        std::fs::write(&path, "{ rusak").unwrap();
        let (s, warn) = State::load(p, true).await.unwrap();
        assert!(s.protocols.is_empty());
        assert!(warn.unwrap().contains("dipindah ke"));
        assert!(!path.exists(), "file rusak harus dipindahkan, bukan ditimpa");
        let backups = std::fs::read_dir(&dir).unwrap().filter(|e| {
            e.as_ref().unwrap().file_name().to_string_lossy().contains("state.json.corrupt-")
        });
        assert_eq!(backups.count(), 1);

        // rusak tapi mode tanpa rename (dry-run): file dibiarkan
        std::fs::write(&path, "{ rusak lagi").unwrap();
        let (_, warn) = State::load(p, false).await.unwrap();
        assert!(warn.is_some() && path.exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn old_history_files_without_holders_still_load() {
        let old = r#"{"coins": {"x": {"100": {"txns": 5, "volume": 1.0}}}}"#;
        let h: DexHistory = serde_json::from_str(old).unwrap();
        assert_eq!(h.series("x"), vec![(100, 5.0)]);
        assert!(h.holders_series("x").is_empty());
    }

    #[tokio::test]
    async fn dex_history_roundtrip_and_strict_on_corruption() {
        let dir = std::env::temp_dir().join(format!("dexhist-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dex_history.json");
        let p = path.to_str().unwrap();
        assert_eq!(DexHistory::load(p).await.unwrap().days("x"), 0);

        let mut h = DexHistory::default();
        h.record("x", 86_400 * 100, DexSnap { txns: 7, volume: 1.5, holders: Some(900) });
        h.save(p).await.unwrap();
        let back = DexHistory::load(p).await.unwrap();
        assert_eq!(back.series("x"), vec![(86_400 * 100, 7.0)]);
        assert_eq!(back.holders_series("x"), vec![(86_400 * 100, 900.0)]);

        std::fs::write(&path, "{ rusak").unwrap();
        assert!(DexHistory::load(p).await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}