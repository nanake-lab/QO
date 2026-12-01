# QO

QO runs Codex sessions on your machine. The client that creates a task receives its approval requests and questions. The Tauri desktop app and the browser share the same interface.

## Run locally

Install Rust through rustup (this workspace pins 1.99.0), Node.js 24, pnpm 12.11.2 and the native dependencies for your platform. [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/)

1. Install the native Codex CLI **0.162.1**, the version pinned in [the harness lock](config/harness.lock.json). Put the directory containing the native `codex` or `codex.exe` on PATH, or set `codexPath` in QO's `settings.json` to the absolute executable path. From a source checkout, build the web assets and install the QO commands:

   ```sh
   pnpm install --frozen-lockfile
   pnpm build:web
   cargo install --locked --path packages/server --bins
   ```

2. Run `qo login codex` and confirm the login in your browser. Codex saves the login under QO's state directory for future sessions.
3. Start QO with `qo-server`, or run `cargo run --locked -p qo-desktop` from the checkout to start the desktop app.
4. Run `qo open` in another terminal to open the local interface in your default browser.

The desktop app starts or attaches to the service. Closing the window hides it. Use the tray to restore the window, open QO in your default browser, or enable launch at login. Starting the desktop app again focuses its existing window. Quitting the shell leaves the independent service running.

To reopen the interface, choose **在浏览器中打开** in the tray or run `qo open` again. Use `qo open --print` to print a fresh one-use link for a headless session.

The default listener is `127.0.0.1:47261`. The configuration location and the port and login-link lifetime settings are in the [architecture decision](docs/adr/0001-architecture.md).

## Development

The public schemas live in `packages/protocol/schema`. Use `pnpm generate` after a schema or harness-lock change. The generator also runs the pinned Codex CLI to export its server callback schema. Run the following checks after building the web assets:

```sh
pnpm generate:check
pnpm lint
pnpm typecheck
pnpm test
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo install --locked cargo-deny --version 0.22.1
cargo deny --locked check licenses
```

## 中文

首次使用先装固定版 Codex 0.162.1，让 QO 能从 PATH 或 `settings.json` 的 `codexPath` 找到原生可执行文件。按上面的命令构建并安装 QO，运行 `qo login codex`，在浏览器确认登录。然后启动 `qo-server` 或桌面应用，另开终端运行 `qo open`。QO 会保留自己的 Codex 登录。关闭页面后，可从托盘选择「在浏览器中打开」或再次运行 `qo open`。[产品定义](docs/PRODUCT.md) · [架构决定](docs/adr/0001-architecture.md)
