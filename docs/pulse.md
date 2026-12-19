# EgoPulse Pulse 仕様

時間条件（Temporal Intention）を契機に agent の注意を短く活性化し、必要なときだけ普段の会話場所へ通知する機構の仕様。

## 目次

1. [概要と原則](#1-概要と原則)
2. [ファイル責務と操作](#2-ファイル責務と操作)
   - [2.1 `PULSE.yaml`](#21-pulseyaml)
   - [2.2 Config](#22-config)
   - [2.3 `pulse` ツール](#23-pulse-ツール)
3. [Temporal Intention](#3-temporal-intention)
   - [3.1 スケジュール種別](#31-スケジュール種別)
   - [3.2 `once` のライフサイクル](#32-once-のライフサイクル)
   - [3.3 バリデーション](#33-バリデーション)
4. [Due 判定と Gate](#4-due-判定と-gate)
5. [Home Surface 解決](#5-home-surface-解決)
6. [Pulse Capsule と実行](#6-pulse-capsule-と実行)
   - [6.1 Capsule 構成](#61-capsule-構成)
   - [6.2 LLM 呼び出しとツール実行](#62-llm-呼び出しとツール実行)
7. [出力・保存・失敗回復](#7-出力保存失敗回復)
   - [7.1 出力種別と保存](#71-出力種別と保存)
   - [7.2 失敗した Activation の記録と回復](#72-失敗した-activation-の記録と回復)
8. [`pulse_runs`](#8-pulse_runs)
9. [Sleep との分離](#9-sleep-との分離)

---

## 1. 概要と原則

| 概念 | 役割 | 主な入力 | 主な出力 |
|---|---|---|---|
| 通常 Turn | ユーザー入力への応答 | 会話メッセージ | 応答・ツール実行 |
| Sleep Batch | 経験を長期記憶へ畳む | 会話履歴・記憶ファイル | episodic / semantic memory |
| Pulse | 注意を活性化する | 時間条件（Temporal Intention） | `PULSE_OK` / 通知 |

- **Gate 通過時のみ LLM を呼ぶ**: due 判定・重複排除・active turn defer を通った場合だけ Activation を起こす。
- **agent 単位で動作**: チャネルではなく agent の機構であり、結果は普段会話している場所（Home Surface）へ出す。
- **内部契約を閉じ込める**: Pulse 固有の指示・出力契約は Capsule 側（バイナリ埋め込み）に置き、通常会話の履歴には通知（または失敗）と実行文脈だけを残す。

---

## 2. ファイル責務と操作

### 2.1 `PULSE.yaml`

agent ごとに `~/.egopulse/agents/{agent_id}/PULSE.yaml` へ配置する。version フィールドは持たず、内部契約はバイナリ側に埋め込む。

```yaml
enabled: true
default_delivery:
  channel: discord
  external_chat_id: "1234567890123456789"
intentions:
  - id: morning_review
    schedule:
      kind: daily
      at: "09:00"
    attention: |
      今日の予定、未解決事項、昨日から持ち越している設計論点を確認する。
    delivery:
      channel: telegram
      external_chat_id: "987654321"
  - id: weekly_reflection
    schedule:
      kind: weekly
      day: sun
      at: "21:00"
    attention: |
      週の振り返り。
  - id: periodic_report
    schedule:
      kind: interval
      interval_days: 3
      at: "09:00"
    attention: |
      定期レポートの確認。
  - id: dentist_reminder
    schedule:
      kind: once
      date: "2026-05-12"
      at: "18:00"
    attention: |
      歯医者の予約を確認する。
```

`enabled`（省略時 `true`）が `false` のとき、scheduler はその agent をスキップし、`pulse` ツールは `list` / `enable` のみ応答する。

### 2.2 Config

`egopulse.config.yaml` にはスケジューラの基本周期だけを置き、有効・無効は各 `PULSE.yaml` の `enabled` で制御する。due 判定のタイムゾーンはトップレベルの `timezone` を使う。

```yaml
pulse:
  tick_interval: "1m"   # 既定 1m（Duration 形式: 30s, 5m, 1h 等）
```

`once` の次回発火が `tick_interval` 内にある場合は、周期を待たずにその時刻へ起床する。

### 2.3 `pulse` ツール

`PULSE.yaml` の変更は built-in ツール `pulse` 経由に限定される（エージェントによる直接編集は禁止）。

| op | 引数 | 動作 |
|---|---|---|
| `list` | — | 設定一覧・有効状態・次回発火見積もり・手編集による破損エラーを表示 |
| `add` | `schedule`, `attention`（`id`, `delivery` 省略可） | intention を作成（`id` は自動採番、重複時は接尾辞） |
| `update` | `id` + 変更項目 | intention を更新 |
| `remove` | `id` | intention を削除 |
| `enable` / `disable` | `id` 省略可 | `id` ありは intention 単位、なしは agent 全体の ON/OFF |

- **バリデーションと保存**: 不正値（時刻・曜日・重複 ID・`interval_days < 1`・非対応チャネル等）はツールエラーとして返る。保存前に検証し、破損したファイルは書き出さない。並行書き込みは直列化される。
- **Secret 会話**: 呼び出しを拒否する（Pulse は通常スコープで実行・配送されるため）。
- **配送先デフォルト**: `add` で `delivery` を省略すると現在の会話（Discord / Telegram / Web。Web は `chat:{id}`）を使う。TUI / CLI から依頼された場合は配送先を聞き返してから作成する。
- **発火見込みの表示**: scheduler と同一の判定で `due now (pending next scan)` / `already attempted for current period`（`interval` は翌日の時刻）/ `already attempted (no automatic retry)` を返す。履歴参照に失敗した場合は該当行に `error`、`list` 全体をツールエラーとする。
- **同日再発火**: `daily` の `due_key` は日付単位のため、発火済みの日に時刻を変えても当日は再発火しない（再発火は別 ID にする）。
- **操作対象と反映**: 自 agent の `PULSE.yaml` のみ操作でき、Activation 中の自己編集も許可される。保存成功で scheduler へ即座に起床信号を送る（再起動不要）。

---

## 3. Temporal Intention

### 3.1 スケジュール種別

| `kind` | パラメータ | 発火基準 |
|---|---|---|
| `daily` | `at`（`HH:MM`） | 毎日 `at` |
| `weekly` | `day`（`mon`〜`sun`）, `at` | 毎週指定曜日の `at` |
| `interval` | `interval_days`（1 以上）, `at` | 前回成功日（初回は時刻判定のみ）から `interval_days` 日経過後の `at` |
| `once` | `date`（`YYYY-MM-DD`）, `at` | 指定日の `at` に 1 回（秒精度） |

`interval` は**前回成功日**を起点とする相対基準のため、失敗しても起点は更新されず、`interval_days` 経過後は成功するまで 1 日 1 回リトライされる。

| 日付 | 状態 | due | 備考 |
|---|---|---|---|
| 07/03 | 成功 | — | 起点 `07/03` |
| 07/04〜05 | skip | ✗ | `07/06` 未到 |
| 07/06 | 発火→失敗 | ✓ | 起点は `07/03` のまま |
| 07/07 | 発火→成功 | ✓ | `due_key` が進むため再試行可。起点 `07/07` に更新 |
| 07/08〜09 | skip | ✗ | `07/10` 未到 |

### 3.2 `once` のライフサイクル

- `add` / `update` 時に過去日時、および DST 移行で存在しないローカル時刻は拒否する。
- 成功すると `PULSE.yaml` から自動アーカイブ（除去）する。ただし Activation 中に定義が変更されていた場合は残す。
- 失敗・`skipped` の場合はファイルに残るが、対象日の `due_key` を消費するため自動再発火はしない（再設定は `remove` → `add`）。

### 3.3 バリデーション

| 項目 | 契約 |
|---|---|
| `enabled`（全体 / intention） | 省略時 `true` |
| `id` | agent 内で一意 |
| `attention` | LLM に渡す注意対象（実行命令ではない） |
| `default_delivery` / `delivery` | 省略可。`channel` は `discord` / `telegram` / `web`、`external_chat_id` は空不可（`web` は `chat:{id}`） |

---

## 4. Due 判定と Gate

各 intention の条件が現在時刻を満たし、`due_key` が未実行のときに due となる。`due_key` の形式は `{agent_id}:{intention_id}:{期間キー}`。

| `kind` | 期間キー / 例 | 備考 |
|---|---|---|
| `daily` | `2026-05-10` | 日付単位 |
| `weekly` | `2026-W19` | 週番号単位 |
| `interval` | `2026-05-10` | 評価日単位（失敗翌日の再試行を可能にする） |
| `once` | `2026-05-12` | 設定日固定（最初の run がステータスに関わらず消費） |

Gate は次の 3 判定を返す。

| 判定 | 条件 | 挙動 |
|---|---|---|
| `Allow` | due かつ `due_key` 未実行かつ active turn なし | run を作成し Activation へ進む |
| `Duplicate` | 同一 `due_key` の run が既にある | 何もしない |
| `DeferActive` | agent が active turn 中 | 何もしない（`due_key` を消費せず次 tick で再評価） |

---

## 5. Home Surface 解決

| ケース | 動作 |
|---|---|
| 明示指定（`intention.delivery` → `default_delivery`）・非 Web | `{channel}:{external_chat_id}:agent:{agent_id}` で照合。見つからなければ `skipped`（`explicit delivery could not be resolved`。自動解決に差し替えない） |
| 明示指定・Web | `chat:{id}` の `channel = web` かつ `agent_id` が対象 agent と一致することを検証。不一致・不在は `skipped` |
| 省略（自動解決） | 対象 agent に一致する最新の送信可能会話（Discord / Telegram / Web）を選択。アーカイブ済み Web セッションも候補に含む |
| 送信可能チャネル | Discord / Telegram / Web のみ（CLI / TUI / Voice は対象外）。Web 無効時は `skipped` |
| Web への配送 | 通常セッションへの永続化そのもの（OS push なし。開封時・更新通知・ポーリングで表示） |
| 解決不可 | LLM を呼ばず `skipped`（`no sendable home surface`）として記録 |

通知を保存するとその会話の `last_message_time` が更新されるため、一度発話した会話が Home Surface として維持されやすい。別会話でユーザーと話すと新しい Home Surface に移る。

---

## 6. Pulse Capsule と実行

### 6.1 Capsule 構成

LLM には**通常セッションと同一の system prompt**（SOUL / Core Instructions / AGENTS / Long-term Memory / Skills）をそのまま渡し、prompt cache を共有する。Pulse 固有の指示はすべて user message 側の Capsule に収める。

| 要素 | Capsule に含む |
|---|---|
| バイナリ埋め込みの Core Contract（`PULSE_OK` 判定・出力制約） | 含む |
| due になった Temporal Intention（`attention`） | 含む |
| Home Surface の直近の可視メッセージ | 最大 10 件 |
| 通常セッション全文・tool 履歴全体・過去 Pulse 全文 | 含まない |

```text
# Pulse Activation
agent_id: lyre
intention_id: morning_review
trigger: temporal_due
home_surface: { channel: discord, external_chat_id: "1234567890123456789" }
now: 2026-05-10T09:00:00+09:00

## Core Contract
{バイナリ埋め込みの Pulse Core Contract}

## Temporal Intention
{intention の attention}

## Recent Visible Context
{Home Surface の直近可視メッセージ（最大 10 件）}
```

### 6.2 LLM 呼び出しとツール実行

- 一過性エラー（送信失敗・429・5xx）は最大 3 回リトライする。ただし待機時間（`Retry-After` 含む）が 60 秒を超える場合は即座に `failed` とし、他エージェントの Pulse をブロックしない。
- 生成途中の delta は破棄し外部公開済みとして扱わないため、途中中断時も同じ LLM 呼び出しを再試行できる（実行済みツールや Activation 全体は再実行しない）。
- built-in tools と MCP tools を利用でき、最大 50 イテレーション（48 回目に警告、49〜50 回目は最終回答を優先）。Activation 全体のタイムアウトは 45 分。
- Multi-Agent Room が Home Surface の場合、共有 Channel Log と `agent_send` 宛先セッションへ適切に分離して保存する。
- Activation 中は `active_turn` を保持するため、通常 turn と他 Pulse は defer される。

---

## 7. 出力・保存・失敗回復

### 7.1 出力種別と保存

| 出力 | `output_kind` | 動作 |
|---|---|---|
| `PULSE_OK`（前後空白除去・大文字小文字不問）または空文字 | `silent` | 通常セッションには何も保存しない |
| その他の本文 | `notify` | Home Surface へ送信し、通常セッションに保存する |

| 内容 | 通常セッションへ保存 | 理由 |
|---|---|---|
| `PULSE_OK` / Pulse 内部 contract / Capsule 全文 | しない | ユーザーに見えていない・内部文脈 |
| synthetic input（`[Pulse: {id}]`・Schedule・Attention、`sender: pulse`） | する | 通知への返信時に文脈を引き継ぐため |
| tool phase（あった場合） | する | 実行文脈を引き継ぐため |
| 通知本文 | する | ユーザーに見えた発言のため |
| 失敗時の synthetic input・完了済み tool phase・失敗エントリ | する | 次の Turn で失敗と途中作業を把握するため |

通知時は次の順で通常セッションへ保存する（`Schedule` は `daily 08:00` / `weekly sun 21:00` / `every 3 days 09:00` の形式）。

```text
[Pulse: {intention_id}]
Schedule: {schedule}
Attention:
{attention}
```

続いて tool phase（あった場合）、最後に通知本文（assistant message）を保存するため、ユーザーは通常の返信として文脈をつなげられる。

### 7.2 失敗した Activation の記録と回復

Activation が失敗した場合、チャネル送信はせず通常セッションに synthetic input・完了済み tool phase・失敗エントリを記録する。

```text
[Pulse: {intention_id}] failed.
Schedule: {schedule}
Error: {ユーザー向けのエラー要約}
{回復を予約した場合は、自動で続きを再開する旨}
```

失敗エントリは `message_kind: turn_failure`（`sender: system`）で保存し、LLM 文脈には `<system-event kind="pulse_failure">` として渡す。

- 失敗エントリ書込・run の `failed` 更新・回復予約は同一トランザクションで行う。`pulse_runs` の `chat_id` / `message_id` / `output_text` は失敗エントリを指し、`error_message` にエラー全文を残す。
- synthetic input と tool phase の保存は best-effort（失敗しても run は `failed` として記録する）。timeout / panic で中断した場合も完了済み tool phase までは保存する（実行中ツールは含めない）。
- 再起動時に `running` のまま残った run は `failed` に遷移させ、`interrupted` として回復を予約する（Home Surface 未確定のため失敗エントリは書かない）。
- 回復が予約された intention は起動まで通常の due 判定を行わない。`due_at` 到来後、active turn がなければ `due_key = {元の due_key}:recovery:{attempt}` と失敗 run の `attention_snapshot` で新しい run を起こす。
- 回復 Capsule には `## Recovery` セクション（失敗 run ID・試行回数・開始/終了時刻・エラー・失敗エントリ）を加え、完了済みの副作用を繰り返さず続けること、レポートが目的なら `PULSE_OK` で終わらせずに完成させることを指示する。成功時は通常どおり処理し（`once` はアーカイブ）、無効化・削除済み intention の回復は `abandoned` にする。

---

## 8. `pulse_runs`

重複防止・監査用の実行履歴テーブル（DDL と全カラム定義は `db.md`）。

- `(agent_id, intention_id, due_key)` の複合 UNIQUE で同一 due の二重実行を防ぐ。
- `status` は `running` / `success` / `failed` / `skipped`（`skipped` は Home Surface 解決不可時）。
- `attention_snapshot` に開始時点の `attention` を残し、`PULSE.yaml` 変更後も当時の対象を追跡できる。

---

## 9. Sleep との分離

Sleep（記憶更新）と Pulse（注意活性化）はタイムゾーン補助・active turn defer・shutdown 連動・リトライ方針を共有しつつ、本体・DB テーブル・prompt / capsule・出力処理は完全に分離する。
