# popdesk

Remote desktop for Windows, Mac and Linux. Screen, mouse and keyboard go straight between two PCs, encrypted. No account.

[Download](https://popdesk.hamimifty.workers.dev/downloads) · [Set up](https://popdesk.hamimifty.workers.dev/setup) · [Your own server](https://github.com/popdesk/popdesk-server)

Mac and Linux are in early beta.

## Build

You need [Rust](https://rustup.rs). Mac and Linux also need `nasm`, and Linux the packages listed in [linux.yml](.github/workflows/linux.yml).

```sh
cargo run --release
cargo test
```

Ignored tests need a screen or the internet.

## Code

| Path | What it does |
|---|---|
| `src/core.rs` | Runs the app: calls, codes, settings |
| `src/net.rs` | The encrypted connection |
| `src/host.rs` | Shares this PC |
| `src/ui.rs` | The window |
| `src/on_windows/` | Screen, video, input and clipboard on Windows |
| `src/on_unix/` | The same for Mac and Linux |
| `packaging/` | Makes the `.deb`, `.tar.gz` and `.dmg` |

## Contribute

Open an [issue](https://github.com/popdesk/popdesk/issues) for a bug or an idea. Ask there first before you write something big. Never post a real ID, code or password.

Security problems: **Security** tab, **Report a vulnerability**. Only the maintainers see it.

## License

Copyright (C) 2026 [Hamim Hasan Ifty](https://github.com/hamim-ifty). [AGPL-3.0](LICENSE). The name popdesk and its logo aren't included. The fonts have [their own licenses](assets/fonts).
