<div align="center">

<img src=".github/images/logo.svg" width="88" alt="">

# popdesk

**Free remote desktop for Windows, Mac and Linux.**<br>
See and use another PC. No account, and the connection is encrypted.

[<img src=".github/images/download.svg" width="220" alt="Download popdesk">](https://popdesk.hamimifty.workers.dev/downloads)

<picture>
<source media="(prefers-color-scheme: dark)" srcset=".github/images/overview-dark.png">
<img src=".github/images/overview-light.png" alt="Two popdesk windows. Your PC enters the ID and code of the other PC, and someone there chooses Decline, View only or Allow control.">
</picture>

</div>

## Get started

1. [Download popdesk](https://popdesk.hamimifty.workers.dev/downloads) on both PCs and open it.
2. Enter the other PC's ID and one-time code, and press **Connect**.
3. Someone at the other PC allows it.

| System | You need | |
|---|---|---|
| Windows | Windows 10 or 11, 64-bit | [Set up](https://popdesk.hamimifty.workers.dev/setup/windows) |
| Mac, early beta | macOS 12.3 or newer | [Set up](https://popdesk.hamimifty.workers.dev/setup/mac) |
| Linux, early beta | Ubuntu 22.04, Debian 12, Mint 21, Fedora 36 or newer | [Set up](https://popdesk.hamimifty.workers.dev/setup/linux) |

## What it does

- **Fast.** The two PCs connect directly. If a network blocks that, a relay passes the encrypted connection on.
- **Text and files.** Copy text from one PC to the other, or drop files on the picture to send them.
- **Your own PCs.** Set a permanent password to get in when nobody is there.
- **Usernames.** People can call you without seeing your ID.
- **Your own server.** [Make one](https://github.com/popdesk/popdesk-server) in your Cloudflare account, for free.

Not there yet: sound, several monitors, admin prompts and the lock screen.

## Safety

- Each connection needs a new code and a yes from someone at that PC, or the password you set there.
- Only the two PCs can read the connection. The server and the relay can't.
- A bar or a sign on the screen shows that someone is connected.

**Did someone contact you first and ask for your code? It's a scam.** [More about safety](https://popdesk.hamimifty.workers.dev/safety)

## Build it yourself

You need [Rust](https://rustup.rs). Mac and Linux also need `nasm`, and Linux the packages in [linux.yml](.github/workflows/linux.yml).

```sh
git clone https://github.com/popdesk/popdesk
cd popdesk
cargo run --release
```

`cargo test` runs the tests. The ignored ones need a screen or the internet.

<details>
<summary>Where to find what in the code</summary>

| Path | What it does |
|---|---|
| `src/core.rs` | Runs the app: calls, codes, settings |
| `src/net.rs` | The encrypted connection |
| `src/host.rs` | Shares this PC |
| `src/ui.rs` | The window |
| `src/on_windows/` | Screen, video, input and clipboard on Windows |
| `src/on_unix/` | The same for Mac and Linux |
| `packaging/` | Makes the `.deb`, `.tar.gz` and `.dmg` |

</details>

## Contribute

Found a bug or have an idea? Open an [issue](https://github.com/popdesk/popdesk/issues). Ask there first before you write something big, and never post a real ID, code or password.

[Report a security problem](https://github.com/popdesk/popdesk/security/advisories/new) in private.

## License

Copyright (C) 2026 [Hamim Hasan Ifty](https://github.com/hamim-ifty). [AGPL-3.0](LICENSE). If you share a changed version, you have to give people its code under the same license.

The name popdesk and its logo aren't included, so give a changed version another name. The fonts have [their own licenses](assets/fonts).
