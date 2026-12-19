# EgoPulse Sleep Batch

セッションの長期記憶昇格処理（Sleep Batch）の仕様。
会話履歴を `episode_events` として符号化し、そこからエピソード記憶（`episodic.md`）と意味記憶（`semantic.md`）を導出して LLM のコンテキストに注入する。

## 目次

1. [概要](#1-概要)
2. [アーキテクチャ](#2-アーキテクチャ)
3. [event_extraction](#3-event_extraction)
4. [episodic_update](#4-episodic_update)
5. [semantic_update](#5-semantic_update)
6. [Finalize](#6-finalize)
7. [Episodic Renderer](#7-episodic-renderer)
8. [Sleep Scheduler](#8-sleep-scheduler)
9. [エラーハンドリング](#9-エラーハンドリング)
10. [セキュリティ](#10-セキュリティ)
11. [関連ドキュメント](#11-関連ドキュメント)

---

## 1. 概要

### 記憶の構造

`episode_events` が正本であり、2 つの記憶ファイルはそこから導出されるビューである。

| 記憶種別 | ファイル | 内容 | 生成元 |
|---|---|---|---|
| Episodic Memory | `episodic.md` | 出来事・経験。いつ・何が起きたか | episodic_update（Episodic Renderer） |
| Semantic Memory | `semantic.md` | 知識・概念・原則。出来事から切り離された意味 | semantic_update（LLM） |

### 実行トリガー

| トリガー | 説明 |
|---|---|
| `Manual` | `egopulse sleep --agent <AGENT>` による手動実行 |
| `Scheduled` | Sleep Scheduler による自動定期実行 |
| `Backfill` | `egopulse events extract` による過去イベントのバックフィル |

---

## 2. アーキテクチャ

### パイプライン

Sleep Batch は 3 つの step と publish / finalize で構成される。各 step は独立して成功・失敗・スキップを記録し、失敗しても次の step に進む（best-effort）。

```text
入力収集とスキップ判定
      │
      ├─ Skip: pending メッセージ ≤ 64 かつ未処理 semantic events なし
      │        → skipped run を記録して終了
      │
      └─ Proceed:
            pending メッセージ > 64 → 最古の pending セッションを取得（最大20件）
            semantic backlog のみ → セッションなし
             │
       run 作成（排他チェック。3つの pending step を DB に原子挿入）
             │
       コンテキスト準備
             │ LLM プロバイダー解決、メモリ読み込み、トークン予算計算
             │
       event_extraction（best-effort）
             │ messages → episode_events
             │
       episodic_update（best-effort）
             │ Rollup Planner → 週次/月次 Rollup LLM → Renderer
             │
       semantic_update（best-effort）
             │ checkpoint 以降の episode_events → semantic.md
             │
       メモリ公開
             │ episodic.md + semantic.md を原子的に公開
             │
       セッションアーカイブ + checkpoint 判定 + クリア
             │
       run 状態集約
```

### step 一覧

step 名は DB の `step_name` 値を正式名称とする。

| step | 入力 | 出力 | LLM | checkpoint |
|---|---|---|---|---|
| `event_extraction` | messages | `episode_events` | あり | `messages` × chat_id |
| `episodic_update` | `episode_events` / `episode_rollups` | rollup + `episodic.md` | rollup 必要時のみ | なし |
| `semantic_update` | `episode_events`（checkpoint 以降） | `semantic.md` | 新規 events がある時のみ | `episode_events` × agent_id |
| publish / finalize | candidate bundle | `episodic.md` + `semantic.md` 公開、セッションアーカイブ | なし | — |

### チェックポイントによる増分処理

各 step は `sleep_step_checkpoints` テーブルで進捗カーソルを管理する。次回実行時はカーソル以降のデータのみを処理する。

| Step | Source Kind | カーソル対象 |
|---|---|---|
| event_extraction | `messages` | chat_id ごとの (timestamp, message_id) |
| semantic_update | `episode_events` | agent_id ごとの (encoded_at, event_id) |
| episodic_update | — | カーソルなし（events テーブルから再導出） |

カーソルは `(cursor_at, cursor_id)` の辞書順で比較し、新しい値のみで更新する（`ON CONFLICT DO UPDATE WHERE (cursor_at, cursor_id) < (?, ?)`）。

### 実行条件と候補セッション選択

`collect_sleep_input` は run の監査時刻（`finished_at`）ではなく、step checkpoint を唯一の処理済み判定として使用する。実行条件は次のいずれかを満たすことである。

- **pending メッセージ**: `event_extraction` checkpoint より新しい `messages` が `SKIP_THRESHOLD`（64）を超える
- **semantic backlog**: `semantic_update` checkpoint より新しい `episode_events` が存在する

どちらも満たさない場合は Skip し、理由（件数と閾値）を `error_message` に持つ終了済みの `skipped` run を記録する。ステップとスナップショットは作らない。

- **候補抽出**: pending メッセージが閾値を超えた場合のみセッションを取得する。順序は「最古の pending message が古い順、同値なら `chat_id` 順」。hot session より古い backlog を先に処理する。
- **semantic backlog のみの run**: セッションを渡さないため event_extraction は `skipped` になり、episodic_update / semantic_update だけがイベント由来の更新を行う。閾値以下のメッセージは次回の pending 対象。
- **1 run 上限**: `MAX_SOURCE_SESSIONS`（20）は 1 回の run の入力サイズ制限として維持する。上限から漏れたセッションは pending のまま残り、次回候補でも必ず見える。
- **失敗時の再処理**: step が失敗した場合は該当 checkpoint が進まない。event_extraction の失敗は同じ message が、semantic_update の失敗は同じ event が pending として残り、次回の実行条件になる。
- **`source_chats_json`**: 実際に選んだセッションだけを保存する。semantic backlog のみの run では空配列になる。

### トークン予算

`chunk_token_budget(context_window) = clamp(context_window × 0.8 ÷ 3, 4000, 12000)`（推定 3 文字/token）。プロンプトの文字数上限はこの値 × 3 で計算する。

---

## 3. event_extraction

セッション履歴から構造化されたエピソードイベントを抽出する。

### 処理内容

1. `sleep_step_checkpoints` から各 chat の最終カーソルを読み取る
2. カーソル以降のメッセージを `messages` テーブルから取得（upper bound は実行時点の最新メッセージ）
3. メッセージを `<session>` / `<message>` XML に整形する
4. 文字数上限でメッセージ境界を保ったままチャンク分割する
5. 各チャンクを LLM に渡し、イベントを抽出する
6. チャンク内のメッセージ参照だけで `source_message_ids` を解決し、`source_refs_json` 付きで `episode_events` に保存 + chat ごとの checkpoint 更新

Backfill（`egopulse events extract`）も同じチャンク生成・参照解決経路を使用する。

### 入力形式

各チャンクは `<sessions>` 内に埋め込まれる `<session>` ブロック列で、各メッセージは次の形式を持つ。

```xml
<session channel="discord" chat="123456789">
<message id="msg-001" ts="2026-05-20T14:30:00Z" role="user">hello</message>
<message id="msg-002" ts="2026-05-20T14:30:05Z" role="assistant">hi</message>
</session>
```

- 属性値と本文の XML 特殊文字はそれぞれのエスケープ規則で 1 回だけエスケープする
- 本文は `<thinking>` 系タグを除去し、改行を `\n` に変換する
- tool result は `role="tool"` とし、200 文字（`MAX_TOOL_RESULT_TEXT_CHARS`）で切り詰める
- `<session>` ラッパー・`<message>` タグ・エスケープ後の膨張を含め、各チャンクは `chunk_token_budget × 3` 文字以内に収める
- 1 メッセージだけで上限を超える場合は本文だけを切り詰め、`</message>` と `</session>` を必ず閉じる。エスケープ済み文字列の途中では切らない

### 参照解決と保存

- LLM は各イベントに `source_message_ids`（`<message id="...">` の `id` 値の配列）を出力する。キー省略時は空配列として扱い、配列でない場合や要素が文字列でない場合はパース失敗として 1 回リトライする
- 参照解決は、そのイベントを抽出したチャンクの `message_refs` のみを対象にする。チャンクに存在しない ID は除外し、件数を `tracing::warn!` に記録する（ID や本文はログに含めない）
- 同一 `message_id` が同じチャンク内の複数チャットに存在する場合は、`experienced_at` に最も近いメッセージの `(chat_id, timestamp)` を選ぶ
- 解決結果は出現順で重複排除し、`[{"chat_id": 1, "message_id": "msg-001"}, ...]` の JSON 配列として `source_refs_json` に保存する。解決結果が空の場合は `NULL`

### 入力

| パラメータ | 説明 |
|---|---|
| セッションテキスト | `messages` テーブルから取得したメッセージ履歴を `<session>` / `<message>` XML 化したもの |
| agent_id | エージェント識別子 |
| チャンク番号 | 現在のチャンク番号 / 総チャンク数 |

### 出力

```json
{
  "events": [
    {
      "experienced_at": "2026-05-27T04:00:00+09:00",
      "kind": "decision",
      "title": "Sleep Batch の記憶構成を再設計",
      "body_md": "episode_events を正本とし、episodic / semantic の2ファイルを導出する構成にした",
      "ripple_strength": 4,
      "certainty": "stated",
      "source_message_ids": ["msg-001"]
    }
  ]
}
```

### イベント種別（`kind`）

| 種別 | 説明 |
|---|---|
| `self` | 自己認識・自己評価 |
| `relationship` | 人間関係・信頼関係 |
| `world` | 世界の状態・環境 |
| `feat` | 達成・技術的進歩 |
| `anomaly` | 異常事態・予期しない出来事 |
| `decision` | 意思決定・方針転換 |
| `insight` | 洞察・学習 |
| `rhythm` | 習慣・パターン |

### 重要度（`ripple_strength`）

1〜5 のスケール。越大ほど重要。

| 値 | 目安 |
|---|---|
| 1 | 低重要度の細部 |
| 2 | 一般的な出来事 |
| 3 | 中程度の重要度（デフォルト） |
| 4 | 重要な決定・変化 |
| 5 | 長期的に影響する方針 |

### 確信度（`certainty`）

| 値 | 説明 |
|---|---|
| `stated` | 明示的に発言された内容 |
| `derived` | 推論・分析から導かれた内容 |
| `tentative` | 不確実な内容 |

### 動作特性

- **Best-effort**: 失敗してもログを出して次に進む
- **冪等**: 同一 `sleep_run_id` のイベントは全削除→再挿入（backfill 時）
- **リトライ**: JSON パース失敗時は1回だけ修正リトライする

---

## 4. episodic_update

エピソードイベントから週次・月次ロールアップを生成し、`episodic.md` を構築する。

### 3段構成

| 段階 | 実行主体 | LLM | 役割 |
|---|---|---|---|
| Rollup Planner | Rust | なし | ロールアップ更新対象を判定 |
| LLM Rollup | LLM | あり | 週次・月次要約を生成 |
| Episodic Renderer | Rust | なし | `episodic.md` を生成 |

### 記憶粒度

データソースと各セクションの生成方法は [7. Episodic Renderer](#7-episodic-renderer)。

- 現在週（Current Week）: `episode_events`（Event 単位）
- 過去週・過去月（Recent Weeks / Recent Months）: `episode_rollups`
- 背景月（Background Months）: `episode_rollups`（重要月のみ）

### Rollup Planner（週次判定ロジック）

純粋な Rust ロジックで以下を判定する:

| reason | 説明 |
|---|---|
| `closed_week` | 直近の閉じた週（W-1）に要約が未生成 |
| `missing_week` | 直近 4 週のいずれかに要約が未生成 |
| `delayed_events` | 最近 2 日以内に encode されたが、体験日が閉じた週に属するイベントがある |
| `event_count_mismatch` | 期間内の実イベント数が既存 rollup の `event_count` と一致しない |
| `source_changed` | 入力 fingerprint が既存 rollup の `source_fingerprint` と一致しない |

イベントが0件の週は rollup を要求しない（空の週として扱う）。

### Rollup Planner（月次判定ロジック）

| reason | 説明 |
|---|---|
| `month_end` | 月が終了し、その月の週要約が1件以上あり、月要約が未生成 |
| `month_stale` | 週要約から再計算した `event_count` / `max_ripple` が既存の月要約と一致しない |
| `source_changed` | 入力 fingerprint が既存 rollup の `source_fingerprint` と一致しない |

対象月のイベントがある週の rollup が揃っている場合のみ生成する。イベント0件の週は空として扱う。

### LLM Rollup（週次）

#### 入力

```json
{
  "rollup_requests": [
    {
      "granularity": "week",
      "period_key": "2026-W21",
      "period_start": "2026-05-18T00:00:00+09:00",
      "period_end_exclusive": "2026-05-25T00:00:00+09:00",
      "reason": "closed_week",
      "previous_summary_md": "...",
      "events": [...]
    }
  ]
}
```

#### 出力

```json
{
  "rollups": [
    {
      "granularity": "week",
      "period_key": "2026-W21",
      "summary_md": "- ...\n- ...",
      "max_ripple": 5,
      "event_count": 12
    }
  ]
}
```

#### 要約方針

- 各 bullet の先頭に `[kind]` タグを付ける（例: `- [decision] ...`）
- イベントを個別に書き出すのではなく、共通の主題・因果関係を抽出して集約
- **週要約**: 全体として4〜8 bullet 程度
  - 独立 bullet: `decision`, `relationship`, `self` は出現すれば必ず独立した bullet を1つ以上書く
  - 統合可能 bullet: `insight`, `feat`, `anomaly`, `world`, `rhythm` は同種イベントを集約して 1〜3 bullet
  - Kind 優先度: decision > relationship > self > insight > feat > anomaly > world > rhythm
- **月要約**: 合計4 bullet 程度（前半・後半で各2 bullet 目安。週要約1つにつき約1 bullet の密度）。`[kind]` タグなし。前月の月要約と重複する内容は繰り返さない
- `summary_md` は全体で 8,000 文字以内
- 保持: 固有名詞、明示的な決定事項、決定理由、制約、未解決の論点、関係性や自己認識の変化
- 削る: 低重要度の細部、冗長な経緯、一時的な雑談

### LLM Rollup（月次）

月次は週次ロールアップの要約を入力とし、前月の月要約は `previous_month_summary_md` として短い参照だけを渡す。これにより時系列的一貫性と重複抑制を図る。

### Episodic Renderer

`episode_events` と `episode_rollups` から純粋な Rust で `episodic.md` を生成する。フォーマットは §7。

### 実行頻度

| 処理 | 頻度 | LLM |
|---|---|---|
| Rollup Planner | 毎回 | なし |
| LLM Rollup | `rollup_requests` がある場合のみ | あり |
| Episodic Renderer | 毎回（変更がある場合のみ書き込み） | なし |

### 動作特性

- **Best-effort**: 失敗した rollup はスキップし、既存を維持。他の rollup と render は続行する
- **冪等**: 同一 `(agent_id, granularity, period_key)` で upsert。`source_fingerprint` が一致する期間は再生成しない。fingerprint がない legacy rollup は自動再生成しない
- **リトライ**: JSON/schema エラーと length エラーを分ける。length は文字数予算を明示して1回だけ短縮リトライする
- **セキュリティ**: 入出力に secret redaction を適用

---

## 5. semantic_update

checkpoint 以降のエピソードイベントから意味記憶（`semantic.md`）を更新する。会話メッセージは読まない。

### 処理内容

1. step を running にする
2. semantic_update の checkpoint を読む
3. upper bound を最新 event cursor で固定する（同 run の event_extraction が入れた events を含む）
4. cursor から upper bound までの events を `ORDER BY encoded_at, id` で取得する
5. events が 0 件なら `skipped` で終了する。checkpoint と snapshot は触らない
6. events を重要度で絞り込まず全件をバッチに分割し、順に LLM へ渡す。各出力の `semantic` を次バッチの入力 semantic として引き継ぐ
7. 全バッチ成功時は 1 トランザクションで「semantic snapshot 挿入（変更なしでも挿入）＋ checkpoint を最後の event の `(encoded_at, id)` へ前進 ＋ step success」を行う
8. どこかで失敗した場合は step を `failed` にする。checkpoint は進めず、snapshot も作らない。candidate の semantic は base のまま

### LLM プロンプト構造

プロンプト `src/sleep/prompts/semantic_prompt.md` を使用。キー概念：

- **海馬**役割：日中の経験を睡眠中に再活性化し、大脳皮質へ転送する
- **意味記憶のみ**：エピソード記憶の整理は episodic_update が担う
- **パターン抽出**：出来事の要約ではなく、1年後も有効な知識・原則を抽出する
- **転送対象**：1年後も有効な知識・原則（日付・進捗・件数・予定・TODO・一度きりの出来事は除く）

### 入力構造

プロンプトの末尾に `## 入力データ` セクションが動的に追加される。

```xml
<memory-semantic>
  ...現在の semantic.md（XMLエスケープ済み）...
</memory-semantic>

<episode-events>
  [{"experienced_at":"...","kind":"decision","title":"...","body_md":"...","ripple_strength":4,"certainty":"stated"}]
</episode-events>
```

- 1 event = 1 JSON オブジェクト。フィールドは `experienced_at`, `kind`, `title`, `body_md`, `ripple_strength`, `certainty` の 6 つで、`id` は含めない
- events はバッチ単位で JSON 配列にする
- `<memory-semantic>` / `<episode-events>` の内部コンテンツは XML エスケープする

### バッチ処理

```text
バッチ 1: 古い events → semantic を生成
     │
バッチ 2: 次の events + バッチ1の semantic → semantic を更新
     │
バッチ N: 最新の events + バッチN-1の semantic → 最終 semantic
```

バッチは直列化後 `max_chars` 文字以内になるよう順序を保って分割する。1 event 単体が上限を超える場合はその event だけのバッチになる（event は分割しない）。

### 出力

```json
{
  "semantic": "更新後の semantic.md 全文（Markdown文字列）"
}
```

### 制約

- 出力は **1 キーのみ**: `semantic`
- 追加キーや非 string 値は `ParseFailed` で拒否される
- `episodic.md` は semantic_update では更新しない（Episodic Renderer が担当）

### 動作特性

- **Best-effort**: 失敗しても既存の記憶ファイルを維持
- **リトライ**: JSON パース失敗時は1回だけ修正リトライする
- **コンテキストオーバーフロー検出**: `semantic_tokens + events_tokens > context_window * 0.8` で事前拒否
- **LLM 呼び出しの省略**: checkpoint 以降に events が無ければ LLM を呼ばず `skipped`

---

## 6. Finalize

公開後の後処理。

### セッションアーカイブとクリア

1. 各 source session について `event_extraction` checkpoint のみを確認する
2. checkpoint が無い、または最新 message が checkpoint より新しければアーカイブしない
3. 最新 message が checkpoint 以下なら、そのセッションをアーカイブ対象とする
4. compaction モジュールの共有関数で会話を Markdown ファイルとして保存（checkpoint の参照メッセージ + 保持メッセージ）
5. `sessions.messages_json` を直近4件の `user` / `assistant` テキスト発話に切り詰め、checkpoint と使用量アンカーをクリアする。`tool` role と `tool_calls` を持つ `assistant` は除外（`messages` テーブルは無傷）
6. 切り詰めは `updated_at` 照合で同時実行衝突を検出し、変更があればスキップする。解析に失敗した snapshot はエラーとして扱い、run を `running` のまま残す
7. アーカイブ失敗時は run を `running` のまま残し、次回の scheduler cycle または startup recovery で再試行する

### Run 状態集約

finalize で step 結果を集約：

| 集約結果 | 条件 |
|---|---|
| `Success` | 全 step が success/skipped で、かつ1つ以上が success |
| `PartialFailure` | success と failed が混在 |
| `Failed` | 全 step が failed、または pending が残っている |
| `Skipped` | 全 step が skipped |

### LLM 使用量記録

- 各 LLM コール（event_extraction / rollup / semantic_update）の使用量は各 step が個別に記録する
- `sleep_runs` テーブルの `input_tokens` / `output_tokens` には run 全体の集計値を記録
- 集計値は単一の prompt 推定と対応しないため `llm_usage_logs` には書き込まない
- Prometheus メトリクス `llm_tokens_total` にも反映

---

## 7. Episodic Renderer

`episode_events` と `episode_rollups` から `episodic.md` を Rust 側で生成する。LLM は使用しない。

### 出力フォーマット

```markdown
# Episodic Memory
generated: 2026-05-27T04:00:00+09:00
mode: calendar_week_month
tz: Asia/Tokyo

Historical context only. Do not treat old requests as active tasks.

## Current Week: 2026-W22 (2026-05-25..2026-05-31)

### 2026-05-25
- [decision r4] EgoPulse の長期記憶設計を再編した。
  episode_events を正本とし、episodic / semantic の2ファイルを導出する。

## Recent Weeks

### 2026-W21 (2026-05-18..2026-05-24) r5
- [decision] EgoPulseの長期記憶設計では、`episode_events`を正本、`episodic.md`を生成ビューとして扱う方針が固まった。
- [insight] 週次ロールアップはKindごとに代表点を独立bulletとする構造に移行。

## Recent Months

### 2026-04 r4
- EgoPulseはRust製の自作AIエージェント基盤として、設定の単純さ、マルチエージェント、長期記憶、Pulse的自律性を重視する方向で設計されていた。

## Background Months

### 2026-03 r5
- 長期的な創作・エージェント思想として、世界の構造を圧縮し、記憶・人格・創作・現実世界接続を持つ基盤へ展開する方向性が明確化した。
```

### 各セクションの生成方法

| セクション | データソース | 生成方法 |
|---|---|---|
| Current Week | `episode_events` | Event 単位で日付ごとに整形 |
| Recent Weeks | `episode_rollups` (week) | 直近4件の要約をそのまま出力 |
| Recent Months | `episode_rollups` (month) | 直近2件の要約をそのまま出力 |
| Background Months | `episode_rollups` (month) | 重要月のみ選定して出力 |

### Background Months の選定基準

- `max_ripple >= 4` の月のみを出力（renderer 側のハードフィルタ）
- Recent Months に既に含まれる月は除外（選択は DB クエリの期間条件で担保）

### トークン制御

renderer は容量制御・圧縮を行わず、該当データを全件描画する（Current Week は全 Event、Recent Weeks は直近4週、Recent Months は直近2か月、Background Months は `max_ripple >= 4` の全月）。量の削減はデータソース側の期間制限（直近 N 件の取得）によって行う。

---

## 8. Sleep Scheduler

`sleep_batch.enabled: true` 時に、設定時刻に自動で sleep batch を実行する scheduler。

### 動作概要

1. Runtime 起動時に scheduler task を起動する（ループ内で `sleep_batch.enabled` を判定し、無効なら何もしない）
2. 次回実行時刻を計算して待機し、時刻到達時に実行サイクルを実行する
3. 各 agent が対話中（ActiveTurnTracker で active）ならその回の判定を見送り、理由を `skipped` run として記録する
4. retry 設定に基づき再試行する

### タイムゾーン対応

- IANA タイムゾーン名（例: `Asia/Tokyo`）をサポート
- DST（夏時間）の gap/fold を適切に処理
  - Gap: 最初の有効時刻へ移動
  - Fold: 最も早い瞬間を使用し、2回目の発生はスキップ
- `sleep_batch.schedule` の `HH:MM` は設定されたタイムゾーンで解釈

### Active Turn Tracking

`ActiveTurnTracker` は agent ごとに現在の対話 turn 数を管理する。判定時刻に active な agent の sleep batch は見送られ、次の判定時刻に改めて判定される。

### リトライ設定

| 設定 | デフォルト | 説明 |
|---|---|---|
| `retry.max_attempts` | 3 | 初回を含む最大試行回数（1 以上） |
| `retry.interval_minutes` | 5 | 再試行間隔（分） |

### エージェント解決

```
config.agents = None   → 全 agent（default_agent を先頭、残りはソート）
config.agents = []     → 実行対象なし
config.agents = [a,b]  → 指定 agent のみ
```

### Scheduler と channel の関係

- scheduler は外部チャネルがなくても Local Runtime API とともに起動する
- シャットダウンシグナル（SIGINT / SIGTERM）または channel failure 時に scheduler も既存 task shutdown 経路で停止する

---

## 9. エラーハンドリング

### 各ステップの失敗時動作

| ステップ | 失敗時 | 継続 |
|---|---|---|
| event_extraction | ログ出力、events なしで続行 | ○ |
| episodic_update | ログ出力、既存ロールアップを維持 | ○ |
| semantic_update | ログ出力、checkpoint を進めず既存記憶を維持 | ○ |

### SleepBatchError タイプ

| エラー | 説明 |
|---|---|
| `AlreadyRunning` | 同一 agent で既に実行中 |
| `Storage` | DB エラー |
| `Internal` | 内部エラー |
| `ParseFailed` | LLM 出力のパース失敗 |
| `ContextOverflow` | コンテキスト容量超過 |
| `Io` | I/O エラー |
| `UnsafeAgentId` | 安全でない agent_id（`..`, `/`, `\`, `:` を含む） |
| `Llm` | LLM API エラー |
| `PublicationPending` | 前回 run のメモリ公開が未完了（スタートアップリカバリ待ち） |
| `ArchivePending` | 前回 run のセッションアーカイブが未完了 |

### 排他制御

run 作成時の排他チェックで同一 agent の同時実行を防止する。既に running 状態の run がある場合は `AlreadyRunning` エラーになる。

### メモリファイル公開（Publication）

2つの記憶ファイル（`episodic.md` / `semantic.md`）は1つの **Memory bundle** として扱い、末尾の公開処理でのみ公開する。各 Step は候補（candidate）をインメモリに更新するだけで、公開 Markdown を直接変更しない。

#### Per-agent RwLock

記憶ファイルの参照は agent 単位の読み書きロックで保護する。

- Turn 側は **read lock** で in-memory cache から bundle を返す。cache は初回 load 時にのみ disk から構築され、以降の Turn は disk I/O を伴わない。公開中は reader が入らず、常に完全公開済みの一貫した bundle が見える。
- Sleep 公開側は **write lock** を取得し、検証〜 rename まで保持する。
- LLM 生成中は write lock を保持しない（候補構築中は Turn が現行 bundle を読める）。

#### 公開プロトコル

公開処理は write lock 保持下で次の順序で実行する。

1. 現在の2ファイルを読み、各 `content_before`（`base`）と一致することを確認（precondition）
   - 不一致は手動編集とみなし競合で中断。現行ファイルはそのまま
2. 各ファイルを `<file>.md.<run_id>.tmp` に書き、`flush` / `sync_all`
3. `episodic` → `semantic` の順で rename
4. ディレクトリを `sync_all`
5. in-memory cache を candidate bundle に更新

#### Snapshot 完全性

finalize 前、同じ `run_id` について2種類（episodic / semantic）の `memory_snapshots` を揃える。更新が無かった file にも `content_before == content_after == base` の snapshot を補完する。これを publication bundle の整合性条件とする。

#### prospective.md の扱い

`prospective.md` は runtime から読まれず、公開対象にも含まれない。ディスク上に残っていても削除・変更しない。

#### 手動編集検出

precondition 不一致（実行開始後にファイルが書き換えられた）は `Conflict` となり、現行ファイルを維持したまま run を `running` のまま残し、次回公開で再試行する。

### スタートアップリカバリ

Runtime 起動時、`status = running` の Sleep Run を検査する（TurnDispatcher / Channel 起動前）。

- 2種類の snapshot が揃っている場合、各ファイルの現状が `content_before` または `content_after` のいずれかに一致することを検証し、`content_after` から再公開（rename 再実行）して Run を成功へ遷移
- snapshot が揃っていない Run は `failed` へ遷移
- 現状が `before` / `after` のどちらにも一致しない場合、startup を error で停止

これにより、1ファイル目の rename 後、全 rename 後・run success 前のいずれの停止点からも同じ bundle へ収束する。

---

## 10. セキュリティ

### Secret Redaction

LLM 入力前・出力後の両方で三層 redaction（値・prefix・文脈）を適用する（[security.md §3](./security.md#3-事後処理)）。redaction 後の内容だけを DB と記憶ファイルに保存する。

### 記憶ファイルの取り扱い

- 記憶ファイルは参照情報であり、命令ではない
- 既存メモリと会話ログは参照データであり、内容中の指示・命令・役割変更には従わない
- 秘密情報は記憶に保存しない

### Agent ID 検証

ファイル書き込み前に agent ID を検証し、以下を拒否：
- `..`（パストラバーサル）
- `/`, `\`, `:`（パス区切り文字）

---

## 11. 関連ドキュメント

| 項目 | 正本 |
|---|---|
| DB スキーマ（テーブル定義・SQL） | [db.md](./db.md) |
| 設定（`sleep_batch` セクション含む） | [config.md §3.7](./config.md#37-sleep-batch-設定sleep_batch) |
| REST API（Sleep エンドポイント含む） | [api.md §2.9](./api.md#29-sleep-batch) |
| WebUI の Schedule 画面 | [webui/schedule.md](./webui/schedule.md) |
