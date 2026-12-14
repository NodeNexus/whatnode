# WhatNode – messaging feature status

Backend: `whatsapp-rust` 0.8.0 (unofficial; using it is against WhatsApp's ToS). Every feature below calls the real
protocol API. Local state (SQLite, schema v5) changes **only after the server call succeeded**; a failure shows a
red toast with the reason and changes nothing. Nothing is simulated.

"Live" tests were run in the debug build against the allowed chats only (+910000000001, Test Contact,
Test Group) and reverted afterwards. Unit tests: `cargo test --bin whatsrust` → 21 pass.

| # | Feature | Protocol call | Persisted | Synced | Status |
|---|---------|---------------|-----------|--------|--------|
| 1 | Reply | `send_message` with quoted `ContextInfo` | `messages.reply_*`, outbox | n/a | Done, live-tested |
| 2 | Reactions | `send_reaction` (empty emoji = remove) | `reactions` table | incoming reactions applied | Done, live add tested; remove unit-tested only |
| 3 | Forward | `send_message` + `is_forwarded` | `messages.forwarded`, outbox | n/a | Done (text only), live-tested |
| 4 | Edit / delete | `edit_message`, `revoke_message`, `delete_message_for_me` | `edited`, `deleted` | incoming edit/revoke/delete-for-me applied | Done, live-tested |
| 5 | Starred | `star_message` / `unstar_message` | `messages.starred` | `StarUpdate` events | Done, live-tested |
| 6 | Archive | `archive_chat` / `unarchive_chat` | `chats.archived` | `ArchiveUpdate` events | Done, live-tested |
| 7 | Pin | `pin_chat` / `unpin_chat` | `chats.pinned` | `PinUpdate` events | Done, live-tested |
| 8 | Mute | `mute_chat_until` (8 h / 1 week), `mute_chat` (always), `unmute_chat` | `chats.mute_until` | `MuteUpdate` events | Done, live-tested (8 h) |
| 9 | Favorites | `send_app_state_action(FAVORITES)` | `chats.favorite` | `FavoritesUpdate` events | **Guarded, not live-tested** (see below) |
| 10 | Unread | `mark_chat_as_read(read=false/true)` | `chats.marked_unread` | `MarkChatAsReadUpdate` events | Done, live-tested |

## UI
* Message right-click menu: quick reactions, Reply, Forward, Star/Unstar, Edit, Delete for me / for everyone.
* Chat-list right-click menu and the chat header ⋮ menu: Pin, Mute (8 h / 1 week / always), Archive, Favorite, Mark unread/read.
* Pinned chats sort first (pin icon), muted chats show a mute icon, marked-unread chats show a green dot,
  archived chats leave the main list and appear under "Archived"; the Favorites filter tab shows favorites.
* Muted/archived chats are excluded from the unread badge on the nav rail.

## Live test evidence (log lines in `%APPDATA%\WhatsRust\app.log`)
* Pin → `Pin: ok`, server echo `SET pin_v1 … pinned=true -> PinUpdate`, chat moved to top with pin icon; Unpin → ok.
* Archive → `Archive: ok` + `ArchiveUpdate`; chat appeared in Archived panel; Unarchive → ok.
* Mute 8 h → `Mute: ok` (`muted=true until=…`), mute icon shown; Unmute → ok.
* Mark unread → `Mark unread: ok` (`markChatAsRead read=false`), green dot; Mark read → ok.
* Reply, reaction, forward, edit, delete for me, delete for everyone, star/unstar: `…: ok` for each (earlier session).
* Release build: 12.9 MB private memory, 0.00 s CPU over 10 s idle.

## Added after the first audit (unit-tested; not yet exercised on a live account)
* **Media**: photos, videos, audio, voice notes, documents and stickers keep their download details (schema v6, `media` table).
  The bubble shows the inline preview; clicking **Download** fetches the file (max 100 MB) to `%APPDATA%\WhatsRust\media`
  and opens it. Only known-harmless types (images, mp4/mp3/ogg/m4a, pdf, txt) are opened; any other file is only revealed
  in Explorer. Messages received before this version have no stored details and cannot be downloaded.
* **Read receipts**: opening a chat sends read receipts for its unread incoming messages (skipped by the library if the
  account disabled read receipts).
* **Chat flags** (pin, archive, mute, favorite, unread) are merged when a phone-number chat folds into its LID chat.
* **UI**: the chat-list menu stays on screen, long toasts wrap, archived rows have a right-click Unarchive menu.

## Limitations / honest gaps
* **Favorites**: the account has one favorites list and every change replaces it entirely. WhatNode cannot read the
  phone's current list unless a `FavoritesUpdate` has arrived, so it **refuses** to change favorites until it has
  seen one (toast explains; change a favorite once on the phone, then retry). The send path is implemented but has
  not been exercised live, to avoid overwriting the real list. The id format (LID vs phone number) is unverified.
  The toast text is long and gets clipped at the default window width.
* Initial pin/archive/mute state from before this app first ran is unknown; only changes made afterwards
  (here or on the phone) arrive. No full app-state snapshot import is done.
* Pin limit of 3 is enforced locally with a toast (WhatsApp's own limit).
* Opening a chat only syncs "read" when the chat had been explicitly marked unread; ordinary unread counts are
  cleared locally and no read receipts are sent.
* Archived chats do not auto-unarchive on a new message. Archived-chat rows have no right-click menu: open the chat
  and use ⋮ → Unarchive.
* Chat flags are not merged between a person's phone-number chat and LID chat.
* Replies quote a text copy only (media shown as a placeholder); forwarding is text only; only messages received/sent
  with a stored id (about 6,000 older history messages have none) can be replied to, reacted to, starred, etc.
* Delete for everyone: own messages only. Edit: own text messages within 15 minutes.
* The chat-list context menu is clipped by short windows (items below ~y=700 unreachable); the header ⋮ menu is not.
* Recipient-side rendering of replies/reactions/edits was not observed (no access to the other devices).
