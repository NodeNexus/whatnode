# WhatNode UI architecture

Rust + Slint (software renderer). No image assets or icon fonts: icons are vector paths.

## Files (`ui/`)
| File | Contents |
|---|---|
| `theme.slint` | `Theme` global: every colour derives from `Theme.dark`; metrics (rail 64, list 360, info 340, header 64) |
| `types.slint` | `ChatItem`, `MsgItem`, `SearchItem` shared with Rust |
| `icons.slint` | `Icons.path(kind)` + `Icon` (Material-style 24x24 paths) |
| `components.slint` | Avatar, IconButton, TextField, Chip, MenuItem, PopupPanel, EmptyState, ScreenHeader, ListRow, Toggle, Logo |
| `sidebar.slint` | NavRail, ChatListPanel (search, filters, context menu), ArchivedPanel |
| `chat.slint` | ChatPane (header, search bar, date separators, bubbles, composer, emoji/attach popups) |
| `info.slint` | InfoPanel: contact/group info, media/links/docs, starred |
| `settings.slint` | SettingsList + SettingsDetail (9 sections) |
| `placeholders.slint` | Status / Channels / Communities panels |
| `dialogs.slint` | Modal, NewChatDialog, NewGroupDialog, CallDialog |
| `app.slint` | `MainWindow`: pairing screen, layout/responsive rules, navigation state |

## Backend contract (unchanged callbacks)
`search`, `select`, `send`, `new-chat`, plus new `theme-changed(bool)`.
Properties set by `refresh()` in `src/main.rs`: `chats`, `messages`, `selected-*`, `total-unread`,
`storage-info`, `version`, `offline`, `toast`, `paired`, `qr`, `status`.
`ChatItem.pinned/muted` and `MsgItem.reply/reaction/attachment` are rendered when set; Rust leaves them empty
until the backend provides them. `MsgItem.status`: 0 received, 1 sending, 2 failed, 3 sent
(no delivered/read ticks: the backend does not report them).

## Responsive rules
- width < 760: one column at a time (list or chat/detail), back button in the chat header.
- width >= 1100: contact info docks as a third column; below that it replaces the chat.

## Theme
Light/dark switch in Settings (General or Chats); stored in `%APPDATA%\WhatsRust\theme`.
