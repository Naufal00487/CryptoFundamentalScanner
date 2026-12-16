use std::fmt;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::config::SubscribersConfig;
use crate::eval::esc;

#[derive(Debug)]
pub struct TelegramError {
    pub status: u16,
    pub body: String,
}

impl fmt::Display for TelegramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Telegram membalas {}: {}", self.status, self.body)
    }
}

impl std::error::Error for TelegramError {}

fn status_of(e: &anyhow::Error) -> Option<(u16, String)> {
    e.chain()
        .find_map(|c| c.downcast_ref::<TelegramError>())
        .map(|t| (t.status, t.body.clone()))
}

/// Penerima memblokir bot / akunnya dihapus / chat tidak ada: berhenti kirim ke dia.
pub fn is_blocked(e: &anyhow::Error) -> bool {
    status_of(e).is_some_and(|(s, b)| s == 403 || (s == 400 && b.contains("chat not found")))
}

/// Pesan ditolak karena formatnya (misal tag HTML salah), bukan karena penerimanya.
pub fn is_bad_request(e: &anyhow::Error) -> bool {
    status_of(e).is_some_and(|(s, b)| s == 400 && !b.contains("chat not found"))
}

/// `{"ok":false,"error_code":429,"parameters":{"retry_after":7}}` -> 7
fn retry_after_secs(body: &str) -> Option<u64> {
    serde_json::from_str::<Value>(body)
        .ok()?
        .pointer("/parameters/retry_after")?
        .as_u64()
}

pub struct Telegram {
    http: reqwest::Client,
    token: String,
    owner: String,
    api_base: String,
}

impl Telegram {
    pub fn from_env() -> Result<Self> {
        let token = std::env::var("TELEGRAM_BOT_TOKEN").context("TELEGRAM_BOT_TOKEN belum diset")?;
        let owner = std::env::var("TELEGRAM_CHAT_ID").context("TELEGRAM_CHAT_ID belum diset")?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()?;
        let api_base = std::env::var("TELEGRAM_API_BASE")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://api.telegram.org".into());
        Ok(Self {
            http,
            token,
            owner,
            api_base,
        })
    }

    /// Chat ID pemilik bot (selalu menerima alert, tidak perlu /start).
    pub fn owner_id(&self) -> &str {
        &self.owner
    }

    /// Kirim ke pemilik bot.
    pub async fn send(&self, text: &str) -> Result<()> {
        self.send_to(&self.owner, text).await
    }

    /// Kirim satu pesan. Kena flood control Telegram (429), tunggu sesuai `retry_after` lalu coba sekali lagi.
    pub async fn send_to(&self, chat_id: &str, text: &str) -> Result<()> {
        match self.send_once(chat_id, text).await {
            Err(e) if status_of(&e).is_some_and(|(s, _)| s == 429) => {
                let wait = status_of(&e)
                    .and_then(|(_, body)| retry_after_secs(&body))
                    .unwrap_or(5)
                    .min(30)
                    + 1;
                warn!(chat_id = %chat_id, "Telegram 429 (flood control), tunggu {wait} detik lalu coba lagi");
                tokio::time::sleep(Duration::from_secs(wait)).await;
                self.send_once(chat_id, text).await
            }
            other => other,
        }
    }

    async fn send_once(&self, chat_id: &str, text: &str) -> Result<()> {
        let url = format!("{}/bot{}/sendMessage", self.api_base, self.token);
        let resp = self
            .http
            .post(url)
            .json(&json!({
                "chat_id": chat_id,
                "text": text,
                "parse_mode": "HTML",
                "disable_web_page_preview": true,
            }))
            .send()
            .await
            .map_err(|e| e.without_url())?; // URL mengandung token bot, jangan sampai masuk log
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(TelegramError {
                status: status.as_u16(),
                body,
            }
            .into());
        }
        Ok(())
    }

    /// Ambil pesan masuk yang belum dikonfirmasi. `timeout_secs` > 0 = long polling: Telegram menahan
    /// permintaan sampai ada pesan baru (atau waktu habis), jadi pesan masuk langsung terproses.
    pub async fn get_updates(&self, offset: i64, timeout_secs: u64) -> Result<Fetched> {
        let url = format!("{}/bot{}/getUpdates", self.api_base, self.token);
        let resp = self
            .http
            .get(url)
            .timeout(Duration::from_secs(timeout_secs + 15))
            .query(&[
                ("offset", offset.to_string()),
                ("limit", "100".to_string()),
                ("timeout", timeout_secs.to_string()),
                ("allowed_updates", r#"["message"]"#.to_string()),
            ])
            .send()
            .await
            .map_err(|e| e.without_url())?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(TelegramError {
                status: status.as_u16(),
                body,
            }
            .into());
        }
        let v: Value = resp.json().await.map_err(|e| e.without_url())?;
        parse_updates(&v)
    }
}

// ------------------------------------------------------------ pesan masuk

#[derive(Debug, Clone, PartialEq)]
pub struct Incoming {
    pub chat_id: i64,
    /// Hanya chat pribadi yang diproses (grup/channel diabaikan).
    pub private: bool,
    pub name: String,
    pub text: String,
}

#[derive(Debug, Default)]
pub struct Fetched {
    /// Jumlah update mentah (termasuk yang bukan pesan), untuk tahu apakah masih ada halaman berikutnya.
    pub raw_count: usize,
    pub max_id: Option<i64>,
    pub messages: Vec<Incoming>,
}

pub fn parse_updates(v: &Value) -> Result<Fetched> {
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        let why = v.get("description").and_then(Value::as_str).unwrap_or("tanpa keterangan");
        bail!("getUpdates gagal: {why}");
    }
    let arr = v
        .get("result")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("getUpdates: field result tidak ada"))?;
    let mut out = Fetched {
        raw_count: arr.len(),
        ..Fetched::default()
    };
    for u in arr {
        if let Some(id) = u.get("update_id").and_then(Value::as_i64) {
            out.max_id = Some(out.max_id.map_or(id, |m| m.max(id)));
        }
        let Some(m) = u.get("message") else { continue };
        let Some(chat_id) = m.pointer("/chat/id").and_then(Value::as_i64) else {
            continue;
        };
        let name = m
            .pointer("/from/first_name")
            .and_then(Value::as_str)
            .or_else(|| m.pointer("/from/username").and_then(Value::as_str))
            .map(|s| s.chars().take(64).collect::<String>())
            .unwrap_or_else(|| chat_id.to_string());
        out.messages.push(Incoming {
            chat_id,
            private: m.pointer("/chat/type").and_then(Value::as_str) == Some("private"),
            name,
            text: m.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Start,
    Stop,
    Help,
}

/// "/start", "/start@namabot", "/stop sekarang" -> perintahnya. Teks biasa -> None.
pub fn parse_command(text: &str) -> Option<Command> {
    let first = text.split_whitespace().next()?;
    let cmd = first.strip_prefix('/')?;
    let cmd = cmd.split('@').next()?.to_lowercase();
    match cmd.as_str() {
        "start" => Some(Command::Start),
        "stop" => Some(Command::Stop),
        "help" => Some(Command::Help),
        _ => None,
    }
}

// -------------------------------------------------------------- pelanggan

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Subscriber {
    pub chat_id: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub since: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Subscribers {
    /// update_id Telegram berikutnya yang akan diambil (yang sebelumnya sudah diproses).
    #[serde(default)]
    pub offset: i64,
    #[serde(default)]
    pub subscribers: Vec<Subscriber>,
}

impl Subscribers {
    /// File belum ada = daftar kosong. File ada tapi rusak = error (jangan menimpa daftar pelanggan diam-diam).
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

    pub fn contains(&self, chat_id: i64) -> bool {
        self.subscribers.iter().any(|s| s.chat_id == chat_id)
    }

    /// True kalau benar-benar baru ditambahkan.
    pub fn add(&mut self, chat_id: i64, name: &str, now: i64) -> bool {
        if self.contains(chat_id) {
            return false;
        }
        self.subscribers.push(Subscriber {
            chat_id,
            name: name.to_string(),
            since: now,
        });
        true
    }

    /// True kalau ada yang dihapus.
    pub fn remove(&mut self, chat_id: i64) -> bool {
        let before = self.subscribers.len();
        self.subscribers.retain(|s| s.chat_id != chat_id);
        self.subscribers.len() != before
    }
}

const DEFAULT_WELCOME: &str = "👋 Halo {name}! Kamu sekarang berlangganan alert fundamental crypto (gratis).\n\n\
Bot ini memindai top 500 koin setiap hari dan mengirim pesan saat sebuah koin memenuhi 3 kriteria sekaligus: \
revenue naik, user naik, dan ada buyback. Kalau tidak ada yang lolos, bot diam.\n\n\
Perintah: /stop untuk berhenti berlangganan, /help untuk bantuan.\n\n\
⚠️ Ini alat screening otomatis, bukan saran investasi. Data bisa telat atau tidak lengkap, selalu riset sendiri (DYOR).";

const HELP_TEXT: &str = "Bot alert fundamental crypto.\n\n\
/start - berlangganan alert\n\
/stop - berhenti berlangganan\n\
/help - pesan ini\n\n\
Alert dikirim hanya saat ada koin yang memenuhi revenue, user, dan buyback sekaligus. Bukan saran investasi.";

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub added: usize,
    pub removed: usize,
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Proses pesan masuk: /start berlangganan, /stop berhenti, /help bantuan. Balasan dikirim langsung.
/// Offset dimajukan melewati semua update yang sudah diproses.
pub async fn process(
    tg: &Telegram,
    subs: &mut Subscribers,
    cfg: &SubscribersConfig,
    fetched: &Fetched,
    now: i64,
) -> SyncReport {
    let mut rep = SyncReport::default();
    let reply = |chat_id: i64, text: String| async move {
        if let Err(e) = tg.send_to(&chat_id.to_string(), &text).await {
            warn!(chat_id, "gagal membalas: {e:#}");
        }
    };

    for m in fetched.messages.iter().filter(|m| m.private) {
        let Some(cmd) = parse_command(&m.text) else { continue };
        match cmd {
            Command::Help => reply(m.chat_id, HELP_TEXT.to_string()).await,
            Command::Start if m.chat_id.to_string() == tg.owner_id() => {
                reply(m.chat_id, "Kamu pemilik bot ini, otomatis menerima semua alert.".into()).await
            }
            Command::Start if subs.contains(m.chat_id) => {
                reply(m.chat_id, "Kamu sudah berlangganan ✅ Ketik /stop kalau mau berhenti.".into()).await
            }
            Command::Start if subs.subscribers.len() >= cfg.max_subscribers => {
                reply(m.chat_id, "Maaf, kuota pelanggan bot ini sedang penuh.".into()).await
            }
            Command::Start => {
                let tpl = cfg.welcome.as_deref().unwrap_or(DEFAULT_WELCOME);
                let text = esc(&tpl.replace("{name}", &m.name));
                // Hanya dicatat sebagai pelanggan kalau sapaannya benar-benar terkirim (belum memblokir bot).
                match tg.send_to(&m.chat_id.to_string(), &text).await {
                    Ok(()) => {
                        if subs.add(m.chat_id, &m.name, now) {
                            rep.added += 1;
                            info!(chat_id = m.chat_id, total = subs.subscribers.len(), "pelanggan baru");
                            let note = format!(
                                "👤 Pelanggan baru: {} ({}). Total: {}",
                                esc(&m.name),
                                m.chat_id,
                                subs.subscribers.len()
                            );
                            if let Err(e) = tg.send(&note).await {
                                warn!("gagal kabari pemilik: {e:#}");
                            }
                        }
                    }
                    Err(e) => warn!(chat_id = m.chat_id, "sapaan gagal terkirim, tidak didaftarkan: {e:#}"),
                }
            }
            Command::Stop => {
                if subs.remove(m.chat_id) {
                    rep.removed += 1;
                    info!(chat_id = m.chat_id, total = subs.subscribers.len(), "berhenti berlangganan");
                    reply(m.chat_id, "Kamu berhenti berlangganan ✅ Ketik /start kapan saja untuk kembali.".into()).await
                } else {
                    reply(m.chat_id, "Kamu belum berlangganan. Ketik /start untuk mulai.".into()).await
                }
            }
        }
    }

    if let Some(max_id) = fetched.max_id {
        subs.offset = max_id + 1;
    }
    rep
}

/// Ambil dan proses pesan masuk sekali (sampai habis). `timeout_secs` = lama menunggu pesan baru
/// (0 = tidak menunggu). Daftar pelanggan disimpan ke disk setiap ada pesan yang diproses.
/// Kunci `subs` tidak dipegang selama menunggu Telegram, jadi pengiriman alert tidak tertahan.
pub async fn poll_once(
    tg: &Telegram,
    subs: &Mutex<Subscribers>,
    cfg: &SubscribersConfig,
    timeout_secs: u64,
) -> Result<SyncReport> {
    let mut total = SyncReport::default();
    for _ in 0..5 {
        let offset = subs.lock().await.offset;
        let fetched = tg.get_updates(offset, timeout_secs).await?;
        if fetched.max_id.is_none() {
            break;
        }
        let mut guard = subs.lock().await;
        let rep = process(tg, &mut guard, cfg, &fetched, now_secs()).await;
        guard.save(&cfg.file).await?;
        drop(guard);
        total.added += rep.added;
        total.removed += rep.removed;
        if fetched.raw_count < 100 {
            break;
        }
    }
    Ok(total)
}

/// Dengarkan pesan masuk selamanya (jalan di latar belakang selama bot hidup).
pub async fn poll_loop(tg: Arc<Telegram>, subs: Arc<Mutex<Subscribers>>, cfg: SubscribersConfig) {
    let mut backoff = Duration::from_secs(5);
    loop {
        match poll_once(&tg, &subs, &cfg, 30).await {
            Ok(_) => {
                backoff = Duration::from_secs(5);
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            Err(e) => {
                if status_of(&e).is_some_and(|(s, _)| s == 409) {
                    error!(
                        "Telegram 409: ada proses lain yang juga memanggil getUpdates (bot ini jalan di tempat lain?) \
                         atau webhook masih aktif. Pelanggan baru tidak akan terproses sampai itu dibereskan: {e:#}"
                    );
                } else {
                    warn!("polling pelanggan gagal, coba lagi sebentar lagi: {e:#}");
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(300));
            }
        }
    }
}

/// Kirim ke pemilik + semua pelanggan. `fallback` = versi teks biasa kalau Telegram menolak format pesan utama.
/// Pelanggan yang memblokir bot otomatis dihapus dari daftar. Mengembalikan jumlah penerima yang berhasil
/// (0 = tidak ada satupun, pemanggil sebaiknya mencoba lagi nanti).
pub async fn broadcast(
    tg: &Telegram,
    subs: &Mutex<Subscribers>,
    file: &str,
    msg: &str,
    fallback: Option<&str>,
) -> usize {
    let mut targets: Vec<(String, bool)> = vec![(tg.owner_id().to_string(), true)];
    targets.extend(
        subs.lock()
            .await
            .subscribers
            .iter()
            .map(|s| s.chat_id.to_string())
            .filter(|id| id != tg.owner_id())
            .map(|id| (id, false)),
    );

    let mut delivered = 0;
    let mut blocked: Vec<i64> = Vec::new();
    for (i, (id, is_owner)) in targets.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(60)).await; // jauh di bawah batas Telegram (~30 pesan/detik)
        }
        let mut r = tg.send_to(id, msg).await;
        if let (Err(e), Some(fb)) = (&r, fallback) {
            if is_bad_request(e) {
                warn!(chat_id = %id, "Telegram menolak format pesan ({e:#}), kirim ulang sebagai teks biasa");
                r = tg.send_to(id, fb).await;
            }
        }
        match r {
            Ok(()) => delivered += 1,
            Err(e) if !*is_owner && is_blocked(&e) => {
                info!(chat_id = %id, "pelanggan memblokir bot, dihapus dari daftar");
                if let Ok(n) = id.parse() {
                    blocked.push(n);
                }
            }
            Err(e) => error!(chat_id = %id, "gagal kirim: {e:#}"),
        }
    }

    if !blocked.is_empty() {
        let mut g = subs.lock().await;
        let mut changed = false;
        for id in blocked {
            changed |= g.remove(id);
        }
        if changed {
            if let Err(e) = g.save(file).await {
                error!("gagal simpan daftar pelanggan: {e:#}");
            }
        }
    }
    delivered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_parsed_like_telegram_sends_them() {
        assert_eq!(parse_command("/start"), Some(Command::Start));
        assert_eq!(parse_command("/START"), Some(Command::Start));
        assert_eq!(parse_command("/start@alertku_bot"), Some(Command::Start));
        assert_eq!(parse_command("/start abc123"), Some(Command::Start));
        assert_eq!(parse_command("  /stop sekarang"), Some(Command::Stop));
        assert_eq!(parse_command("/help"), Some(Command::Help));
        assert_eq!(parse_command("start"), None);
        assert_eq!(parse_command("halo /start"), None);
        assert_eq!(parse_command("/unknown"), None);
        assert_eq!(parse_command(""), None);
    }

    #[test]
    fn subscribers_add_remove_are_idempotent() {
        let mut s = Subscribers::default();
        assert!(s.add(1, "A", 10));
        assert!(!s.add(1, "A lagi", 20), "daftar dobel tidak boleh");
        assert!(s.add(2, "B", 30));
        assert_eq!(s.subscribers.len(), 2);
        assert!(s.remove(1));
        assert!(!s.remove(1));
        assert!(s.contains(2) && !s.contains(1));
    }

    #[test]
    fn updates_parse_messages_and_track_offset() {
        let v = json!({"ok": true, "result": [
            {"update_id": 10, "message": {"chat": {"id": 111, "type": "private"}, "from": {"first_name": "Budi"}, "text": "/start"}},
            {"update_id": 12, "message": {"chat": {"id": -5, "type": "group"}, "from": {"first_name": "X"}, "text": "/start"}},
            {"update_id": 11, "edited_message": {"chat": {"id": 1, "type": "private"}}},
            {"update_id": 13, "message": {"chat": {"id": 222, "type": "private"}, "from": {"username": "siti"}, "sticker": {}}}
        ]});
        let f = parse_updates(&v).unwrap();
        assert_eq!(f.raw_count, 4);
        assert_eq!(f.max_id, Some(13));
        assert_eq!(f.messages.len(), 3);
        assert_eq!(f.messages[0], Incoming { chat_id: 111, private: true, name: "Budi".into(), text: "/start".into() });
        assert!(!f.messages[1].private);
        assert_eq!(f.messages[2].name, "siti");
        assert_eq!(f.messages[2].text, "");

        assert!(parse_updates(&json!({"ok": false, "description": "Conflict"})).unwrap_err().to_string().contains("Conflict"));
        assert_eq!(parse_updates(&json!({"ok": true, "result": []})).unwrap().max_id, None);
    }

    #[test]
    fn retry_after_is_read_from_telegram_body() {
        assert_eq!(retry_after_secs(r#"{"ok":false,"error_code":429,"parameters":{"retry_after":7}}"#), Some(7));
        assert_eq!(retry_after_secs(r#"{"ok":false,"error_code":429}"#), None);
        assert_eq!(retry_after_secs("bukan json"), None);
    }

    #[test]
    fn error_classification() {
        let blocked: anyhow::Error = TelegramError { status: 403, body: "Forbidden: bot was blocked by the user".into() }.into();
        let gone: anyhow::Error = TelegramError { status: 400, body: "Bad Request: chat not found".into() }.into();
        let parse: anyhow::Error = TelegramError { status: 400, body: "Bad Request: can't parse entities".into() }.into();
        let server: anyhow::Error = TelegramError { status: 502, body: "".into() }.into();
        assert!(is_blocked(&blocked) && is_blocked(&gone));
        assert!(!is_blocked(&parse) && !is_blocked(&server));
        assert!(is_bad_request(&parse));
        assert!(!is_bad_request(&gone) && !is_bad_request(&blocked));
        // tetap terdeteksi walau dibungkus context
        assert!(is_blocked(&blocked.context("kirim ke X")));
    }

    #[tokio::test]
    async fn load_save_roundtrip_and_strict_on_corruption() {
        let dir = std::env::temp_dir().join(format!("subs-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("subscribers.json");
        let p = path.to_str().unwrap();

        assert_eq!(Subscribers::load(p).await.unwrap().subscribers.len(), 0, "file belum ada = kosong");

        let mut s = Subscribers { offset: 42, ..Default::default() };
        s.add(7, "Budi", 99);
        s.save(p).await.unwrap();
        let back = Subscribers::load(p).await.unwrap();
        assert_eq!(back.offset, 42);
        assert_eq!(back.subscribers, vec![Subscriber { chat_id: 7, name: "Budi".into(), since: 99 }]);

        std::fs::write(&path, "{ bukan json").unwrap();
        assert!(Subscribers::load(p).await.is_err(), "file rusak tidak boleh diam-diam dianggap kosong");
        std::fs::remove_dir_all(&dir).ok();
    }
}