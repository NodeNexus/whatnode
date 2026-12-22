# WhatNode: full project audit (written to be pasted into another AI for review)

Date of snapshot: 2026-12-22. Branch `main`, 13 commits. About 6,200 lines (Rust + Slint). 30 unit tests pass, `cargo check` has no warnings.
Personal data (names, phone numbers, account identifiers) has been left out on purpose.

## 1. What it is
A native Windows desktop client for WhatsApp, written in Rust with a Slint UI (software renderer, no GPU, no web view, no Electron).
It talks to WhatsApp through the **unofficial** `whatsapp-rust` 0.8.0 library (a multi-device "linked device" client, paired by QR code).
Using an unofficial client is against WhatsApp's terms of service and can get the account restricted; this is a known and accepted risk of the project.
Goal: a tiny, fast alternative to WhatsApp Desktop (idle target about 13 MB private memory, 0 CPU).

## 2. Stack
| Area | Choice |
|---|---|
| Language / edition | Rust, edition 2024 |
| UI | Slint 1.19 (`backend-winit`, `renderer-software`) |
| Protocol | `whatsapp-rust`, `-sqlite-storage`, `-tokio-transport`, `-ureq-http-client` (all 0.8.0) |
| Runtime | tokio (features = full) on a background thread; UI thread owns all UI state |
| App database | SQLite via `rusqlite` 0.43 (bundled), WAL, FTS5 full-text search |
| Protocol session store | separate SQLite file `session.db` managed by the library |
| File dialog | `rfd` 0.18 |
| Other | `chrono`, `log`, `qrcode`, `ureq` |
| Release profile | `opt-level = "s"`, LTO, 1 codegen unit, `panic = "abort"`, stripped |

## 3. Code layout
- `src/main.rs` (about 2,800 lines): everything except persistence: the UI wiring, network event handlers, sending, media, state.
- `src/store.rs` (about 1,100 lines): the SQLite layer and its tests. UI independent.
- `ui/*.slint`: `app` (window, navigation, dialogs), `chat` (bubbles, composer), `sidebar` (chat list, menus), `info` (contact/group info, media browser), `settings`, `components`, `dialogs`, `types`, `theme`, `icons`, `placeholders`.
- `FEATURES.md`, `BUG_REPORT.md`, `UI_ARCHITECTURE.md`: earlier written status documents (they contain real contact data and are not meant to be public).
- Data directory `%APPDATA%\WhatsRust\`: `whatsrust.db` (app data), `session.db` (protocol keys), `app.log`, `media\` (downloaded files and thumbnails), `pics\` (avatars), `theme`.

## 4. Architecture
**Threads.** The Slint event loop runs on the main thread. A tokio runtime on a second thread runs the bot and all network calls. Cross-thread calls use `slint::invoke_from_event_loop`. UI state lives in `thread_local!` statics (`STATE`, `ALIASES`, `PENDING`, `FAILED`, `REPLIES`, `FORWARDS`, `GROUP_NAMES`, `DOWNLOADING`, `MEDIA_TAB`) and is only touched on the UI thread. Cross-thread globals: `CLIENT` (Mutex<Option<Arc<Client>>>), `RT` (OnceLock), a few atomics.

**Data flow (receive).** library event -> `describe_message` (text or placeholder like `[Photo]`) -> `push_message` -> `persist` (SQLite insert, dedup by WhatsApp message id) -> in-memory `State` -> `refresh()` rebuilds the Slint models.
**Data flow (send).** UI callback -> `begin_send` -> pending (shown as "Sending...") -> `send_text` on tokio -> `report_send` -> stored only after the server accepted it; otherwise stored as a durable "Not sent - Retry" entry (`outbox` table).
**Principle:** local state changes only after the server call succeeded (pin, archive, mute, star, edit, delete, favorites). Failures show a toast with the reason.

**Memory model.** Only the selected chat has its newest 100 messages loaded (`PAGE_SIZE`); other chats hold one preview line. In-memory cap per chat is 300. History sync keeps the newest 500 messages per conversation.

**Chat identity.** WhatsApp uses two address forms for one person: phone number (`...@s.whatsapp.net`) and LID (`...@lid`). The `aliases` table maps them; `canon_jid` normalises to the LID; `merge_alias_chats` folds duplicates, including flags (pin/archive/mute/favorite/unread) and media rows.

## 5. Database (`whatsrust.db`, schema version 6)
Tables: `chats` (jid, name, unread, last_ts, pinned, archived, mute_until, favorite, marked_unread), `messages` (id, chat_jid, ts, mine, sender, text, wa_id, sender_jid, starred, reply_id, reply_text, edited, deleted, forwarded), `messages_fts` (FTS5, kept in sync by triggers), `aliases`, `outbox` (failed sends), `reactions`, `media` (chat_jid, wa_id, kind, meta BLOB, thumb, path).
Unique partial index on (chat_jid, wa_id) makes inserts idempotent. Migrations are `PRAGMA user_version` steps in `store::migrate`.

## 6. Features (state)
Working and live-tested earlier (against a small set of allowed chats): text send/receive, reply, forward (text), reactions, edit and delete for everyone, delete for me, star, pin, archive, mute, mark read/unread, search (FTS), history sync, QR pairing and session persistence, avatars, light/dark theme, group name fetch, failed-send retry.
Added in the latest session and **only unit-tested, not yet exercised on a live account**:
- Media receive: photos, videos, audio, voice notes, documents, stickers keep download metadata; click to download (100 MB cap), preview thumbnail in the bubble; only a whitelist of harmless extensions is opened with the default app, other files are only revealed in Explorer.
- Media send: Document and Photo from a file dialog (upload, then send). Photos go out without a thumbnail.
- Read receipts when a chat is opened (library skips them if the account disabled read receipts).
- Info panel: mute/unmute, Block, Exit group (both with a confirm dialog), media/links/docs browser.
- Archived-row right-click menu, wrapped toasts, chat-list menu kept on screen.
Not built: voice recording, polls, contacts, stickers (sending), multi-select ("Select chats"), status/channels/communities (placeholders), calls (dialog only), reconnect indicator is untested, forwarding of media.

## 7. Tests
30 unit tests (`cargo test --bin whatsrust`): store (dedup, pagination, FTS, flags, alias merge, media, links, migrations from legacy data) and main (ordering, duplicates, pending/failed persistence, remote edit/revoke authorship, media records, extension safety, URL extraction, attachment building). The store tests share one process-wide database, so tests that merge aliases must assert on state, not counts (this caused one flaky test, already fixed).
No UI automation and no tests against a live network. Verified-live items are documented in `BUG_REPORT.md`.

## 8. Known bugs, gaps and risks (please focus here)
1. **Group send `400 bad-request`.** Reproduced live. Cause: library fan-out fetches pre-keys in phone-number form for members without a cached session, and the server rejects that for an LID-migrated account. Workaround in `send_text`: on a group `bad-request`, establish sessions through LID addresses and retry once. The retry path has not been exercised end to end (sessions are now cached). Upstream bug remains.
2. **Reconnect and offline handling** (`Disconnected`/`ConnectFailure` -> "Reconnecting..." and client handle cleared) is reasoned from library source, never tested with a real network drop.
3. **Favorites** are one account-wide list replaced as a whole. The app refuses to change them until it has seen a `FavoritesUpdate`; the send path was never run live and the id format (LID vs phone) is unverified.
4. **Initial app-state is unknown:** pin/archive/mute state from before the first run is not imported (no full snapshot import).
5. **Media code risk surface:** downloads are decrypted by the library; the app writes bytes to `media\` using sanitised names (`safe_name`, `ext_for`); sizes are capped (100 MB declared and enforced through `DownloadLimits`). Sent files are read fully into memory before upload (up to 100 MB, which breaks the low-memory goal while sending).
6. **Concurrency:** one SQLite connection behind a mutex used from both threads (history merge runs on the UI thread and can block it briefly on large syncs; unmeasured).
7. **Security / privacy:** `session.db` (Signal keys) and `whatsrust.db` (all messages) are plain files in `%APPDATA%`, unencrypted, readable by anything running as the user. `app.log` records operation outcomes and ids but not message text (please verify by reading `log_line` call sites). Opening files: `explorer.exe <path>` is used for whitelisted extensions; links are opened only if the string is exactly one http(s) URL.
8. **Protocol/ToS risk:** unofficial library; account ban risk; library API is `non_exhaustive` in places, so upgrades may break the build.
9. **Code quality:** `main.rs` is one large file with many `thread_local` globals; a stray `fn _unused` exists only to silence an import; about 25 `unwrap()/expect()` calls remain outside tests; line endings are mixed (git warns LF->CRLF).
10. **Messages received before schema v6** have no media metadata and cannot be downloaded. About 6,000 old history messages have no WhatsApp id, so they cannot be replied to, reacted to, starred, or receive read receipts.
11. UI limits: delivered/read ticks are not shown (backend does not report them); media in replies is shown as text only; forward is text only.

## 9. Planned next steps
1. Live-verify (small, allowed chats only): read receipts, document and photo send, media download, block/leave on a throwaway group.
2. Remaining features: voice notes, polls, contacts, stickers, multi-select, testable reconnect path.
3. **Memory optimisation pass (explicitly planned after features):** measure private bytes and working set at idle, with a large chat open, after media browsing; drop in-memory duplicates (`MediaRec.meta` kept per message, repeated `String` clones in `refresh()`), decode thumbnails lazily and cache them with a cap, avoid reading whole files for upload (stream), review the 14 threads, review `opt-level = "s"` vs `"3"` trade-offs.
4. Split `main.rs` into modules; replace `thread_local` globals with one state struct.

## 10. Questions to ask the reviewer
1. Review the threading and ownership design (UI thread state + tokio + one mutex-guarded SQLite connection). Any deadlock, ordering, or `Send` hazards? Is doing DB work on the UI thread acceptable here?
2. Review the "store only after the server accepted" send path and the pending/failed/outbox logic for lost or duplicated messages.
3. Review the alias (phone/LID) merge logic in `store::merge_alias_chats` and `main::canon_jid` for data-loss cases (flags, media rows, reactions, outbox, FTS rows).
4. Review media download/upload for path traversal, resource exhaustion, and unsafe file opening. Is the extension whitelist and `explorer.exe` approach safe enough?
5. Which parts of the schema or queries will not scale to hundreds of thousands of messages (indexes, FTS, `LIKE '%http%'` link query)?
6. Suggest a safe way to test reconnect, failed sends and group-session warm-up without a live account (library mocks, fake transport).
7. Where is memory likely wasted, and what should be measured first?
8. A prioritised list of what to fix before calling this "complete".

## 11. How to run
`cargo run --release` (first run shows a QR code to scan from the phone: Linked devices). `cargo test --bin whatsrust` for the unit tests. Set `WHATSRUST_LOG=debug` for verbose library logs (written to `app.log`).
