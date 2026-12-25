# EgoPulse DB スキーマ

SQLite（WAL モード）データベースのテーブル定義・制約・マイグレーション・バックアップ仕様。

## 目次

1. [全体構成](#1-全体構成)
2. [テーブル定義](#2-テーブル定義)
3. [マイグレーションと整合性](#3-マイグレーションと整合性)
4. [secret.db（秘匿会話用データベース）](#4-secretdb秘匿会話用データベース)
5. [バックアップ・復元](#5-バックアップ復元)

---

## 1. 全体構成

DB ファイルは `{state_root}/runtime/egopulse.db`（通常スコープ、`SCHEMA_VERSION = 30`）。DDL の正本は `src/storage/migration.rs`。

```text
egopulse.db (SQLite / WAL mode)
├── db_meta                  — スキーマバージョン・インストール ID
├── schema_migrations        — マイグレーション適用履歴
├── chats                    — チャットメタデータ・チャネル識別
├── messages                 — メッセージ履歴
├── messages_fts             — messages 全文検索（External Content FTS5）
├── sessions                 — セッションスナップショット（LLM 文脈）
├── tool_calls               — ツール呼び出し記録・実行台帳
├── llm_usage_logs           — LLM API 使用量ログ
├── sleep_runs               — Sleep Batch 実行履歴
├── sleep_run_steps          — Sleep step 実行ログ（run × step）
├── sleep_step_checkpoints   — Step 処理カーソル（agent × step × source）
├── pulse_runs               — Pulse 実行履歴
├── episode_events           — エピソード記憶台帳
├── episode_events_fts       — episode_events 全文検索（External Content FTS5）
├── episode_rollups          — エピソード記憶の週次/月次派生要約
├── episode_rollups_fts      — episode_rollups 全文検索（External Content FTS5）
├── memory_snapshots         — Sleep 実行中の記憶ファイル更新履歴（run × file）
├── turn_runs                — Turn 実行状態機械
├── turn_origins             — origin（人間入力の chain）ごとの実行数・終端理由
├── recoveries               — 失敗した Turn / Pulse run の回復台帳
├── agent_avatars            — WebUI 用 agent アイコン画像（BLOB）
├── push_subscriptions       — Web Push 購読レコード
└── vapid_keys               — VAPID 署名鍵（単一レコード）
```

---

## 2. テーブル定義

### chats

チャットメタデータとチャネル横断のアイデンティティ。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `chat_id` | INTEGER | PK (auto) | チャット ID |
| `chat_title` | TEXT | nullable | ユーザー設定の表示名（識別には使わない） |
| `chat_type` | TEXT | NOT NULL DEFAULT `'private'` | チャット種別 |
| `last_message_time` | TEXT | NOT NULL | 最終メッセージ時刻（RFC3339） |
| `channel` | TEXT | nullable | チャネル識別子（`cli`, `web`, `discord`, `telegram` 等） |
| `external_chat_id` | TEXT | nullable | 外部プラットフォームのチャット ID |
| `agent_id` | TEXT | NOT NULL DEFAULT `'default'` | 所有エージェント ID |
| `revision` | INTEGER | NOT NULL DEFAULT `0` | 会話変更ごとに増加する整数 CAS |
| `next_message_seq` | INTEGER | NOT NULL DEFAULT `1` | 次に発行する chat 内 `seq` |
| `archived` | INTEGER | NOT NULL DEFAULT `0` | `1` のときアーカイブ扱い（履歴・記憶・Turn は保持） |
| `pinned` | INTEGER | NOT NULL DEFAULT `0` | `1` のとき一覧先頭に固定 |
| `upstream_session_id` | TEXT | nullable | 値なし provider ヘッダ用の上流セッション ID 上書き（NULL は導出値） |

- `(channel, external_chat_id)` の UNIQUE インデックスにより、同一外部チャットの二重登録を防ぐ。
- Multi-Agent Room の共有ログは `external_chat_id = discord:{channel_id}:multi-room-log`、`chat_type = channel_log`、`agent_id = ""` で保存し、`sessions` 行は持たない。

### messages

全チャネルのメッセージ履歴。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | TEXT | PK（複合） | メッセージ ID |
| `chat_id` | INTEGER | PK（複合） | `chats.chat_id` |
| `sender_id` | TEXT | NOT NULL | 送信者識別子（例: `"lyre"`, `"user:discord:123"`, `"system"`, `"pulse"`） |
| `content` | TEXT | NOT NULL | 本文 |
| `sender_kind` | TEXT | NOT NULL | `user` / `assistant` / `system` |
| `timestamp` | TEXT | NOT NULL | RFC3339 |
| `message_kind` | TEXT | NOT NULL DEFAULT `'message'` | 下記参照 |
| `recipient_agent_id` | TEXT | nullable | 宛先エージェント ID（Multi-Agent Room） |
| `seq` | INTEGER | nullable | chat 内の単調増加 sequence（未割当は NULL） |
| `turn_id` | TEXT | nullable | 所属 Turn（`turn_runs`）。legacy 行は NULL |
| `parent_message_id` | TEXT | nullable | Tool 結果等が参照する親 message ID |
| `finish_reason` | TEXT | nullable | 出力上限停止時 `'max_output_tokens'`、その他 NULL |

- 部分 UNIQUE インデックス `(chat_id, seq) WHERE seq IS NOT NULL`。
- `seq IS NOT NULL` が確定済み（append-only・不変）の履歴境界。`seq IS NULL` は Tool 実行中にステージングされた未消費 follow-up であり、履歴・プレビュー・Sleep 入力の対象外。Tool 完了後に FIFO で `seq` を採番し、session snapshot・`chats.revision`・`chats.next_message_seq` と同一トランザクションで確定する。

| `message_kind` | 説明 |
|---|---|
| `message` | 通常のチャットメッセージ。Tool Call を発行した assistant 行は発言（narration）だけを保持し、呼び出し本体は `tool_calls` 台帳と session snapshot に置く |
| `agent_send` | エージェント間通信（`sender_kind = assistant`、`recipient_agent_id` に宛先） |
| `system_event` | 停止条件・LLM 失敗・回復 Turn 入力・Pulse 合成入力（`sender_id` は `"system"` または `"pulse"`） |
| `tool_result_preview` | Tool Result の表示用プレビュー行（`parent_message_id` で発行元 assistant を参照）。実行結果の正本は `tool_calls` 台帳で、構造化 UI はこの行を表示しない |
| `turn_failure` | Turn / Pulse Activation が結果を返さず終了した記録（LLM 文脈にも `<system-event>` として追記） |

### sessions

LLM へ渡す会話コンテキストのスナップショット。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `chat_id` | INTEGER | PK | `chats.chat_id` と 1:1 |
| `messages_json` | TEXT | NOT NULL | `ContextSnapshot`（`version` / `checkpoint` / `messages` / `last_usage`） |
| `updated_at` | TEXT | NOT NULL | 監査時刻（RFC3339）。競合判定には `chats.revision` を使う |
| `snapshot_through_seq` | INTEGER | NOT NULL DEFAULT `0` | `messages_json` へ反映済みの最終 `seq` |

- snapshot の交換（`/compact`）・切り詰め（Sleep Batch）・自動 compaction の checkpoint 保存は `chats.revision` の CAS で競合を検出する。
- `messages_json` にはツール呼び出しブロックと `finish_reason` も保持する。復旧不能な打ち切り Tool Call は失敗結果として保存され、次 Turn で再実行されない。
- `last_usage` は直近の実測 usage と会話以外のトークン推定値を保持する。

### tool_calls

ツール呼び出しの記録および実行台帳。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | TEXT | PK（複合） | プロバイダ由来の call ID |
| `chat_id` | INTEGER | FK, PK（複合） | `chats.chat_id` |
| `message_id` | TEXT | PK（複合） | 親 assistant メッセージ ID |
| `tool_name` | TEXT | NOT NULL | ツール名 |
| `tool_input` | TEXT | NOT NULL | サニタイズ済み入力 JSON（構造を保持） |
| `tool_output` | TEXT | nullable | 実行結果 JSON |
| `timestamp` | TEXT | NOT NULL | RFC3339 |
| `turn_id` | TEXT | nullable | 所属 Turn。legacy 行は NULL |
| `state` | TEXT | NOT NULL DEFAULT `'pending'` | `pending` / `running` / `succeeded` / `failed` / `uncertain` |
| `input_hash` | TEXT | nullable | サニタイズ前の入力 hash |
| `idempotency_class` | TEXT | nullable | `read_only` / `idempotent` / `non_idempotent` |
| `idempotency_key` | TEXT | nullable | 重複排除キー |
| `started_at` / `finished_at` | TEXT | nullable | 開始・完了時刻 |
| `error_kind` | TEXT | nullable | `tool_error` / `guard_denied` / `invalid_input` / `timeout` / `exit_nonzero` / `not_found` / `upstream` |
| `error_message` | TEXT | nullable | サニタイズ済みエラー概要 |

- 主キー `(id, chat_id, message_id)` により、別メッセージでの call ID 再利用を許容する。
- 部分 UNIQUE インデックス `(turn_id, id) WHERE turn_id IS NOT NULL` により、同一 Turn 内の成功結果を再利用する。
- `read_only` ツールは claim を経ず、完了後に終端状態で直接挿入する。実行前に JSON 解析で拒否された要求は記録しない。

### llm_usage_logs

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | INTEGER | PK (auto) | 内部 ID |
| `chat_id` | INTEGER | NOT NULL | `chats.chat_id` |
| `caller_channel` | TEXT | NOT NULL | 呼び出し元チャネル |
| `provider` / `model` | TEXT | NOT NULL | プロバイダー・モデル名 |
| `input_tokens` / `output_tokens` / `total_tokens` | INTEGER | NOT NULL | 実測トークン数 |
| `request_kind` | TEXT | NOT NULL DEFAULT `'agent_loop'` | リクエスト種別 |
| `estimated_tokens` | INTEGER | NOT NULL DEFAULT `0` | 生推定トークン数（UTF-16 単位 ÷ 4） |
| `has_tools` | INTEGER | NOT NULL DEFAULT `0` | tool 定義の有無（0 / 1） |
| `cached_input_tokens` | INTEGER | nullable | prompt cache 由来入力（未報告は NULL、報告 0 は `0`） |
| `created_at` | TEXT | NOT NULL | RFC3339 |

### sleep_runs / sleep_run_steps / sleep_step_checkpoints

**`sleep_runs`**（Sleep Batch 実行履歴）:

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | TEXT | PK | UUID v4 |
| `agent_id` | TEXT | NOT NULL | エージェント ID |
| `status` | TEXT | NOT NULL | `running` / `success` / `partial_failure` / `failed` / `skipped`（step 結果から派生） |
| `trigger_type` | TEXT | NOT NULL | `manual` / `scheduled` / `backfill` |
| `started_at` / `finished_at` | TEXT | NOT NULL / nullable | 開始・終了時刻 |
| `source_chats_json` | TEXT | NOT NULL DEFAULT `'[]'` | 対象チャット ID 配列 |
| `source_digest_md` | TEXT | nullable | ソースダイジェスト |
| `input_tokens` / `output_tokens` / `total_tokens` | INTEGER | NOT NULL DEFAULT `0` | step の合計 |
| `error_message` | TEXT | nullable | `failed` のエラー、`skipped` の理由 |

`skipped` run は step と snapshot を作らない。pending 判定カーソルは `finished_at` ではなく `event_extraction` checkpoint を使う。

**`sleep_run_steps`**（step 別ログ）: 複合 PK `(sleep_run_id, step_name)`、`sleep_run_id` は `sleep_runs.id` へ FK CASCADE。`step_name` は `event_extraction` / `episodic_update` / `semantic_update`、`status` は `pending` / `running` / `success` / `failed` / `skipped`（CHECK 制約）。他に `started_at`, `finished_at`, `input_tokens`, `output_tokens`（retry 合算）, `error_message`, `metadata_json`。

**`sleep_step_checkpoints`**（処理再開カーソル）: 複合 PK `(agent_id, step_name, source_kind, source_id)`。`event_extraction`（`messages`）と `semantic_update`（`episode_events`）のみ CHECK 制約で許可し、`episodic_update` は再計算可能なため持たない。`(cursor_at, cursor_id)` の複合カーソルで同一時刻の取りこぼしを防ぐ。

### pulse_runs

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | TEXT | PK | UUID v4 |
| `agent_id` / `intention_id` / `due_key` | TEXT | NOT NULL, UNIQUE（複合） | 同一 intention・同一 due の二重実行防止（回復 run は `{due_key}:recovery:{attempt}`） |
| `chat_id` / `message_id` | INTEGER / TEXT | nullable | 通知・失敗エントリ保存先（`silent`・未保存は NULL） |
| `status` | TEXT | NOT NULL | `running` / `success` / `failed` / `skipped` |
| `started_at` / `finished_at` | TEXT | NOT NULL / nullable | 開始・終了時刻 |
| `output_kind` | TEXT | nullable | `silent` / `notify` |
| `output_text` / `error_message` | TEXT | nullable | 出力本文、`failed` のエラー / `skipped` の理由 |
| `attention_snapshot` | TEXT | nullable | run 開始時点の `attention` スナップショット |

### memory_snapshots

複合 UNIQUE `(run_id, file)`、`run_id` は `sleep_runs.id` へ FK CASCADE。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | TEXT | PK | UUID v4 |
| `run_id` | TEXT | NOT NULL | `sleep_runs.id` |
| `agent_id` | TEXT | NOT NULL | エージェント ID |
| `file` | TEXT | NOT NULL, CHECK | `episodic` / `semantic` |
| `content_before` / `content_after` | TEXT | NOT NULL | 更新前（Run 開始時 base）・更新後 |
| `created_at` | TEXT | NOT NULL | RFC3339 |

finalize 前に 2 ファイル分の snapshot が揃うことが公開整合条件（未実行・未変更ファイルは `before == after == base` で補完）。公開は `content_before` を前提条件に `content_after` を原子的に書き出し、起動時リカバリで現状が `before` / `after` のどちらにも一致しない場合は起動を停止する。

### episode_events

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | TEXT | PK | UUID v4 |
| `agent_id` | TEXT | NOT NULL | エージェント ID |
| `experienced_at` / `encoded_at` | TEXT | NOT NULL | 発生時刻・符号化時刻（RFC3339） |
| `kind` | TEXT | NOT NULL, CHECK | `self` / `relationship` / `world` / `feat` / `anomaly` / `decision` / `insight` / `rhythm` |
| `title` / `body_md` | TEXT | NOT NULL | 見出し・Markdown 本文 |
| `ripple_strength` | INTEGER | NOT NULL DEFAULT `3`, CHECK(`1..=5`) | 再活性化強さ |
| `certainty` | TEXT | NOT NULL DEFAULT `'stated'`, CHECK | `stated` / `derived` / `tentative` |
| `sleep_run_id` | TEXT | NOT NULL | 抽出元 Sleep Run ID |
| `source_refs_json` | TEXT | nullable | 根拠メッセージ `(chat_id, message_id)` の JSON 配列 |
| `recall_count` / `last_recalled_at` | INTEGER / TEXT | `0` / nullable | 想起実績（更新しても FTS5 索引は再構築されない） |
| `created_at` / `updated_at` | TEXT | NOT NULL | 管理時刻 |

append-only 台帳（同一 `sleep_run_id` の再抽出時だけ全削除→再挿入）。

### episode_rollups

`episode_events` から再生成可能な週次・月次の派生要約。複合 UNIQUE `(agent_id, granularity, period_key)`。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | TEXT | PK | UUID v4 |
| `agent_id` | TEXT | NOT NULL | エージェント ID |
| `granularity` | TEXT | NOT NULL, CHECK | `week` / `month` |
| `period_key` | TEXT | NOT NULL | `2026-W22` / `2026-04` |
| `period_start` / `period_end_exclusive` | TEXT | NOT NULL | 期間境界 |
| `summary_md` | TEXT | NOT NULL | 要約 Markdown |
| `max_ripple` | INTEGER | NOT NULL, CHECK(`1..=5`) | 期間内の最大 ripple |
| `event_count` | INTEGER | NOT NULL | 対象 Event 数 |
| `generated_run_id` | TEXT | NOT NULL | 生成元 Sleep Run ID |
| `source_fingerprint` | TEXT | nullable | 入力 fingerprint |
| `created_at` / `updated_at` | TEXT | NOT NULL | 管理時刻 |

### 全文検索インデックス（FTS5）

すべて `trigram` tokenizer の External Content FTS5（`content='<元テーブル>'`, `content_rowid='rowid'`）。本文は元テーブルのみに保持する。

| 仮想テーブル | 対象 | 索引列 | 更新契機 |
|---|---|---|---|
| `episode_events_fts` | `episode_events` | `title`, `body_md` | 挿入・削除、`title` / `body_md` 更新時 |
| `episode_rollups_fts` | `episode_rollups` | `summary_md` | 挿入・削除、`summary_md` 更新時 |
| `messages_fts` | `messages` | `content` | 挿入・削除・更新時（条件付き） |

- `messages_fts` の索引対象は `message_kind = 'message'` かつ `sender_kind IN ('user', 'assistant')` かつ `parent_message_id IS NULL` の行のみ。更新時は対象条件の変化に備えて旧索引の削除→新索引の挿入を行う。
- `messages` への書き込みで `INSERT OR REPLACE` / `REPLACE INTO` は使わない（SQLite 既定では `AFTER DELETE` が発火せず古い索引が残るため）。
- バックアップは `VACUUM INTO` で行い、`rowid` と FTS5 索引の対応を維持する。

### turn_runs

Turn 実行状態機械の台帳。複合 UNIQUE `(chat_id, request_key)`。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `turn_id` | TEXT | PK | UUID v4 |
| `chat_id` | INTEGER | NOT NULL | 対象会話 |
| `request_key` | TEXT | NOT NULL | 重複防止キー |
| `state` | TEXT | NOT NULL, CHECK | 下記 10 状態 |
| `current_iteration` | INTEGER | NOT NULL DEFAULT `0` | 現在の model loop 位置 |
| `input_message_id` / `final_message_id` | TEXT | nullable | 入力・最終応答メッセージ参照 |
| `config_revision` / `config_fingerprint` | INTEGER / TEXT | `0` / nullable | Turn 開始時の設定世代 |
| `model_request_hash` / `model_attempt` | TEXT / INTEGER | nullable / `0` | retry 同一性確認・試行回数 |
| `output_published` | INTEGER | NOT NULL DEFAULT `0` | 外部出力済みフラグ（`1` なら retry 不可） |
| `error_kind` / `error_message` | TEXT | nullable | 失敗分類・サニタイズ済み概要 |
| `request_payload_hash` | TEXT | nullable | 同一 `request_key` 別本文の再受付拒否用 SHA-256 |
| `scheduled_request_json` | TEXT | nullable | 再起動後の再開用要求 JSON |
| `origin_id` | TEXT | nullable | Agent Send chain 識別子 |
| `accepted_at` / `updated_at` / `finished_at` | TEXT | NOT NULL / NOT NULL / nullable | 受付・更新・完了時刻 |

| `state` | 意味 |
|---|---|
| `accepted` | 受付済み（入力未保存なら保存） |
| `input_committed` | 入力保存済み（model iteration 開始可能） |
| `model_pending` | model 呼び出し中（未公開・未実行・hash 一致なら retry 可） |
| `model_completed` | model 応答受信済み |
| `tools_pending` | Tool 実行中 |
| `tools_completed` | Tool 実行完了（未確定 follow-up があれば先に反映し次 iteration へ） |
| `completed` | 完了 |
| `failed` | 失敗（本 Turn 自体は再開せず、回復は `recoveries` で別 Turn が担う） |
| `cancelled` | キャンセル（再開・回復なし） |
| `uncertain` | 再開可否不明（本 Turn 自体は再開せず、回復は `recoveries` で別 Turn が担う） |

許可された状態遷移のみ DB 更新前に通過し、Turn の終端理由と `origin_id` の終端理由は同一トランザクションで記録する。

### turn_origins

`origin`（人間入力の chain）ごとの実行状態。再起動後も終了済み chain の再実行を防ぐ。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `origin_id` | TEXT | PK | chain UUID |
| `executed_turn_count` | INTEGER | NOT NULL DEFAULT `0` | 実行済み Turn 数 |
| `terminal_reason` | TEXT | nullable | `chain_depth_exceeded` / `turn_count_exceeded` / `agent_not_found` / `llm_failure` |
| `updated_at` | TEXT | NOT NULL | 最終更新時刻 |

### recoveries

失敗した Turn / Pulse run の回復台帳。回復の予約は失敗記録と同一トランザクションで行われる。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `recovery_id` | TEXT | PK | UUID v4 |
| `source_kind` | TEXT | NOT NULL, CHECK | `turn` / `pulse` |
| `failed_run_id` | TEXT | NOT NULL | 元の失敗 run ID |
| `chain_id` | TEXT | NOT NULL | 回復連鎖の起点 run ID |
| `attempt` | INTEGER | NOT NULL, CHECK(`>= 2`) | 回復実行の試行番号（元実行が `1`） |
| `failure_class` | TEXT | NOT NULL, CHECK | `transient` / `malformed` / `interrupted` |
| `state` | TEXT | NOT NULL, CHECK | `pending` / `dispatched` / `superseded` / `abandoned` |
| `due_at` | TEXT | NOT NULL | 起動可能時刻（RFC3339） |
| `recovery_run_id` | TEXT | nullable | `dispatched` 時のみ設定される回復 run ID |
| `closed_reason` | TEXT | nullable | `superseded` / `abandoned` 時のみ設定される理由 |
| `created_at` / `updated_at` | TEXT | NOT NULL | 作成・更新時刻 |

複合 UNIQUE `(source_kind, failed_run_id)` と `(source_kind, recovery_run_id)`。

### agent_avatars

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `agent_id` | TEXT | PK | 小文字正規化済みエージェント ID |
| `content_type` | TEXT | NOT NULL | `image/png` / `image/jpeg` / `image/webp` |
| `image` | BLOB | NOT NULL | 256×256 リサイズ済み画像（上限 1 MiB） |
| `updated_at` | TEXT | NOT NULL | 最終更新時刻（ETag・`?v=` バージョン兼用） |

config から削除されたエージェントの行は残存しても無害（一覧 API は config 上のエージェントだけ返す）。

### push_subscriptions

Web Push 通知の購読レコード。1 行が 1 台のブラウザ環境に対応する。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | TEXT | PK | 購読 ID（UUID v4） |
| `endpoint` | TEXT | NOT NULL, UNIQUE | Push サービスの送信先 URL |
| `p256dh` | TEXT | NOT NULL | payload 暗号化用の端末公開鍵 |
| `auth` | TEXT | NOT NULL | payload 暗号化用の共有秘密 |
| `user_agent` | TEXT | NOT NULL | 登録時の User-Agent |
| `notify_turn_completed` | INTEGER | NOT NULL DEFAULT `1`, CHECK(`0`/`1`) | ターン完了通知の可否 |
| `notify_turn_failed` | INTEGER | NOT NULL DEFAULT `1`, CHECK(`0`/`1`) | ターン失敗通知の可否 |
| `notify_pulse` | INTEGER | NOT NULL DEFAULT `1`, CHECK(`0`/`1`) | Pulse 通知の可否 |
| `show_preview` | INTEGER | NOT NULL DEFAULT `0`, CHECK(`0`/`1`) | 本文プレビューの可否 |
| `created_at` / `updated_at` | TEXT | NOT NULL | 登録・更新時刻（RFC 3339） |

- `endpoint` と `auth` は秘密情報として扱い、API 応答・ログには含めない。
- `endpoint` をキーにした登録では既存行の鍵情報と `user_agent` を更新し、ID と設定を保持する。同期更新では ID を保持したまま `endpoint` と鍵情報だけを更新する。

### vapid_keys

Web Push の VAPID 署名鍵。`id = 1` の単一行だけを許可する。

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `id` | INTEGER | PK, CHECK(`id = 1`) | 単一レコード制約 |
| `private_key` | TEXT | NOT NULL | ES256 秘密鍵（Base64URL） |
| `public_key` | TEXT | NOT NULL | 非圧縮 P-256 公開鍵（Base64URL） |
| `created_at` | TEXT | NOT NULL | 生成時刻（RFC 3339） |

鍵の生成と既存購読の全削除は同じトランザクションで行う。生成は公開鍵取得 API の内部だけで行い、送信側は読み取りのみで、鍵がなければ送信しない。

### db_meta

| キー | 説明 |
|---|---|
| `schema_version` | スキーマバージョン番号の文字列 |
| `installation_id` | DB 作成インストールの UUID（値なし provider ヘッダ導出時に初回生成） |

### schema_migrations

| カラム | 型 | 制約 | 説明 |
|---|---|---|---|
| `version` | INTEGER | PK | スキーマバージョン番号 |
| `applied_at` | TEXT | NOT NULL | 適用時刻（RFC3339） |
| `note` | TEXT | nullable | マイグレーションの説明 |

---

## 3. マイグレーションと整合性

### マイグレーション機構

バージョンベースのインクリメンタル方式（現行 `SCHEMA_VERSION = 30`）。

- 起動時に DDL/DML より前に `db_meta.schema_version` を読み取る。対応版より新しい場合は `storage_unsupported_schema_version` で起動を拒否し、データと版番号を書き換えない。
- 既存 DB があればマイグレーション前にバックアップを取得する（バックアップ失敗時は起動を拒否）。
- 未適用のバージョンを順に適用し、各ステップで `db_meta` と `schema_migrations` を更新する。破壊的変更や複数文はトランザクション内で実行する。
- 新規マイグレーションは `SCHEMA_VERSION` を上げて `src/storage/migration.rs` に追加する。

### 外部キーと CASCADE

- 明示的 FK は `tool_calls.chat_id`、`sleep_run_steps.sleep_run_id`、`memory_snapshots.run_id` の 3 箇所のみ。その他はアプリ層で整合性を担保する。
- `ON DELETE CASCADE` は `sleep_run_steps.sleep_run_id` と `memory_snapshots.run_id` の 2 箇所のみ。チャット削除時は関連する `messages` / `sessions` / `tool_calls` をアプリ層で削除する。

---

## 4. secret.db（秘匿会話用データベース）

`secret: true` のチャネル（Discord / Telegram）の会話を `egopulse.db` から物理隔離する DB。

| 項目 | 値 |
|---|---|
| ファイルパス | `{state_root}/runtime/secret.db` |
| 初期化条件 | `secret: true` のチャネル設定が 1 件以上ある場合 |
| スキーマバージョン | `SECRET_SCHEMA_VERSION = 14`（`egopulse.db` と独立） |

含まれるテーブル（`egopulse.db` と同スキーマ）: `chats`, `messages`, `messages_fts`, `sessions`, `tool_calls`, `llm_usage_logs`, `turn_runs`, `turn_origins`, `recoveries`（`source_kind = 'pulse'` 行は持たない）, `db_meta`, `schema_migrations`。

- Sleep Batch・Pulse は `secret.db` に接続しないため、`sleep_*` / `pulse_runs` / `episode_*` / `memory_snapshots` は含めない。Web Push の `push_subscriptions` / `vapid_keys` も含めない。
- `egopulse.db` と同じスケジュール・`VACUUM INTO` で `secret-YYYYMMDD-HHMMSS.db` として独立に世代管理バックアップする（`secret.db` が無い環境では作成しない）。

---

## 5. バックアップ・復元

### 方式・タイミング・保存先

- **方式**: SQLite の `VACUUM INTO` による一貫性スナップショット（パーミッション `0600`、FTS5 索引の rowid 対応を保持）。
- **タイミング**: 起動時（マイグレーション前に 1 回、既存 DB 存在時のみ）と定期（既定 7 日ごと `03:00`、`Config.timezone` 解釈）。
- **保存先・命名**: `~/.egopulse/runtime/backups/egopulse-YYYYMMDD-HHMMSS.db`。直近 `max_generations` 件（既定 `12`）を保持し超過分は古い順に削除。

### 復元手順

稼働中プロセスの DB 置換は安全でないため、サービスを停止して手動復元する。

```bash
systemctl --user stop egopulse
cp ~/.egopulse/runtime/backups/egopulse-YYYYMMDD-HHMMSS.db ~/.egopulse/runtime/egopulse.db
rm -f ~/.egopulse/runtime/egopulse.db-wal ~/.egopulse/runtime/egopulse.db-shm
systemctl --user start egopulse
```

バックアップは本番 DB と同じディスクに置かれるため、ディスク故障対策には `rsync` や `rclone` などで別ディスク・クラウドへ定期同期する。
