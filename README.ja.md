# EgoPulse

[English](./README.md) | **日本語**

**記憶し、気づき、並んで立つ、セルフホスト型パーソナル AI エージェント。**

EgoPulse は、OpenClaw / Hermes Agent / Muse / Dots と同じ常駐型パーソナル AI エージェントの領域で、**自分のマシン・自分のデータ・好みの LLM** による長期運用を目指して設計された OSS です。Rust（Tokio）と SQLite で書かれた単一バイナリとして動作し、複数のエージェントを独立した記憶・人格・ツール権限のまま並立させ、Web UI / Discord / Telegram / TUI / CLI / Voice から統一的に扱えます。

---

## 特長

### Agent-First なマルチエージェント基盤
セッション・長期記憶・人格（`SOUL.md` / `AGENTS.md`）・ツール公開範囲・音声・自律動作はすべて `agent_id` に紐づきます。単一のプロセス上で複数のエージェントが独立した記憶を保ったまま動作し、Discord / Telegram の Multi-Agent Room や `agent_send` ツールを通じて互いに委譲・協働できます。

### Sleep Batch による長期記憶とオンデマンド想起
会話履歴を定期的に構造化イベント（`episode_events`）へ符号化し、2 層の長期記憶ファイルへ蒸留・原子的に公開します。
- **Episodic Memory（`episodic.md`）**: 当週のイベントと週次・月次のロールアップ要約
- **Semantic Memory（`semantic.md`）**: 時間を超えて有効な知識・原則の抽出

プロンプトに載らない過去の記憶や会話の前後文脈は、`memory_recall` ツールでエージェント自身が検索・展開できます。

### PULSE（時間条件による注意の活性化）
「何時に何を実行するか」ではなく、「何時に何へ注意を向けるか（Temporal Intention）」をエージェントごとの `PULSE.yaml` で管理します。
- Gate（時刻・重複排除・対話中ディファー）を通過したときだけ短く活性化
- 伝えるべきことがなければ `PULSE_OK` で静かに終了し、必要なときだけ普段の会話場所（Home Surface）へ通知
- 通常の system prompt をそのまま共有するため、prompt cache を崩さずに動作

### マルチチャネル & 単一バイナリ
Web UI を含むすべての機能が単一の実行バイナリに収まります。

| インターフェース | 概要 |
|---|---|
| **Web UI** | バイナリ埋め込みの React UI。チャット、他チャネルの観測、人格・記憶・設定の編集、メトリクス確認、Web Push 通知 |
| **Discord / Telegram** | Bot ごとのマルチエージェント対応、Multi-Agent Room、編集式のツール進捗表示、ファイル添付 |
| **TUI** | Unix ドメインソケット経由で稼働中プロセスに接続する Inline viewport TUI（端末のスクロールバックを保持） |
| **CLI (`-p`)** | 標準入出力による非対話実行。パイプやスクリプト連携向け |
| **Voice / Webhook** | 外部音声クライアント向け同期 HTTP API（`/api/voice/turn`）と外部イベント起点の Webhook Trigger |

### Built-in ツール、スキル、MCP 連携
ファイル操作（画像読み取り含む）、`bash`、`rg`/`fd` 検索、URL 取得（`web_fetch`）、ファイル添付、音声合成（`speak`）、`memory_recall`、`pulse`、`agent_send` など 14 種の Built-in ツールを標準搭載。
さらにスキルカタログ（`activate_skill`）と MCP サーバー（`stdio` / `streamable_http`、自動再接続・エージェント別公開制御対応）を組み合わせられます。

### 運用を前提とした堅牢性と多層セキュリティ
- **Durable Turn & 障害復旧**: ターン受付・ツール実行台帳・Context Compaction を SQLite（WAL）で永続化。クラッシュや失敗時は安全に停止し、回復を予約・再開
- **多層セキュリティガード**:
  - コマンド・パス検閲と、ポリシー違反 3 回での自動停止
  - 値・プレフィックス・文脈の 3 層出力リダクション（MCP 含む全ツール出力と記憶バッチに適用）
  - Linux 環境では `bubblewrap`（`bwrap`）による `bash` / `grep` / `find` 子プロセスの OS レベル隔離
  - YAML から秘密値を分離する `SecretRef`（`.env` / `exec` 参照）
  - 会話 DB とアーカイブを物理分離し、Sleep / Pulse の対象外にする **Secret Mode**（`secret: true`）
- **オブザーバビリティ**: ターンごとの `trace_id` 構造化ログ、`/health`・`/api/status`・`/telemetry` エンドポイント

---

## アーキテクチャ概要

```text
┌──────────────────────────────┐
│ TUI / CLI                    │
│   Local API Client           │
└──────────────┬───────────────┘
               │ Unix Domain Socket
               ▼
┌──────────────────────────────────────────────────────────┐
│ EgoPulse (Single Binary)                                 │
│   Web UI / Discord / Telegram / Voice / Webhook          │
│                    │                                     │
│         Turn Intake & Scheduler                          │
│                    │                                     │
│               Agent Loop  ◄──►  Sleep Batch / PULSE      │
└────────────────────┼─────────────────────────────────────┘
           ┌─────────┴─────────┐
     ┌─────▼─────┐       ┌─────▼─────┐
     │  Storage  │       │ LLM / MCP │
     │ (SQLite)  │       │  & Tools  │
     └───────────┘       └───────────┘
```

詳細は [architecture.md](./docs/architecture.md) を参照してください。

---

## クイックスタート

対応環境: Linux（x86_64 / arm64、systemd 搭載）、macOS（Apple Silicon）

### 1. インストール

```bash
curl -fsSL https://raw.githubusercontent.com/endo-ly/egopulse/main/scripts/install.sh | bash
```

> **Linux での推奨**: `bash` / `grep` / `find` ツールの子プロセス隔離を有効にするため、`bubblewrap` の導入を推奨します（例: `sudo apt install bubblewrap`）。未導入でも動作しますが隔離は無効になります。

ソースビルドやプリビルドバイナリの手動配置は [deploy.md](./docs/deploy.md) を参照してください。

### 2. 初期設定と起動

```bash
egopulse setup             # 対話型ウィザードで設定を生成
egopulse gateway install   # systemd ユーザーサービスを登録して起動
```

起動後、ブラウザで `http://127.0.0.1:10961` を開くと Web UI にアクセスできます。

---

## 基本的な使い方

| 用途 | コマンド | 説明 |
|---|---|---|
| サービス管理 | `egopulse gateway install` / `start` / `stop` / `restart` / `status` | systemd ユーザーサービスとして Web / Discord / Telegram を管理 |
| TUI | `egopulse` | 起動中の EgoPulse へ接続する対話 TUI（`/sessions` で切替） |
| 非対話 CLI | `egopulse -p "質問内容"` | 1 ターン実行し応答本文のみを stdout へ出力 |
| アップデート | `egopulse update` | 最新リリースへ更新してサービスを再起動 |

その他のコマンドやチャット内のスラッシュコマンド（`/new`, `/compact`, `/model` 等）は [commands.md](./docs/commands.md) を参照してください。

---

## 設定

設定は `~/.egopulse/egopulse.config.yaml` に集約し、API キーなどの秘密情報は `~/.egopulse/.env` から `SecretRef` で参照します。OpenAI 互換 API に対応しており、`base_url` の切り替えで OpenAI / OpenRouter / Ollama などのプロバイダーを併用できます。

詳細は [config.md](./docs/config.md) および [egopulse.config.example.yaml](./egopulse.config.example.yaml) を参照してください。

---

## 技術スタック

| レイヤー | 技術 |
|---|---|
| Core | Rust (Tokio) |
| Persistence | SQLite (WAL mode) |
| HTTP / WebSocket | Axum |
| Web UI | React, Vite（バイナリ埋め込み） |
| TUI | Ratatui（Inline viewport） |
| LLM | OpenAI-compatible API |

---

## ドキュメント

| カテゴリ | トピック | ドキュメント |
|---|---|---|
| 導入・運用 | インストール・systemd 運用・Tailscale | [deploy.md](./docs/deploy.md) |
| 導入・運用 | 設定リファレンス | [config.md](./docs/config.md) |
| 導入・運用 | CLI / スラッシュコマンド仕様 | [commands.md](./docs/commands.md) |
| コア設計 | アーキテクチャ概要 | [architecture.md](./docs/architecture.md) |
| コア設計 | セッションライフサイクル・Compaction・回復 | [session-lifecycle.md](./docs/session-lifecycle.md) |
| コア設計 | System Prompt 構築仕様 | [system-prompt.md](./docs/system-prompt.md) |
| 記憶・自律 | Sleep Batch（長期記憶） | [sleep.md](./docs/sleep.md) |
| 記憶・自律 | PULSE（時間条件による注意活性化） | [pulse.md](./docs/pulse.md) |
| 接続・拡張 | チャネル仕様（Web / Discord / Telegram / Voice / TUI / CLI / Webhook） | [channels.md](./docs/channels.md) |
| 接続・拡張 | ツール仕様（Built-in / MCP） | [tools.md](./docs/tools.md) |
| セキュリティ・データ | セキュリティガード・隔離戦略 | [security.md](./docs/security.md) |
| セキュリティ・データ | DB スキーマ | [db.md](./docs/db.md) |
| セキュリティ・データ | ディレクトリ構成 | [directory.md](./docs/directory.md) |

---

## ライセンス

[MIT](./LICENSE-MIT) または [Apache License 2.0](./LICENSE-APACHE) のデュアルライセンスです。
