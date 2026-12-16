# crypto-fundamental-alert

Bot Rust yang kirim alert ke Telegram **hanya kalau 3 kriteria terpenuhi sekaligus**: revenue, user, buyback.
Semua angka = rata-rata 7 hari penuh terakhir vs 7 hari sebelumnya (hari berjalan dibuang).
Semua sumber data dan hosting-nya gratis.

| Kriteria | Sumber (gratis) | Syarat default (ubah di `config.toml`) |
|---|---|---|
| Revenue | DefiLlama `dailyRevenue` | naik ≥10% dan rata-rata ≥$100K/hari |
| User | Coin Metrics Community `AdrActCnt` (active addresses harian **level chain**) | naik ≥5% dan rata-rata ≥1.000/hari |
| Buyback | DefiLlama `dailyHoldersRevenue` (**proxy**) | total 7 hari ≥$50K dan ≥20% dari revenue |

## Jalan gratis di GitHub Actions (tanpa server)

1. Bikin bot lewat @BotFather, simpan token. Kirim `/start` ke bot itu, lalu buka
   `https://api.telegram.org/bot<TOKEN>/getUpdates` untuk lihat `chat.id` lo.
2. Bikin repo GitHub (private boleh) dan push seluruh isi folder ini.
3. Repo → Settings → Secrets and variables → Actions → tambah `TELEGRAM_BOT_TOKEN` dan `TELEGRAM_CHAT_ID`.
4. `cp config.example.toml config.toml`, edit daftar protocol dan threshold, commit dan push.
5. Tab Actions → `fundamental-alert` → Run workflow → centang `test_telegram` untuk tes koneksi. Lalu run tanpa centang untuk tes beneran.
6. Selesai. Bot jalan otomatis tiap hari jam 10:17 WIB. Ubah jadwalnya di `.github/workflows/alert.yml` (baris `cron`).

Catatan GitHub: GitHub bisa menonaktifkan jadwal otomatis di repo publik yang sepi sekitar 60 hari. Kalau itu terjadi, tinggal klik Enable lagi di tab Actions.
Jadwal GitHub juga bisa telat beberapa menit, wajar untuk data harian.

## Atau jalan di laptop / VPS / Raspberry Pi

```
cp .env.example .env            # isi token & chat id
cp config.example.toml config.toml
cargo run --release -- --test-telegram   # tes koneksi
cargo run --release -- --dry-run         # tes logika, cetak alert ke terminal, tidak kirim
cargo run --release                      # jalan terus, cek tiap interval_minutes
```

## Perilaku alert

- Alert keluar saat ketiga kriteria **baru saja** lengkap. Kalau tetap lengkap, diingatkan lagi tiap `realert_hours` (default 168 = seminggu, `0` = jangan).
- Kalau API gagal untuk satu protocol (termasuk protocol yang tidak punya data holders revenue), protocol itu dilewati di putaran tsb dan muncul `WARN` di log. State tidak berubah, jadi tidak ada alert dobel gara-gara error sesaat.
- Kalau Telegram gagal kirim, dicoba lagi di putaran berikutnya.
- State disimpan di `state.json` (di GitHub Actions di-commit balik ke repo).

## Batasan yang perlu lo tahu

- **User = aktivitas chain, bukan user protocol.** Aave dan Uniswap sama-sama di Ethereum, jadi dapat angka user yang sama. Data active users per protocol di DefiLlama cuma ada di tier API berbayar. Di `config.toml` masih bisa dipakai kalau suatu hari lo berlangganan: `users = { source = "defillama_pro" }` plus env `DEFILLAMA_API_KEY`. Active addresses juga mudah dipalsukan di chain yang murah.
- **Buyback = proxy.** `holders revenue` DefiLlama = nilai yang mengalir ke holder token. Di banyak protocol isinya buyback, tapi di sebagian lain bercampur staking reward atau dividen. Cek halaman protocol-nya.
- **Coverage Coin Metrics gratis terbatas.** Cek asset lo ada di https://coverage.coinmetrics.io/. Datanya berlisensi CC BY-NC 4.0 (non-komersial), jadi aman untuk pemakaian pribadi.
- **Slug DefiLlama:** pakai slug dari URL halaman Fees (`defillama.com/fees/<slug>`), kadang beda dari slug TVL.
- Data harian, jadi alert pasti telat dari kejadian aslinya. Ini alat screening fundamental, bukan sinyal timing, dan bukan saran investasi.

Jalankan test: `cargo test`
