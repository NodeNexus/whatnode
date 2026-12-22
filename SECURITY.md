# Security policy

WhatNode handles private messages, so security reports matter.

## Reporting a vulnerability

Please **do not open a public issue**. Use GitHub's private vulnerability reporting (the *Security* tab, then
*Report a vulnerability*) and include steps to reproduce. We aim to answer within a few days.

## Scope notes

- WhatNode is an unofficial client. Protocol-level issues usually belong to
  [`whatsapp-rust`](https://github.com/oxidezap/whatsapp-rust); we will help route them.
- The chat database and linked-device keys in `%APPDATA%\WhatsRust\` are **not encrypted** and are readable by
  anything running as your Windows user. Protect your PC accordingly.
- The locked-chats code only hides chats in the interface; it does not encrypt data.
- Never post real session files, QR codes or chat content anywhere public.
