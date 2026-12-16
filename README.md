# crypto-fundamental-alert

A Rust bot that sends a Telegram alert **only when three criteria are met at the same time**: revenue, users, and buyback.

Every figure is the average of the last 7 full days compared with the 7 days before that (the current, incomplete day is excluded). All data sources and hosting options are free.

| Criterion | Source (free) | Default condition (configurable in `config.toml`) |
|---|---|---|
| Revenue | DefiLlama `dailyRevenue` | Up at least 10%, with an average of at least $100K/day |
| Users | Coin Metrics Community `AdrActCnt` (daily active addresses, **chain level**) | Up at least 5%, with an average of at least 1,000/day |
| Buyback | DefiLlama `dailyHoldersRevenue` (**proxy**) | 7-day total of at least $50K and at least 20% of revenue |

## Run it for free on GitHub Actions (no server needed)

1. Create a bot with [@BotFather](https://t.me/BotFather) and save the token. Send `/start` to your new bot, then open `https://api.telegram.org/bot<TOKEN>/getUpdates` to find your `chat.id`.
2. Create a GitHub repository (private works fine) and push the contents of this folder to it.
3. Go to Settings → Secrets and variables → Actions and add `TELEGRAM_BOT_TOKEN` and `TELEGRAM_CHAT_ID`.
4. Run `cp config.example.toml config.toml`, edit the protocol list and thresholds, then commit and push.
5. Open the Actions tab → `fundamental-alert` → Run workflow. Check `test_telegram` to verify the connection, then run it again without the checkbox for a real run.
6. Done. The bot now runs automatically every day at 10:17 WIB (03:17 UTC). To change the schedule, edit the `cron` line in `.github/workflows/alert.yml`.

Notes on GitHub Actions:

- GitHub may disable scheduled workflows in inactive public repositories after roughly 60 days. If that happens, just click Enable again in the Actions tab.
- Scheduled runs can be delayed by a few minutes, which is fine for daily data.

## Run it on a laptop, VPS, or Raspberry Pi

```
cp .env.example .env            # fill in your token and chat id
cp config.example.toml config.toml
cargo run --release -- --test-telegram   # test the Telegram connection
cargo run --release -- --dry-run         # test the logic, print alerts to the terminal, send nothing
cargo run --release                      # run continuously, checking every interval_minutes
```

## Alert behavior

- An alert fires when all three criteria have **just** become satisfied. If they stay satisfied, you get a reminder every `realert_hours` (default 168, i.e. one week; set `0` to disable reminders).
- If an API call fails for a protocol (including protocols that have no holders revenue data), that protocol is skipped for the current run and a `WARN` line is logged. State is left unchanged, so a transient error will not cause duplicate alerts.
- If sending to Telegram fails, the bot retries on the next run.
- State is stored in `state.json` (on GitHub Actions it is committed back to the repository).

## Limitations

- **Users reflect chain activity, not protocol users.** Aave and Uniswap both live on Ethereum, so they get the same user figure. Per-protocol active user data on DefiLlama is only available on the paid API tier. If you ever subscribe, you can switch to it in `config.toml` with `users = { source = "defillama_pro" }` and the `DEFILLAMA_API_KEY` environment variable. Also note that active address counts are easy to inflate on low-fee chains.
- **Buyback is a proxy.** DefiLlama's holders revenue is the value flowing to token holders. For many protocols this is buybacks, but for others it is mixed with staking rewards or dividends. Check each protocol's page.
- **Free Coin Metrics coverage is limited.** Make sure your asset is listed at https://coverage.coinmetrics.io/. The data is licensed under CC BY-NC 4.0 (non-commercial), so it is fine for personal use only.
- **DefiLlama slugs:** use the slug from the Fees page URL (`defillama.com/fees/<slug>`), which sometimes differs from the TVL slug.
- The data is daily, so alerts will always lag the underlying events. This is a fundamentals screening tool, not a timing signal, and it is not financial advice.

## Testing

```
cargo test
```
