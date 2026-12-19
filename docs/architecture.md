# EgoPulse アーキテクチャ

EgoPulse 全体のコンポーネント構成、責務境界、運用・可観測性の設計概要。

## 目次

1. [全体像](#1-全体像)
2. [レイヤーと責務境界](#2-レイヤーと責務境界)
3. [ターン処理](#3-ターン処理)
4. [起動・停止](#4-起動停止)
5. [主要な設計契約](#5-主要な設計契約)
   - [5.1 ConversationScope（ストレージ境界）](#51-conversationscopeストレージ境界)
6. [オブザーバビリティ](#6-オブザーバビリティ)

---

## 1. 全体像

EgoPulse は単一バイナリの Rust（Tokio）製 AI エージェントランタイム。Runtime の各コンポーネントは単一プロセス内で動作し、TUI Client は Unix ドメインソケット（`<state_root>/runtime/egopulse.sock`）経由の Local API で接続する。

```text
┌──────────────────────────────┐
│ TUI process                  │
│   Local Runtime API Client   │
└──────────────┬───────────────┘
               │ Unix Domain Socket
               ▼
┌──────────────────────────────────────────────────────────┐
│ Runtime process                                          │
│   Web / Discord / Telegram / Local API                   │
│                    │                                     │
│         Turn Intake & Scheduler                          │
│                    │                                     │
│               Agent Loop                                 │
└────────────────────┼─────────────────────────────────────┘
           ┌─────────┴─────────┐
     ┌─────▼─────┐       ┌─────▼─────┐
     │  storage  │       │ llm/tools │
     │  (SQLite) │       │  (+ MCP)  │
     └───────────┘       └───────────┘
```

---

## 2. レイヤーと責務境界

| レイヤー | 責務 | 主要モジュール |
|---|---|---|
| エントリポイント | CLI 引数解析、サブコマンド振り分け | `main.rs` |
| ランタイム | 依存注入、チャネル起動、Turn 調停、ライフサイクル管理 | `runtime/` |
| チャネル | 外部プラットフォームとの接続、受信イベントの正規化 | `channels/` |
| エージェントループ | 会話ターン処理、LLM 呼び出し、ツール実行 | `agent_loop/` |
| ドメインサービス | LLM 抽象化、ツール、記憶想起、長期記憶バッチ、Pulse | `llm/`, `tools/`, `recall/`, `sleep/`, `pulse/` |
| インフラ | 永続化、設定、スキル、MCP 接続 | `storage/`, `config/`, `skills.rs`, `tools/mcp.rs` |

各レイヤーを跨ぐ主な境界は次の 3 つ。

- **共有状態と Turn 境界**: 共有ランタイム状態が DB・設定・チャネル・ツール・タスク管理を保持する。Turn 実行本体はその全体状態を参照せず、開始時に固定した設定スナップショット、DB、LLM 解決、ツール定義からなる最小の境界だけを受け取る。
- **会話識別**: すべての入口（CLI / Web / Discord / Telegram / Voice / TUI / Webhook）は、チャネル・ユーザー・スレッド・エージェント・ストレージスコープ・トレース ID・重複防止キーを束ねた共通コンテキストへ正規化される。チャネル名はモデル解決時の profile 参照キーにも使われる。
- **永続化順序と反復処理の分離**: durable な受付・入力確定・最終応答保存・完了遷移は Turn 実行層が所有し、Agent Loop は反復（compaction 判定、モデル呼び出し、ツール実行）だけを担当する。

---

## 3. ターン処理

入力はチャネル（または Local API）で正規化された後、共通入力境界で必要に応じて Channel Log へ保存され、durable Turn としてスケジューラへ投入される。各 Turn は開始時に取得した設定スナップショットを完了まで固定して処理する。

1. 対象チャットの特定とセッション・checkpoint の読み込み
2. 送信直前の Context Compaction 判定と checkpoint 更新
3. system prompt の構築（`SOUL.md` → `AGENTS.md` → skills catalog）
4. モデル呼び出しとツール実行の反復
5. 最終応答・セッション・ツール実行記録・LLM 利用量の永続化と、宛先チャネルまたは observer への返送

ターン処理には次の境界値と制御がある。

- **反復上限**: 最大 50 イテレーション。48 回目に警告し、49〜50 回目は最終回答を優先する。
- **ツール並列度**: 読み取り専用ツールは並列実行し、それ以外は逐次実行する。
- **キュー上限**: セッション単位 32 件、Runtime 全体 512 件。超過時は受付を拒否する。
- **暴走防止**: 発信起点（origin）ごとの turn 数と終了理由を 24 時間 TTL・上限 4096 件で追跡する。
- **observer 配送**: live observer はメモリ上に保持する。staged follow-up で複数 Turn を昇格する場合も、各 Turn のイベントを同じ client interaction へ順序付きで配信し、全 Turn 完了後に完了通知を返す。

---

## 4. 起動・停止

### 起動

1. 設定ファイルを読み込み、state root の排他ロックを取得する。
2. SQLite（WAL モード）の初期化とマイグレーションを行う。`secret: true` のチャネル設定がある場合だけ `secret.db` を初期化する。
3. スキル、MCP サーバー、ツール、チャネルアダプタを登録する。
4. 障害復旧を行う。実行中だったツール呼び出しは `uncertain` へ遷移させ、中断された Turn は安全に停止して回復を予約し、origin 追跡状態と実行中 Sleep Run の公開整合を復元する。
5. Local API ソケット、有効チャネル、設定監視、各スケジューラ（Sleep / Pulse / Backup）を起動する。critical task の終了または `SIGINT` / `SIGTERM` を検知すると停止処理へ移行する。

### 停止

1. 新規 Turn 受付と Local API の新規操作を拒否し、キュー済み Turn の新規開始も止める。
2. 実行中 Turn の自然完了を deadline（既定 30 秒）まで待つ。超過分は中断し、次回起動時の復旧処理へ委ねる。
3. 全長寿命タスク（チャネル・worker・スケジューラ・MCP 再接続）へ停止シグナルを送り、deadline（既定 15 秒）まで待つ。超過分は中断する。
4. MCP サーバーを閉じる（stdio サーバーはプロセスグループごと終了する）。

---

## 5. 主要な設計契約

| 契約 | 内容 |
|---|---|
| 統一チャネル抽象化 | 全チャネルは共通アダプタとして登録され、エージェントループはチャネル実装を意識せず応答を配送する |
| 共通入力境界 | 各チャネルが正規化した入力から、会話コンテキスト生成・Channel Log 保存・durable Turn 投入を一貫して行う |
| 楽観的同時実行制御 | セッションや設定の更新は競合検出（バージョン・fingerprint）で上書きを防ぐ |
| ツール進捗表示の分離 | 遅延タイマーと編集間引きは coordinator が一元管理し、チャネル側（Discord / Telegram）は投稿・編集・残置だけを担う |
| 失敗回復の予約 | 失敗の記録と同じトランザクションで回復を予約し、受付を持つ側が同じ会話に新しい回復実行を起動する |
| ストレージスコープ隔離 | `Normal` / `Secret` の 2 スコープで DB とアーカイブ保存先を物理隔離する（[§5.1](#51-conversationscopeストレージ境界)） |

### 5.1 ConversationScope（ストレージ境界）

`ConversationScope` は Turn 全体のストレージ境界を決定する。YAML 設定の `secret: true` が内部で `ConversationScope::Secret` に変換される。

| スコープ | YAML 設定 | DB ファイル | アーカイブディレクトリ | 用途 |
|---|---|---|---|---|
| `Normal` | `secret: false`（既定） | `egopulse.db` | `runtime/groups/` | 通常の会話 |
| `Secret` | `secret: true` | `secret.db` | `runtime/secret_groups/` | 秘匿会話の物理隔離 |

- スコープはチャネル入力のコンテキスト構築時に確定し、Turn 中は変更されない。
- セッション読込・メッセージ保存・compaction・ツール実行台帳・LLM 利用量・アーカイブ出力は、すべて同じスコープの保存先へルーティングされる。
- Sleep Batch と Pulse は `Normal`（`egopulse.db`）だけを参照し、`secret.db` には接続しない。

---

## 6. オブザーバビリティ

運用時の監視・障害追跡は次の 4 経路で提供する。

| 層 | 形式 / パス | 用途 |
|---|---|---|
| 構造化ログ | `tracing` + `trace_id` | Turn 単位のログ追跡（`journalctl` 等で `trace_id=<value>` を抽出） |
| 公開 liveness | `GET /health` | 認証なしの最小生存確認 |
| 詳細ステータス | `GET /api/status` | Bearer 認証付きのチャネル・MCP・DB・Turn 状態確認 |
| テレメトリー | `GET /telemetry` | Bearer 認証付きの JSON メトリクス・直近ターン・エラー概要 |

- **`trace_id` 伝播**: Turn 開始時に UUID v4 を割り当て、ログスパンとテレメトリー履歴の両方へ付与する。
- **インメモリ保持**: 直近のエラー概要とターン実行履歴は各 100 件をメモリ上のリングバッファで保持する。プロセス再起動で消失するため、長期保存には外部ログ収集基盤を使う。

主要メトリクス（`GET /telemetry`）:

| メトリクス | 型 | 説明 |
|---|---|---|
| `egopulse_turns_total` | counter | 処理済みターン総数（ラベル: `agent`, `channel`） |
| `egopulse_turn_errors_total` | counter | ターンエラー総数（ラベル: `kind`, `agent`） |
| `egopulse_llm_tokens_total` | counter | LLM トークン消費量（ラベル: `direction`, `provider`） |
| `egopulse_tool_calls_total` | counter | ツール呼び出し総数（ラベル: `tool`, `status`） |
| `egopulse_active_turns` | gauge | 実行中のターン数 |
