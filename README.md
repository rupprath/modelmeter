# ModelMeter

A free, open-source desktop application that aggregates AI provider API usage and billing data into a single unified view.

## What it does

ModelMeter polls each provider's usage and billing endpoints on a configurable schedule and shows balances, cost breakdowns, and spending trends in one customisable dashboard. No code instrumentation, no traffic proxy, no third-party data routing — your API keys are sent only to the provider that owns them. For Claude subscriptions, ModelMeter runs the Claude Code program installed on your computer, which contacts Anthropic with your Claude sign-in.

- **Dashboard** — spend per provider and in total, Claude plan limits, and ElevenLabs credits.
- **Detail screen** for each OpenAI and Anthropic account, opened from its dashboard card — cost, tokens and requests by model, per day or hour.
- **Providers screen** — add, rename, reorder, pause or remove providers, and replace their keys. A key is checked with the provider before it is saved.
- **Budgets and alerts** — monthly budgets per account and overall, an alerts screen, and desktop notifications when something needs your attention.

## Supported providers

| Provider | Status | Native unit | Auth method |
|---|---|---|---|
| OpenAI | v1 | USD | Admin API key |
| Anthropic | v1 | USD | Admin API key |
| Claude (Claude Code) | v1 | % quota | Your Claude Code sign-in — no API key required |
| ElevenLabs | v1 | credits | Read-only API key (`sk_…`, User: Read scope only) |

You can add several accounts of each provider, and several Claude subscriptions.

ModelMeter groups providers by native unit on the dashboard. Dollar-denominated providers (OpenAI, Anthropic) appear under **API providers** and contribute to the aggregate spend chart, unless you exclude an account from the totals. Claude subscriptions appear under **Claude subscriptions** as percentages of their limits, and ElevenLabs under **Credit plans** in credits.

## Setting up Claude (Claude Code)

The Claude provider shows how much of your Claude plan's usage limits is used — the same figures that Claude Code's `/usage` command displays. You can add several subscriptions, for example a personal and a work one.

**Requirements:**

- Claude Code **2.1.273 or later** installed on your machine. The native installation is recommended. If ModelMeter does not find it, you can set its location.
- A Claude subscription, signed in to Claude Code

**Adding a subscription**

1. On the Providers screen choose **Add provider**, select **Claude subscription** and click **Continue**.
2. To add the account Claude Code is already signed in to on this computer, click **Add** under **Default Claude Code sign-in**.
3. To add a further account, under **Add another account** enter a name such as `Work`. ModelMeter proposes a profile folder, which you can change. Click **Continue**, then **Open sign-in**, finish Claude Code's sign-in in your browser, and click **Add subscription**.

On Windows the sign-in opens in a console window. On other systems ModelMeter shows the command to run in a terminal.

**How readings are taken**

ModelMeter runs your installed Claude Code and asks it for its usage report: `claude -p /usage` with structured output, in an empty folder, without tools, MCP servers or your settings. This is a built-in command of Claude Code: it uses no tokens and costs nothing. ModelMeter also runs `claude auth status` to see which account is signed in, and `claude --version`.

- ModelMeter never reads Claude Code's credentials, and never sees your password or sign-in token.
- Each subscription is checked at most once every 5 minutes. The only exceptions are the first reading and the one after you sign in again.
- The usage report is marked experimental by Anthropic. If there is any sign that Claude Code ran the request as a prompt, which would count toward your plan, ModelMeter stops asking for all subscriptions until Claude Code is updated or you choose to check again. It also stops if two requests in a row, at least 5 minutes apart, do not finish in time, but then tries again by itself every hour. If Claude Code gives no report for one subscription three times in a row, that subscription is checked once an hour.

**Several subscriptions**

Claude Code keeps accounts apart by configuration folder (`CLAUDE_CONFIG_DIR`). The first subscription normally uses the default Claude Code sign-in; each further one gets a folder of its own, by default `~/.claude-accounts/<name>` (on Windows `%USERPROFILE%\.claude-accounts\<name>`), in which you sign in once with Claude Code's own sign-in. Sign-ins last about 30 days. Removing a subscription from ModelMeter leaves its folder and sign-in as they are.

**What is displayed:**

One bar for each limit your plan has, with the time it resets — for example the 5-hour session, the 7-day limit for all models, and 7-day limits for single models — and your extra usage, if enabled.

## Why administrative API keys are required

This section applies to OpenAI and Anthropic only. The Claude (Claude Code) provider uses a different authentication method and does not require an admin key.

ModelMeter reads usage and billing data from each provider's management-tier APIs — not the inference endpoints that regular API keys are scoped to.

A standard API key (an OpenAI `sk-proj-…` project key, a regular Anthropic `sk-ant-api-…` key) only authorizes inference calls. It cannot read your organization's usage metrics or cost report because those endpoints sit behind a separate permission boundary that only admin-tier credentials can cross.

When you enter a non-admin key, ModelMeter detects the insufficient permissions during key validation and tells you which kind of key is needed and where to create it.

## Getting your admin key

### OpenAI

OpenAI uses organization-level Admin API keys (identifiable by the `sk-admin-…` prefix), which are distinct from project keys (`sk-proj-…`) and standard user keys (`sk-…`). Only an admin key can call the `/v1/organization/usage` and `/v1/organization/costs` endpoints that ModelMeter depends on.

Create one at: https://platform.openai.com/settings/organization/admin-keys

**Use a read-only key.** When creating the key in the OpenAI console you will be offered a read-only option. Always choose read-only. ModelMeter only ever reads data — it never writes — and a read-only key cannot be used to modify your organization, rotate other keys, or take any destructive action if it were ever compromised.

### Anthropic

Anthropic gives usage and cost data only to an Admin API key, which starts with `sk-ant-admin`. A regular API key (`sk-ant-api…`) only authorizes inference calls and is refused.

Create one in the Claude Console under **Settings → Admin keys**. Only an admin of a Claude Console organization can create it. An individual account has to set up an organization first, under **Settings → Organization**. No Enterprise plan is needed.

See Anthropic's page: https://platform.claude.com/docs/en/manage-claude/admin-api-keys

### ElevenLabs

ElevenLabs reports usage in **credits**, not dollars. Their per-credit dollar value varies across plans (Creator / Pro / Scale / Business / annual / promotional / enterprise) and is not exposed in an API-stable way that we can trust. The dashboard therefore shows credits consumed, credits remaining in the current period, and the daily credit chart in native units — no fabricated dollar conversion. If overage is currently being charged against your account, it appears as a real USD figure next to the credit totals.

**Read-only keys are strongly recommended and fully supported.** Unlike OpenAI and Anthropic, ElevenLabs lets you scope a key to specific permission groups when you create it. ModelMeter only needs `User: Read` — every other group can be set to "No Access," including Text-to-Speech. A key scoped this narrowly cannot generate audio, cannot modify your account, cannot rotate other keys; the worst a leak can do is disclose your quota usage.

**Generating the key:**

1. Open [elevenlabs.io](https://elevenlabs.io/app/settings/api-keys) → your profile → **API keys**
2. Click **Create New**
3. Set **every** endpoint permission group to **No Access**, except **User → Read**
   - Critically: Text-to-Speech, Speech-to-Speech, Speech-to-Text, Voices (write), Models, and every other group should be **No Access**
4. Name the key something memorable (e.g. "ModelMeter — read-only") and create it
5. Copy the key — it starts with `sk_` and is shown only once
6. Paste it into the **API Key** field in ModelMeter's **Add provider** dialog

If you paste a key with a different prefix or a key that lacks User: Read, ModelMeter detects the mismatch during validation and shows you the specific scope to enable.

### A note on read-only admin keys

Read-only admin keys limit the blast radius of a compromised key to data exposure only — they cannot be used to modify your account or make changes on your behalf. OpenAI supports this today and we strongly recommend using it. Anthropic does not currently offer a read-only variant of their admin keys, so a full admin key is required there for now. We will update this documentation if that changes.

## A note on API design

We would really like to see a uniform API structure with read-only keys from inference providers. Ideally every provider would offer a single read-only credential that grants access to usage and billing data without any write permissions or inference capabilities — the same key, the same endpoint shape, the same pagination model. That would let ModelMeter (and tools like it) be added in minutes rather than hours, and would make it practical for users to grant monitoring access without exposing their full admin key surface. If you work at an AI provider and are thinking about your management API design, please consider this.

## Providers we plan to implement

The following providers have been researched and confirmed to expose a REST balance endpoint with pay-as-you-go billing (no recurring subscription required). They are queued for implementation in upcoming releases.

- [ ] **DeepSeek** — `GET https://api.deepseek.com/user/balance`. Standard API key. 5 million free tokens on signup, pay-as-you-go after.
- [ ] **HeyGen** — `GET https://api.heygen.com/v2/user/remaining_quota`. Standard API key. $5 one-time credit purchase, no subscription. Balance display only (no usage history available from the provider).
- [ ] **Stability AI** — `GET https://api.stability.ai/v1/user/balance`. Standard API key. Pay-as-you-go credits (1 credit = $0.01). Balance display only.
- [ ] **OpenRouter** — `GET https://openrouter.ai/api/v1/credits`. Standard API key. LLM aggregator — one key gives access to many underlying models. $5 minimum credit top-up.

## Providers we would like to add in the future

These providers have something compatible with ModelMeter but aren't yet a clean fit. We are watching for the specific gap to close.

### Google (Gemini)

We want to support Gemini but Google does not currently offer a REST API for querying cost or spend data. The Google AI Studio billing dashboard shows this information in the UI, but there is no programmatic equivalent — no endpoint you can call to retrieve your total spend for a date range.

The only programmatic path Google provides is [BigQuery billing export](https://cloud.google.com/billing/docs/how-to/export-data-bigquery), which requires the user to manually enable billing export in the Google Cloud Console, wait 24 or more hours for data to populate, configure a service account with BigQuery permissions, and pay per-query fees on every sync. This is too heavy a setup burden to ship as a good experience in ModelMeter.

We are watching for Google to release a direct cost API. If they do, adding Gemini support will be straightforward.

## Providers we cannot support at this time

These providers were researched but do not currently expose programmatic access to balance or billing data. They cannot be added to ModelMeter until they ship a REST balance endpoint.

- **Mistral AI** — No REST endpoint for balance or billing; data is shown in console.mistral.ai only.
- **Groq** — No billing REST API. A community feature request is open but unimplemented.
- **Together AI** — No balance or billing REST API; web console only.
- **Perplexity** — No balance REST API; web console only.
- **Cohere** — No balance REST API; web console only.
- **Fireworks AI** — Balance accessible only via the `firectl` CLI tool, not REST.
- **Replicate** — No balance or billing REST API; web console only.
- **AI21 Labs** — No balance or billing REST API; web console only.
- **Cerebras** — No balance REST API. Also requires a $10 minimum deposit.
- **Hugging Face** — No balance REST API; quota visible in dashboard only.
- **Runway ML** — No balance REST API; also requires a $10 minimum credit purchase.
- **Nvidia NIM** — No balance REST API; free credits visible in dashboard only.
- **Lambda Labs** — No balance REST API; billing is for GPU compute, viewable in console only.

If any of these providers add a REST balance endpoint, please open an issue.

## Platform

- **Windows** — Windows 10 (build 1803) and later
- **macOS** — macOS 10.15 (Catalina) and later *(untested — builds are produced but have not been verified on real hardware)*. The sign-in for an additional Claude subscription is started from a terminal command that the app shows.

## Getting started

### Option 1 — Download the pre-built binary (recommended)

**[Download the latest ModelMeter for Windows (.exe)](https://github.com/rupprath/modelmeter/releases/latest/download/modelmeter.exe)**

Or browse all releases on the [Releases page](https://github.com/rupprath/modelmeter/releases). No installer, no runtime dependencies, no admin rights required.

On first launch, add your first provider: an API key, or a Claude subscription you use with Claude Code.

> **Note:** Releases are currently unsigned. Windows may show a SmartScreen warning — click "More info" then "Run anyway." On macOS, right-click the app, choose Open, then click Open.

### Option 2 — Build from source

**Prerequisites:**
- [Rust](https://rustup.rs/) (stable; version pinned in `rust-toolchain.toml`)
- [Node.js](https://nodejs.org/) 18 or later
- **Windows only:** pre-built OpenSSL 3.x static libraries (see below)

```sh
git clone https://github.com/rupprath/modelmeter.git
cd modelmeter
npm install
npm run tauri build
```

The binary lands at `target/release/modelmeter.exe` (Windows) or `target/release/modelmeter` (macOS).

**Windows — OpenSSL:**
Download OpenSSL 3.x for Windows x64 MSVC from [slproweb.com](https://slproweb.com/products/Win32OpenSSL.html) (or via `vcpkg install openssl:x64-windows-static-md`) and place the headers and `.lib` files at:
- `deps/openssl-windows-x64/include/`
- `deps/openssl-windows-x64/lib/`

The path is pre-configured in `.cargo/config.toml`. macOS does not need this step.

For full build details, coding standards, and CI workflow see [CONTRIBUTING.md](CONTRIBUTING.md).

## Checking for updates

ModelMeter does not check for updates automatically. This is deliberate — see [Security model](#security-model) — the application never contacts the author or any release server, so it has no way to know whether a newer build exists.

To see what version you are on, open **Settings** in the app: the current version is shown in the title bar next to "ModelMeter" and again in the **About** section at the bottom of the Settings page.

To see whether a newer release is available, open the GitHub releases page in your browser:

```
https://github.com/rupprath/modelmeter/releases
```

If a newer version is listed, download the new `.exe` from the releases page and replace the one you are running. Your data lives in the OS user-data directory (see below) — replacing the binary does not affect your providers, keys, or usage history.

## Data directory

ModelMeter keeps its data outside the program file, so the binary can be moved or updated without losing anything.

| OS | Data directory |
|---|---|
| Windows | `%APPDATA%\modelmeter` |
| macOS | `~/Library/Application Support/modelmeter` |

Everything the app keeps, and where:

| Where | What |
|---|---|
| Data directory | `config.toml` (settings); `modelmeter.db` (the encrypted database) with its `modelmeter.db-wal` and `modelmeter.db-shm` files; `modelmeter.db.pre-v8.bak` (copy made before an upgrade from 1.3); `claude-code-empty` (an empty working folder that Claude Code is run in); `modelmeter-startup-error.txt` (only if the database could not be opened) |
| Windows Credential Manager or macOS Keychain (service name `modelmeter`) | The database key and your provider API keys |
| `~/.claude-accounts/<name>/` | Claude Code's configuration folder and sign-in for each additional Claude subscription (default location). Written by Claude Code, not by ModelMeter |
| `%LOCALAPPDATA%\net.omega.modelmeter\` (Windows) | The WebView2 cache of the app window |
| Registry, `HKCU\Software\Classes\AppUserModelId\net.omega.modelmeter` (Windows) | The name shown on desktop notifications |

To remove everything: quit ModelMeter from its tray menu, then delete the program, the folders and registry key above, and the `modelmeter` entries in Windows Credential Manager (on macOS, in Keychain Access). The default Claude Code sign-in belongs to Claude Code; leave it unless you want to sign out of Claude Code too.

## Local database

ModelMeter stores usage and billing data in a local SQLite database (`modelmeter.db` in the data directory above). The database is the primary source of truth for everything shown on the dashboard — balances, cost breakdowns, and spending trends are all read from it rather than fetched live on demand.

On first sync, ModelMeter backfills the previous 30 days of history from each provider. Subsequent syncs are incremental: the database records when each provider last synced successfully, and the next sync fetches only the gap from that timestamp to now. This means if the app is closed for weeks, the next sync will recover all the missing data automatically — as far back as the provider's API allows. The one exception is Claude subscriptions: Claude Code only reports current percentages; ModelMeter keeps the latest reading of each subscription, not a history.

Usage records are retained for 90 days by default, and the database is limited to 1 GB by default; both can be changed in Settings. After each sync, records older than the retention window are pruned automatically. If the database grows past the size limit, the oldest records are trimmed first. Deleting the database is safe in the sense that the app will recreate it on next launch, but historical data older than 30 days cannot be recovered from providers, and Claude subscriptions have to be added again.

### Restoring the pre-upgrade backup

When a new version of ModelMeter has to change the format of the database, it first saves a copy of it in the data directory. For the upgrade from version 1.3 or earlier the copy is called `modelmeter.db.pre-v8.bak`. If you want to go back:

1. Quit ModelMeter from its tray menu (**Quit ModelMeter**). Closing the window is not enough.
2. In the data directory (Windows: `%APPDATA%\modelmeter`, macOS: `~/Library/Application Support/modelmeter`), delete `modelmeter.db`, `modelmeter.db-wal` and `modelmeter.db-shm`. The last two may not exist. If they do, they must go: SQLite would apply newer changes in them to the restored file and damage it.
3. Copy `modelmeter.db.pre-v8.bak` to `modelmeter.db`. If there is also a `modelmeter.db.pre-v8.bak-wal`, copy it to `modelmeter.db-wal`.
4. Start the **previous** version of ModelMeter. The new version would upgrade the restored database again.

What to know about the backup:

- It holds the database only, not your API keys, which are in the system's credential store.
- It is encrypted like the database itself and can only be opened with the database key in the credential store of the same user account. The exception: if you upgrade from a version so old that its database was not encrypted yet, the backup is not encrypted either. Delete it once you no longer need it.

## First-run security warning

Releases are currently unsigned. Windows may show a SmartScreen warning; macOS may show a Gatekeeper prompt.

**Windows:** Click "More info" then "Run anyway."

**macOS:** Right-click the app bundle, choose Open, then click Open in the dialog.

## Pinning to taskbar / creating a shortcut

ModelMeter does not create shortcuts itself. To pin on Windows: right-click the running app in the taskbar and choose "Pin to taskbar." On macOS: drag the app bundle to your Dock.

## Sync interval

The default sync interval is 15 minutes. This is configurable in Settings from 1 minute to 1 day. Claude subscriptions are checked every 5 minutes instead, whatever the setting. Usage and billing endpoints are not metered — polling is free.

## Limitations

**ModelMeter is a monitoring aid, not a billing source of truth.** Before acting on any number shown in the app, be aware of the following:

- **Provider reporting delays.** Usage and cost data is fetched from each provider's own API. Providers typically delay reporting by 15–60 minutes or more, so figures in ModelMeter will always lag behind real-time consumption by at least that much. For authoritative billing information, check your provider's dashboard directly.

- **Claude readings.** They are taken only while the app is running, at most once every 5 minutes per subscription, and they depend on a usage report that Anthropic marks as experimental. A Claude Code update can change or break it.

- **Stale data when sync fails.** If ModelMeter cannot reach a provider's API the sync status indicator turns amber, and the figures shown may be hours old. Do not treat them as current until the indicator returns to green.

- **Alerts warn, they do not stop spending.** You can set monthly budgets per account and overall, and be alerted to budget levels, a projected overrun, a daily spike, Claude plan limits, ElevenLabs credits and failing syncs, with system notifications (and quiet hours) and a badge on the tray icon. Budgets are soft: ModelMeter cannot block usage. Alerts are only evaluated while the app is running, including in the tray, not after you quit it, and they are as late as the provider's data. Notifications are text only, without buttons; to snooze or dismiss an alert, open the app.

- **Always verify on your provider's dashboard.** Use ModelMeter to spot trends and get a quick overview. Use your provider's own billing page for decisions about spend limits, budget controls, or anything with financial consequences.

## Security model

### No data collected — by design

ModelMeter collects no telemetry, usage statistics, crash reports, or analytics of any kind. ModelMeter itself only contacts the APIs of the providers you configure, and never the author or any analytics service.

This is intentional: **we do not know how many people use this project, and we do not want to know.** There is no analytics SDK, no "phone home" on startup, and no ping to a release server.

To read a Claude subscription, ModelMeter runs the Claude Code program installed on your computer, which contacts Anthropic with your Claude sign-in, as it does when you use it yourself. ModelMeter starts it with Claude Code's own opt-outs set for usage metrics, error reporting and automatic updates (`DISABLE_TELEMETRY`, `DISABLE_ERROR_REPORTING`, `DISABLE_AUTOUPDATER`) and without your Claude or Anthropic environment variables, and asks for the usage report without loading your Claude Code settings, tools or MCP servers. ModelMeter never reads Claude Code's stored sign-in itself. Claude Code is Anthropic's program: what it sends is not under ModelMeter's control.

### What is sent where

| Destination | What is sent | When |
|---|---|---|
| Your AI provider (OpenAI, Anthropic) | Your admin API key for that provider, over TLS | Each sync cycle, to fetch usage/billing data |
| Anthropic, through your installed Claude Code | Nothing by ModelMeter itself: it runs Claude Code, which contacts Anthropic with your Claude sign-in | For each Claude subscription: usage readings at most every 5 minutes, and when you add it or sign in |
| api.elevenlabs.io | Your ElevenLabs API key (`sk_…`, read-only User scope), over TLS | Each sync cycle, to fetch subscription quota and daily credit usage |
| Anywhere else | Nothing by ModelMeter itself | Never |

### Key storage

API keys are never stored in plain text.

- **Windows** — keys are stored in Windows Credential Manager under the service name `modelmeter`, which encrypts them for your Windows user account. ModelMeter does not write them to any file of its own.
- **macOS** — keys are stored in the system [Keychain](https://support.apple.com/guide/security/keychain-data-protection-secb0694df1a/web) under the service name `modelmeter`, protected by your macOS user account credentials. Builds before 1.4 did not do this: they kept keys in memory only.

### Key lifecycle in memory

Keys are decrypted into memory only immediately before an outbound API call and are zeroed from memory as soon as the call completes. No key is held in a long-lived variable, cached in a background struct, or retained between sync cycles.

On application exit, any remaining in-memory key material is explicitly zeroed before the process terminates. A memory dump taken after a clean exit will not contain recoverable key material.

### Database encryption

The local usage database (`modelmeter.db`) is encrypted with [SQLCipher](https://www.zetetic.net/sqlcipher/) (AES-256). The database encryption key is a randomly generated 256-bit key stored in the same OS keystore as your API keys (Windows Credential Manager / macOS Keychain). The plaintext database file is never written to disk.

On upgrade from a build that predates database encryption, the existing plaintext database is encrypted in-place the first time the application opens it. No data is lost during this migration.

### If the OS keystore becomes unavailable

ModelMeter cannot function without access to the OS keystore because both API keys and the database encryption key are stored there. If the keystore is unavailable or the entries are missing, you will see an error message on startup or at sync time.

**Common causes and fixes:**

| Situation | Fix |
|---|---|
| Windows Credential Manager entries deleted | If only API keys are missing, replace them on the Providers screen. If the database key is gone, the existing database cannot be opened: delete `modelmeter.db`, `modelmeter.db-wal` and `modelmeter.db-shm` and add your providers again. |
| macOS Keychain locked or access denied | Unlock your Keychain in **Keychain Access → login**. If ModelMeter was denied access, open Keychain Access, find the `modelmeter` entries, and grant access. |
| Migrated to a new machine | Export your API keys from the provider dashboards and re-add them on the Providers screen on the new machine. The database does not transfer — usage history will rebuild from the next sync. |
| User profile corruption (Windows) | Restore your Windows user profile or re-enter API keys from a new profile. |

### What ModelMeter does not do

- No crash reporter or error-reporting SDK (e.g. Sentry, Bugsnag)
- No auto-update check or version-ping
- No usage or feature-event tracking
- No bundled analytics library
- No outbound connection of its own except to the provider APIs you configure (Claude Code, which ModelMeter runs for Claude subscriptions, makes its own)
- No reading of Claude Code's credentials. The account details Claude Code reports (email, organization, plan) are stored only in the encrypted local database

### Caveats

The OS keystore and the database encryption protect your data from other user accounts and from offline disk access, but they do not protect a machine where:
- there is no login password (Windows or macOS)
- full-disk encryption is not enabled (BitLocker on Windows; FileVault on macOS)
- the attacker has a live session as your user account

Standard OS hygiene applies: enable a strong account password, enable full-disk encryption, and lock your screen when away.

## Screenshots

![ModelMeter dashboard](screenshots/modelmeter-screenshot.png)

## Contact

ModelMeter is built and maintained by Rob Rupprath. For questions, feedback, or anything else about the app, reach out at rob@omega.net.

For bug reports and feature requests, opening an issue on the [GitHub repository](https://github.com/rupprath/modelmeter/issues) is the best way to get them tracked.

## License

[MIT](LICENSE)
