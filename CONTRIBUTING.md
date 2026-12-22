# Contributing to WhatNode

Thanks for helping! This is a small, friendly project and every kind of help counts: bug reports, testing,
documentation, translations, UI polish and code.

## Ground rules

1. **Never include real personal data.** No phone numbers, contact or group names, message text, QR codes,
   screenshots of real chats, `session.db`, `whatsrust.db`, or `lockcode` in issues, pull requests, tests or
   docs. Use obviously fake values such as `919900000001@s.whatsapp.net`. The `.gitignore` blocks the usual files.
2. **Test with your own account, in chats you control.** Never use WhatNode to message people who did not agree to
   it, never automate or bulk-send. Remember the account-ban risk described in the README.
3. **No telemetry or third-party servers.** The app talks to WhatsApp and nothing else.
4. Be respectful, see the [Code of Conduct](CODE_OF_CONDUCT.md).

## Getting started

```sh
cargo test --bin whatsrust     # about 40 unit tests, no network needed
cargo run                      # debug build; scan the QR with your phone
```

Code map (details in [docs/PROJECT_AUDIT.md](docs/PROJECT_AUDIT.md) and [docs/UI_ARCHITECTURE.md](docs/UI_ARCHITECTURE.md)):

- `src/store.rs`: the SQLite layer (UI independent, well covered by tests).
- `src/main.rs`: network events, sending, state, glue to the UI.
- `ui/*.slint`: the interface.

Design principles worth keeping:

- **State changes only after the server accepted the action.** A failure shows the reason and changes nothing.
- **Small and fast.** Idle memory and CPU matter; avoid keeping big things in memory or refreshing needlessly.
- **Update list models in place** (see `put_rows`) so scroll positions are never reset.

## Pull requests

1. Open an issue first for anything big, so we can agree on the approach.
2. Keep a PR focused on one thing, with tests where it makes sense (store logic and helpers are easy to test).
3. `cargo test --bin whatsrust` must pass and `cargo check` must be warning-free.
4. Describe what you changed and how you tried it. Screenshots of the UI are welcome if they show only fake or
   redacted data.
5. By contributing you agree your work is released under the project's GPL-3.0 license.

## Good first issues

Look for the `good first issue` label. Easy starting points: translations, README and docs fixes, UI details
(spacing, icons, keyboard shortcuts), more unit tests, and porting the few Windows-only calls (`%APPDATA%`,
`explorer.exe`) to Linux and macOS.

## Reporting bugs

Use the bug template. The log file (`%APPDATA%\WhatsRust\app.log`) masks phone numbers, but read it before
sharing and remove anything private.
