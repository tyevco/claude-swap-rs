---
layout: home

hero:
  name: cswap
  text: One Claude Code, several accounts
  tagline: Switch accounts by hand or automatically before a rate limit hits, from the terminal or a tray app on macOS, Windows and Linux.
  image:
    src: /icon.png
    alt: cswap
  actions:
    - theme: brand
      text: Install
      link: /install/
    - theme: alt
      text: What it is
      link: /guide/what-is-it
    - theme: alt
      text: CLI reference
      link: /use/cli

features:
  - title: Switch in one command
    details: "cswap switch rotates to the next account; cswap switch 2 picks one. Logins are kept per account, so nobody signs in twice."
    link: /guide/concepts
  - title: Auto-switch
    details: "cswap auto watches the 5-hour and weekly windows and moves to the account with the most quota left before the active one runs out."
    link: /guide/auto-switch
  - title: Fallback accounts
    details: "Keep a personal or Enterprise seat for when the whole team is out of quota. It is used last and left as soon as possible."
    link: /guide/fallback-accounts
  - title: Tray app and background service
    details: "A dashboard and tray menu on every desktop, and a per-user service that runs auto-switch from login with no window open."
    link: /use/tray
---

::: warning Under construction
This is the Rust rewrite of [claude-swap](https://github.com/tyevco/claude-swap). It reads and
writes the same data as the Python version, so both can run side by side while you move.
:::

![The cswap dashboard](/screenshots/macos-overview-light.png){.only-light}
![The cswap dashboard](/screenshots/macos-overview-dark.png){.only-dark}
