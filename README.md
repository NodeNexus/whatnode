# WhatNode

A fast, tiny, **native** desktop client for WhatsApp, written in Rust with the [Slint](https://slint.dev) UI toolkit.
No Electron, no web view: it idles at roughly 15 MB of memory and uses no CPU when nothing happens.

**[Project page](https://nodenexus.github.io/whatnode/)**

[![WhatNode with a list of chats and an open conversation](https://nodenexus.github.io/whatnode/preview.png)](https://nodenexus.github.io/whatnode/)

> **Unofficial.** WhatNode is an independent open-source project. It is **not** affiliated with, endorsed by, or
> connected to WhatsApp or Meta. It talks to WhatsApp through the unofficial
> [`whatsapp-rust`](https://github.com/oxidezap/whatsapp-rust) library. Using an unofficial client is against
> WhatsApp's Terms of Service and **can get your account restricted or banned**. Use it at your own risk, and
> please do not use it for spam or automation.
> "WhatsApp" is a trademark of Meta Platforms, Inc.

## Status: alpha

It works as a daily driver for text chat, but it is young. Windows only for now (see [Roadmap](#roadmap)).
Features that talk to real people (sending files, read receipts, block/leave) are unit-tested but still need
more real-world testing, so please report anything odd.

| Area | State |
|---|---|
| Link a device with a QR code (auto-refreshing), saved session | Working |
| Text chat: send, reply, react, edit, delete, forward, star | Working |
| Chat list: pin, archive, mute, favorites, unread, search, saved contact names | Working |
| **Locked chats**, hidden until you type your own secret code into the search box | Working |
| Groups: names, member pictures beside messages, exit group | Working |
| Photos, videos, files, voice notes: receive and download; stickers load automatically | Working |
| Send a photo or a document | Needs more testing |
| Read receipts, block contact | Needs more testing |
| Infinite scroll through the stored history, media / links / docs browser | Working |
| Light and dark theme, startup animation | Working |
| Voice and video calls, Status, Channels, Communities | Not available |
| Voice-note recording, polls, contact cards, notifications, tray icon | Planned |

See [docs/FEATURES.md](docs/FEATURES.md) for the detailed feature table and [docs/PROJECT_AUDIT.md](docs/PROJECT_AUDIT.md)
for an architecture overview and known risks.

## Your data stays on your computer

- **Everyone links their own account.** On first start WhatNode shows a QR code; scan it in WhatsApp under
  *Linked devices*. There are no accounts, servers, keys or phone numbers in this repository, and the app
  contains nothing specific to any person.
- **No telemetry, no analytics, no third-party servers.** The only network traffic is to WhatsApp itself.
- Everything is stored locally in `%APPDATA%\WhatsRust\`: the chat database (`whatsrust.db`), the linked-device
  keys (`session.db`), downloaded media, and a log. Delete that folder to remove all data; unlink the device from
  your phone to end the session.
- The log masks phone numbers and long ids, so it is safer to paste into a bug report. Please still read it first.
- Locked chats are hidden behind a code you choose (stored only as a salted hash on your PC). This keeps out
  casual onlookers; it is **not** encryption of the database.

## Build and run

You need Windows 10/11 and the [Rust toolchain](https://rustup.rs) (stable, 1.85 or newer).

```sh
git clone https://github.com/NodeNexus/whatnode
cd whatnode
cargo run --release      # first start shows a QR code to scan
cargo test --bin whatsrust
```

A release build takes several minutes (it uses link-time optimisation to stay small). For quick iteration use
`cargo run` (debug). Set `WHATSRUST_LOG=debug` for verbose library logs and `WHATNODE_SCROLL=0.4` to tune
mouse-wheel speed.

## Roadmap

Contributions welcome on anything here, see [CONTRIBUTING.md](CONTRIBUTING.md) and the issues labelled
`good first issue`:

- Windows notifications, taskbar badge, tray icon
- Linux and macOS support (the code uses `%APPDATA%` and `explorer.exe` in a few places)
- Send photos with thumbnails, multiple files, drag and drop, paste an image
- Voice-note recording and playback, inline image and video viewer
- Group management (members, admins, create group)
- Delivered / read ticks, typing and online status
- Polls, contacts, location, link previews, mentions
- Jump to a search result inside a chat
- Memory and startup-time optimisation
- Translations

## Contributing

Bug reports, ideas, code, docs, translations and testing are all welcome. Start with
[CONTRIBUTING.md](CONTRIBUTING.md). Please be kind: see the [Code of Conduct](CODE_OF_CONDUCT.md).
Found a security problem? See [SECURITY.md](SECURITY.md) and do not open a public issue.

## License

WhatNode is free software under the **GNU General Public License v3.0** (see [LICENSE](LICENSE)). This also fits the
GPL option of the Slint toolkit. The bundled Google Sans Flex font is under the SIL Open Font License
(`assets/OFL.txt`).

## Acknowledgements

[`whatsapp-rust`](https://github.com/oxidezap/whatsapp-rust) for the protocol implementation, [Slint](https://slint.dev)
for the UI toolkit, and everyone who tests and contributes.
