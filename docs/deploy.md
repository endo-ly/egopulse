# EgoPulse インストール・運用

EgoPulse のインストール手順と、Linux サーバー上で systemd ユーザーサービスとして常駐・運用する手順。

## 目次

1. [前提](#1-前提)
2. [インストール](#2-インストール)
3. [設定](#3-設定)
4. [systemd 常駐・運用](#4-systemd-常駐運用)
   - [4.1 サービス管理コマンド](#41-サービス管理コマンド)
   - [4.2 手動サービス登録](#42-手動サービス登録)
   - [4.3 起動・確認](#43-起動確認)
   - [4.4 再起動](#44-再起動)
   - [4.5 更新とバイナリ差し替え](#45-更新とバイナリ差し替え)
   - [4.6 Tailscale Serve（任意）](#46-tailscale-serve任意)
   - [4.7 ログ確認](#47-ログ確認)
5. [オブザーバビリティ](#5-オブザーバビリティ)
6. [リリースプロセス（メンテナー向け）](#6-リリースプロセスメンテナー向け)

---

## 1. 前提

- 対応プラットフォーム: Linux（x86_64 / arm64、systemd 搭載）、macOS（Apple Silicon）
- `curl`, `jq`
- Tailscale 公開を行う場合: Tailscale アカウント
- **Linux 推奨パッケージ（`bubblewrap`）**: `bash` / `grep` / `find` ツールの子プロセスを `bwrap` で隔離し、EgoPulse の私有データと秘密を見えなくする。システムのディレクトリ（`/usr/bin` 等）へ導入する。

```sh
sudo apt install bubblewrap   # Debian / Ubuntu
```

`bwrap` がない、または起動できない環境（ユーザー名前空間制限など）では隔離なしで実行される。状態は起動時ログと `/api/status` の `bash_sandbox` で確認できる。

---

## 2. インストール

いずれかの方法で `$HOME/.local/bin/egopulse` に配置し、`egopulse --version` で確認する。`egopulse update` もこのパスを更新対象とする。

### 2.1 ワンライナー（推奨）

OS とアーキテクチャを自動検出し、GitHub Releases から最新バイナリを配置する。

```bash
curl -fsSL https://raw.githubusercontent.com/endo-ly/egopulse/main/scripts/install.sh | bash
```

### 2.2 プリビルドバイナリ（手動）

[GitHub Releases](https://github.com/endo-ly/egopulse/releases/latest) から環境に合ったアーカイブを取得する。`<version>` はバージョン番号（例: `2026.8.23`）。改ざん検証用に `SHA256SUMS.txt` が添付されている。

```bash
mkdir -p "$HOME/.local/bin"
curl -fsSL -o egopulse.tar.gz "https://github.com/endo-ly/egopulse/releases/latest/download/egopulse-<version>-x86_64-unknown-linux-gnu.tar.gz"
tar -xzf egopulse.tar.gz
install -m 0755 egopulse "$HOME/.local/bin/egopulse"
```

### 2.3 ソースビルド

[rustup](https://rustup.rs/)（`rust-toolchain.toml` の Rust `1.95.0` を使用）と、WebUI 埋め込み用の Node.js（LTS）が必要。

```bash
# Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
source "$HOME/.cargo/env"

# Node.js
curl -o- https://raw.githubusercontent.com/nvm-sh/nvm/v0.40.3/install.sh | bash
source ~/.nvm/nvm.sh
nvm install --lts

# ビルドと配置
git clone https://github.com/endo-ly/egopulse.git
cd egopulse
cargo build --release
mkdir -p "$HOME/.local/bin"
install -m 0755 target/release/egopulse "$HOME/.local/bin/egopulse"
```

---

## 3. 設定

対話的に初期設定する場合は `egopulse setup` を実行する。手動配置する場合の設定ファイルは `$HOME/.egopulse/egopulse.config.yaml` に置く（`runtime/` や `workspace/` などのサブディレクトリは Runtime が自動作成する）。

```bash
mkdir -p "$HOME/.egopulse"
openssl rand -base64 32   # auth_token 用
nano "$HOME/.egopulse/egopulse.config.yaml"
```

最小構成例（全体サンプルは [`egopulse.config.example.yaml`](../egopulse.config.example.yaml)）:

```yaml
default_provider: openai
default_model: gpt-4o-mini

providers:
  openai:
    base_url: https://api.openai.com/v1
    api_key: sk-...
    default_model: gpt-4o-mini

channels:
  web:
    enabled: true
    host: "127.0.0.1"
    port: 10961
    auth_token: "openssl rand -base64 32 の出力"
    allowed_origins:
      - "http://127.0.0.1:10961"
```

---

## 4. systemd 常駐・運用

### 4.1 サービス管理コマンド

| コマンド | 用途 |
|---|---|
| `egopulse run` | systemd を使わず前景で起動 |
| `egopulse gateway install` | unit 生成・配置・有効化・起動（既存時は更新して再起動） |
| `egopulse gateway start` | サービス起動 |
| `egopulse gateway stop` | サービス停止 |
| `egopulse gateway restart` | サービス再起動（`systemctl --user restart` を実行） |
| `egopulse gateway status` | 稼働状態・メトリクス・エラー概要を表示 |
| `egopulse gateway uninstall` | サービス削除 |

unit は Config パスを持たず、常に `~/.egopulse/egopulse.config.yaml` を読む。

### 4.2 手動サービス登録

`~/.config/systemd/user/egopulse.service`（`ExecStart` はシェル展開されないため絶対パスまたは `%h` を使う）:

```ini
[Unit]
Description=EgoPulse Agent Runtime
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=%h/.local/bin/egopulse run
Restart=always
RestartSec=10
TimeoutStopSec=60
Environment=HOME=%h

# Security hardening
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=%h/.egopulse
ProtectHome=false

[Install]
WantedBy=default.target
```

> ソースビルド時も `$HOME/.local/bin/egopulse` へ配置する。`~/.cargo/bin` への `cargo install` は配布版と競合しやすいため使わない。
>
> `TimeoutStopSec` は実行中 Turn の完了と子プロセスの回収に必要な時間を含む。登録済みの unit に反映するには `egopulse gateway install` を再実行する。

### 4.3 起動・確認

```bash
systemctl --user daemon-reload
systemctl --user enable egopulse
systemctl --user start egopulse
systemctl --user status egopulse
```

### 4.4 再起動

```bash
egopulse gateway restart
```

### 4.5 更新とバイナリ差し替え

最新リリースへ更新して自動再起動する:

```bash
egopulse update
```

`gateway install` は実行したバイナリのパスを `ExecStart` に埋め込むため、`cargo run` から実行するとデバッグバイナリが登録される点に注意する。

| 配置方法 | バイナリパス | 備考 |
|---|---|---|
| ワンライナー / `egopulse update` | `~/.local/bin/egopulse` | 自動更新の対象 |
| `cargo build --release` | `{project}/target/release/egopulse` | 手動コピーまで反映されない |
| `cargo run` で `gateway install` | `{project}/target/debug/egopulse` | デバッグバイナリが登録される |

ローカルのリリースビルドで手動差し替えする場合:

```bash
cargo build --release -p egopulse
systemctl --user stop egopulse
install -m 0755 target/release/egopulse "$HOME/.local/bin/egopulse"
systemctl --user start egopulse
```

### 4.6 Tailscale Serve（任意）

WebUI を Tailnet 内に HTTPS 公開する（接続 URL: `https://<hostname>.<tailnet>.ts.net/`）。

```bash
sudo tailscale serve --bg http://127.0.0.1:10961
sudo tailscale serve status
```

### 4.7 ログ確認

```bash
journalctl --user -u egopulse.service -n 100 --no-pager   # 最新 100 行
journalctl --user -u egopulse.service -f                  # リアルタイム
journalctl --user -u egopulse.service -p err --no-pager   # エラーのみ
```

---

## 5. オブザーバビリティ

### 構造化ログ

`Environment=EGOPULSE_LOG_FORMAT=json` を systemd unit に設定すると JSON 形式で出力される（既定は pretty-print）。各ターンには `trace_id` が付与される。

```bash
journalctl --user -u egopulse --no-pager | grep "trace_id=abc123"
journalctl --user -u egopulse --no-pager -o json | jq 'select(.trace_id == "abc123")'
```

### ヘルスチェックと診断 API

- `GET /health`（認証不要）: 正常時は `200`（`{"ok": true}`）、DB 不良・停止中・critical task failure・稼働チャネルなしは `503`（`{"ok": false}`）。systemd や外部監視に使う。
- `GET /api/status` / `GET /telemetry`（`channels.web.auth_token` の Bearer 認証必須）: PID、チャネル・MCP 状態、直近エラー、ターン履歴を返す。

```bash
curl -sS -w '\n%{http_code}\n' http://127.0.0.1:10961/health

curl -sS -H "Authorization: Bearer <channels.web.auth_token>" \
  http://127.0.0.1:10961/api/status | jq .

curl -sS -H "Authorization: Bearer <channels.web.auth_token>" \
  http://127.0.0.1:10961/telemetry | jq .
```

---

## 6. リリースプロセス（メンテナー向け）

リポジトリのリリース手順（セルフホスト利用者は不要）。リリースは `Cargo.toml` の `version` 変更で駆動される。

1. `Cargo.toml` の `[workspace.package]` version を更新し、`cargo metadata --offline` で `Cargo.lock` を同期してから `main` へマージすると CI が実行される。`Cargo.lock` にはワークスペースの各パッケージ（root と `crates/*`）の version が個別に記録されるため、手動で文字列を書き換えるとエントリを取りこぼし、CI の `--locked` が失敗する。lock の同期は Cargo に行わせる。
2. CI 成功をトリガーに release workflow が起動し、タグ `v{version}` を最新 Release と比較する。
3. 未公開のバージョンであれば Web アセットと各ターゲットのリリースバイナリをビルドし、`SHA256SUMS.txt` とともに GitHub Release を作成する。同一バージョンなら何もしない。

- **タグ規則**: CalVer `v{MAJOR.MINOR.PATCH}`（例: `v2026.8.1`）。同日再リリースは patch を上げる。一度公開したタグは再発行しない。
- **手動再実行**: release workflow 単体の `workflow_dispatch` はなく、`main` の該当 commit で CI を再実行する。
- **直列・冪等**: release workflow は同時 1 run に制限される。publish job のみの失敗は Actions の re-run で修復できる（既存 Release のアセットは上書き）。ビルド失敗時は修正 commit をマージし version を上げて再リリースする。
- **対象ターゲット**: `linux-x86_64`（`x86_64-unknown-linux-gnu`）、`linux-arm64`（`aarch64-unknown-linux-gnu`）、`macos-arm64`（`aarch64-apple-darwin`）。成果物は `egopulse-{version}-{asset_triple}.tar.gz`。
