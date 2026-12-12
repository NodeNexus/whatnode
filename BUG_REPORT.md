# Bug report

Status legend: **FIXED+VERIFIED** (tested in the running app), **FIXED (unit-tested)**,
**OPEN**, **UNTESTED** (could not be exercised safely or at all).

Baseline: release build, idle, ~13 MB private memory, 0 s CPU over 10 s.

Measured after all fixes (release, 66 chats / 6097 messages loaded): **13.6 MB private**,
34.1 MB working set, 14 threads, **0 s CPU over 10 s idle**, window visible 0.88 s after launch.
Result: no regression against the baseline. `cargo test`: 8 passed, 0 failed; `cargo check`: no warnings.

## Fixed

### B1 - Unsent messages vanish when the chat list reloads
- **Symptom:** a message showing "sending..." or "NOT SENT" disappeared when a history sync
  or chat merge happened.
- **Root cause:** pending/failed messages exist only in memory (by design: they are not
  stored as delivered). `reload_all()` rebuilds the selected chat from the database, which
  does not contain them.
- **Files:** `src/main.rs` (`PENDING`/`FAILED` now keep the text; `reload_all` re-adds them).
- **Test:** `tests::reload_keeps_pending_and_failed_messages`.
- **Status:** FIXED (unit-tested). Not exercised against a live failing send in the UI.
  The test was written together with the fix; it was not run against the unfixed code.

### B2 - Failed sends were stored as delivered
- **Symptom:** the "HELLO" messages from failed group sends appeared as sent and persisted.
- **Root cause:** the message was stored before the server answered.
- **Fix:** shown as "sending..." immediately, stored only on success, labelled "NOT SENT" on failure.
- **Files:** `src/main.rs` (`on_send`, `report_send`).
- **Status:** FIXED (unit-tested). Rows already stored from earlier failed tests were left
  in place: they cannot be told apart from real sent messages.

### B3 - Same person shown as two chats (phone-number chat + LID chat)
- **Symptom:** `+910000000002` and `Test Contact` were separate chats.
- **Root cause:** WhatsApp addresses one person two ways; chats were keyed by raw JID.
- **Fix:** alias table (`aliases`), seeded from the protocol library's own `lid_pn_mapping`
  table (read-only, schema-guarded), from history-sync mappings and from message envelopes;
  duplicate chats are merged (messages, unread, best name) at startup and when pairs are learned.
- **Files:** `src/store.rs` (`import_session_aliases`, `merge_alias_chats`, schema v2),
  `src/main.rs` (`canon_jid`, `learn_aliases`, `sync_aliases_from_session`).
- **Tests:** `store::tests::session_table_seeds_aliases_and_merges_duplicate_chat`,
  `store::tests::alias_merge_folds_pn_chat_into_lid_chat`,
  `store::tests::import_tolerates_missing_file_or_table`, `tests::canon_jid_maps_phone_chat_to_lid_chat`.
- **Live verification (2026-12-12, release build, real account):** log shows
  `seeded 902 phone/LID aliases` and `merged 14 duplicate phone/LID chats at startup`; chats went
  67 -> 66 (14 merges, other differences are group/other rows); the Contact A/0000000002 query returns
  a single chat (`100000000000001@lid`, "Test Contact"); screenshot shows one entry.
  DB: user_version 2, 6097 messages, 902 aliases. Status: **FIXED+VERIFIED**.
- **Caveat:** reading `lid_pn_mapping` depends on the pinned `whatsapp-rust-sqlite-storage 0.8.0`
  internals. If the table or columns change, import returns 0 instead of failing.

### B4 - Toast timer race and thread-per-toast
- **Root cause:** each toast spawned an OS thread that cleared the banner after 8 s, so an
  older toast could clear a newer one early.
- **Fix:** UI-loop timer with a generation counter; no threads.
- **Files:** `src/main.rs` (`show_toast`). **Status:** FIXED (not unit-testable; reasoned).

### B5 - No connection state
- **Symptom:** after a disconnect the UI still looked connected and a send hung/failed opaquely.
- **Root cause:** `Disconnected`/`ConnectFailure` events were not handled.
- **Fix:** "Reconnecting..." indicator; the client handle is cleared while offline so sends
  fail immediately and visibly. The library reconnects by itself (verified in its source:
  `Client::run` supervises and only returns on shutdown/logout).
- **Files:** `ui/app.slint`, `src/main.rs`. **Status:** UNTESTED (no safe way to drop the
  user's network connection from here).

### B6 - Stale search result click
- **Root cause:** a search hit could still carry a phone-number id that had been merged into a LID chat.
- **Fix:** `select_chat` canonicalises the id first. **Status:** FIXED (reasoned; covered by `canon_jid` test).

### B7 - Unused code / warnings
- Removed unused `store::message_count`. `cargo check` is warning-free.

## Open

_(O1 is closed - see "Messaging audit" below.)_

## Untested areas
- Logout and session cleanup (would unlink the user's phone).
- Network loss/restoration (see B5).
- Receiving and sending after the latest changes (to be re-run live).
- (Resolved by M2: dedup is now by message id, with a 2 s adoption rule for id-less rows.)
- Long-running memory growth (no soak test yet).

## UI recreation phase (2026-12-12)
- O1 update: during UI testing the user sent messages to "Test Group 2" (a group) and several showed
  as sent (single tick) while four earlier ones showed "Not sent". This supports the hypothesis that group sends
  fail only until sessions with members exist. Still not root-caused; not proven.
- Found and fixed while testing the new UI: dialog content rendered outside its card; bubbles stretched to the
  row height once date separators were added; one emoji glyph missing; placeholder text centred.
- Not verified: narrow (<760 px) navigation (one click test was inconclusive), Esc handling in the composer,
  Enter-to-send from the new composer (earlier messages in the log were sent by the user in the running app),
  in-chat search bar, right-click menu dismissal when clicking outside the list.
- Measured after the UI change (release): 13.0 MB private, 34.6 MB working set, 14 threads, 0 s idle CPU, window in 0.94 s.

## UI regression pass (2026-12-12) - verified in the release build
Method: real mouse/keyboard input against the running release exe, screenshots and pixel checks.
Messages were sent only to the allowed chat (+910000000001); no other chat or group received anything.

### Found and fixed
| # | Bug | Fix | Verified |
|---|---|---|---|
| U1 | Right-click chat menu stayed open when clicking the conversation or nav rail | click-away layers in `app.slint`, menu state exposed by `ChatListPanel` | live: menu open, click outside, menu gone |
| U2 | Narrow mode: contact info stayed on top of the chat list after pressing the Chats nav item | info panel now requires the right column to be visible | live at 600 px |
| U3 | Text typed into search / number fields sat at the top of the field | TextInput height = preferred height | live screenshot |
| U4 | Chat-list preview showed multi-line messages on two lines and overflowed the row | `preview_of()` collapses whitespace and caps length; unit-tested | live |
| U5 | Preview lost the "You:" prefix for unselected chats after restart | `load_chats` now returns `last_mine`; asserted in `insert_dedup_paginate_and_search` | live after restart ("You: hello" on several chats) |
| U6 | At 1000-1100 px the docked info panel squeezed the conversation to ~340 px | docking breakpoint raised to 1100 px (overlay below) | live at 1030 px (overlay) and 1150 px (docked) |
| U7 | "No messages found" drawn at the bottom edge of the list | placed at the top of the empty area | code change only; not re-screenshotted |

### Verified working
- Esc in the composer closes the emoji popup (checked by pixel: popup open -> Esc -> closed, focus in the input).
- Composer: Shift+Enter inserts a newline and grows the box; Enter sends and clears; send icon replaces the mic when text is present; message shows a single tick, chat moves to the top, list scrolls to the bottom.
- In-chat search bar: typing "momos" lists matches from all chats in the sidebar (the bar says "all chats"); clicking a result opens that conversation.
- Conversation switching (list, search result, New chat dialog); date separators; sender names in groups.
- Narrow navigation at 600 px: list -> chat with back button -> info -> Chats nav returns to the list.
- Breakpoints: 750 (one column), 775/990 (two columns, info replaces chat), 1030 (info overlay), 1150 (three columns).
- Theme: light chosen in Settings, restart, app opened in light (pixel check); dark restored afterwards.
- New chat dialog: fits in a 600 px window, scrolls with the mouse wheel; chat list scrolls with the wheel.
- Settings: General, Account, Privacy, Chats, Notifications, Storage (real sizes), Shortcuts, Help, Profile all open; Status, Channels, Communities, Archived, Starred, Media pages open.
- Chat-list filters: All / Unread / Groups / Favorites (empty state) switch; New group and call dialogs open and close.

### Not verified
- Sending to the two other allowed chats (0000000002 and Test Group): not done, to avoid extra messages.
- Offline/reconnect indicator, logout, long-running soak.
- Wheel/scroll inside the Settings detail pane (content is short).
- U7 visual result.

### Measured (final release build)
12.7 MB private, 35.1 MB working set, 14 threads, window visible in 0.86 s, idle CPU 0.016 s over 10 s.
`cargo test`: 9 passed, 0 failed.

### Test-harness caveats
Earlier in this pass two of my scripted clicks landed on the user's browser window (a right-click and a left
click on a HackerRank page) because the app was not yet in the foreground. The script now aborts unless the app
window is foreground. Nothing was typed into the browser.

## Messaging audit (2026-12-12)

Scope: group 400s, duplicates, missing messages, timestamps, ordering, pending/failed persistence,
reconnection, history sync, session persistence, chat switching during sync. Root causes were
investigated before code was changed. Tests: 16 unit tests pass (`cargo test --bin whatsrust`; 7 new).
Live sends were made only to the allowed chats (Test Group, +910000000001).

### M1 - Group send fails with `400 bad-request` (was O1) - root cause found, workaround fixed
- **Reproduced live 4 times** in Test Group (LID-addressed group, 3 members).
  Sequence in the debug log: group query OK, usync for the one member with no cached devices
  (Contact A), one `xmlns=encrypt` pre-key IQ, `<iq type=error><error code=400 text=bad-request>`.
- **Probe (live, a diagnostic that has since been removed):** pre-key fetch for each member in LID form
  (`...@lid`) -> OK (bundle returned) for all 3. The same fetch in phone-number form
  (`...@s.whatsapp.net`) -> 400 for all 3. So the server rejects PN-addressed pre-key fetches for
  this LID-migrated account; the library's group fan-out takes that path for a member it has no
  session with. Members with cached sessions are unaffected (other groups always worked).
- **Not proven:** which exact JID the library builds (its `fetch_pre_keys` is `pub(crate)`); the
  conclusion rests on the LID-ok / PN-400 probe plus the cold-session correlation.
- **Evidence for the workaround:** right after the failed send, establishing sessions through
  LID device addresses (`signal().get_user_devices` + `assert_sessions`; Contact A = device `:88`)
  succeeded for every member, and the *next* send to the same group succeeded (✓, "TEST2").
- **Fix:** `send_text` in `src/main.rs`: on a group `bad-request`, establish member sessions via LID
  addresses and retry **once**. Real failures are still reported as "Not sent"; nothing is shown as
  delivered unless the server accepted the message (the server-assigned id is logged).
- **Verification gap:** the sessions are now persisted in `session.db`, so the cold state could not be
  reproduced again; the retry path itself has **not** been exercised end-to-end. A later send after
  restart (TEST3, id `3EB0B9C2...`) succeeded first try. The library bug is upstream and remains.

### M2 - Duplicates / lost identical messages (no message id)
- **Cause:** dedup key was (chat, ts, mine, text): no id and no sender. Two members posting the same
  text in the same second collapsed into one; a replay with a drifting timestamp duplicated.
  Existing data showed no actual loss (6144 messages checked: no ts<=0, no future/ms timestamps,
  FTS row count = message count, last_ts matches), so this was a design flaw proven by tests.
- **Fix:** schema v3 adds `messages.wa_id` + unique partial index (chat, wa_id). Ids come from the live
  envelope, history sync keys and `SendResult`. An id-less legacy row is adopted (not duplicated)
  by a replay with the same text and side within 2 s. Alias merging no longer violates the index.
- `push_message` now stores first and skips display/unread when the row already existed
  (previously a duplicate still bumped the unread counter).
- **Verified:** tests `dedup_is_by_message_id`, `id_less_row_is_adopted_not_duplicated`,
  `duplicate_live_message_is_ignored`. Live: v2 -> v3 migration of the real database (backed up as
  `whatsrust.db.bak-v2`) ran cleanly; new sends are stored with ids.

### M3 - Ordering
- In-memory insert appended in arrival order while the database orders by `ts, id`, so a chat could
  reorder after a reload. `apply` now inserts by timestamp (stable for equal ts).
- History sync pushed messages newest-first, reversing same-second messages, and kept only 50 per chat.
  It now sorts oldest-first and keeps the newest 500. Verified by test `late_message_is_inserted_in_timestamp_order`;
  not verified against a real multi-thousand-message sync.

### M4 - Pending / failed messages
- Failed sends lived only in memory (confirmed live: a failed "test" vanished after restart) and
  two sends in one second shared the (chat, ts) key. Now: failed sends persist in an `outbox` table and
  reload at start; local timestamps are made unique per chat; the bubble shows **Not sent · Retry**
  (click re-sends and removes the failed copy); the chat-list preview says "Not sent: ..." /
  "Sending: ..." instead of "You: ...". 60 s send timeout reports "delivery unconfirmed" as a failure.
- Verified by unit tests (`failed_sends_persist_until_removed`, `unsent_messages_are_never_previewed_as_delivered`).
  The Retry click and a persisted failed bubble were **not** exercised live (no failure could be produced after M1).

### M5 - Missing messages (non-text)
- Photos, videos, audio, documents, stickers, contacts, locations and polls were dropped silently by both
  the live handler and history sync. They are now stored as text placeholders (`[Photo] caption`,
  `[Voice message]`, `[Document] name`, ...). Protocol traffic (reactions, revokes) is still ignored.
  Media is not downloaded or shown. Test: `media_without_text_is_described_not_dropped`.

### M6 - Timestamps
- Stored timestamps audited as sane (above). `hhmm(0)` printed a bogus 1970 time; now empty.
  Displayed times use the local zone.

### M7 - Reconnection, session persistence, chat switching
- Reconnection: library source shows `Event::Connected` is dispatched on each successful connect
  (`client/lifecycle.rs`), so `on_connected` restores the client and clears the offline flag.
  **A live network drop was not tested** (it would disturb the user's connection).
- Session persistence: the app has been relaunched many times in this session (debug and release)
  without a new QR; pairing/auth code was not touched.
- Chat switching during sync: history merge runs on the UI thread and `reload_all` keeps the
  selected chat and its page, re-adding pending/failed messages; the selected jid is re-canonicalised
  after alias merges. Verified by reasoning and unit tests only; a large merge can briefly block the UI
  (not measured).
