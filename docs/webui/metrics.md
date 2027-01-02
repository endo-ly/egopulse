# EgoPulse WebUI — Metrics Tab

ランタイム全体の健全性、トークン利用、失敗傾向を一画面で監視するグローバル画面。

## 1. 構成とフィルタ

- セクションは Health / Usage / Reliability / Agents の 4 領域（Sidebar 文脈領域に各 1 行要約を表示）
- フィルタは期間（`24h` / `7d` / `30d`、既定 `7d`）と agent。URL query（`/metrics?range=30d&agent=lyre`、既定値は省略）で保持する
- フィルタが効くのは Usage と Reliability のみ。Health は現在値、Agents は比較のため常に全 agent を表示する
- 系列色は agent が Sidebar 順、用途が固定順（フィルタで減っても不変）。9 番目以降の agent は `Other` 色

## 2. セクション定義

| セクション | 内容・KPI 定義 |
|---|---|
| Health | 異常なしは `All systems normal`、異常時は件数と一覧（右に Version / Uptime / Running turns）。下段に Channels / MCP servers / Runtime。`danger`: critical task failure・DB 不良・チャネル `failed`・MCP 接続失敗。`warning`: shutdown 中・入力受付停止・bash 隔離なし |
| Usage | KPI（Tokens 前期間比 / LLM calls / Cache hit / Per call）、積み上げ棒グラフ（`24h` は UTC 時単位、`7d`/`30d` は `Config.timezone` 日単位、`By agent` / `By use` 切替）、用途別割合（Conversation / Pulse / Sleep / Compaction）、provider・model 別、Pulse intention 別（未帰属は `Unattributed`） |
| Reliability | KPI（Turns / Turn failures / Turn duration / Tool failures / Pulse & Sleep 失敗数）、`error_kind` 別内訳、失敗 tool 上位 10 件（展開で全件）、Recent failures 最新 20 件（turn → Chat、run → Agent の Activity 詳細へ遷移） |
| Agents | 全 agent の Turns / Tokens（割合バー）/ Failures / Pulse / Last sleep（`skipped` 除外）/ Last active（期間非依存）。行クリックで Agent 画面へ遷移 |

主な KPI 計算ルール:

- **Cache hit**: cached tokens を報告した呼び出しの入力に対する割合（報告なしは `—`）
- **Per call**: Sleep を除く呼び出しあたりの平均入力（`by_model` の `input_tokens ÷ llm_calls`）
- **Turn failures**: `failed` + `uncertain` の割合
- **Turn duration**: 完了 turn の中央値と 95 パーセンタイル

## 3. データソースと制約

| セクション | API | ポーリング |
|---|---|---|
| Health | `GET /api/status` | 可視時 10 秒 |
| Usage / Reliability / Agents | `GET /api/metrics?range=&agent=` | 可視時 60 秒 |

集計仕様は [api.md §7.4](../api.md#74-メトリクス)。UI が前提とする制約:

- Sleep のトークンは `llm_usage_logs` ではなく `sleep_runs` から取得する（Per call が Sleep を除く理由）
- Pulse intention 別の帰属は、同一 agent の `pulse_runs` 時間窓 `[started_at, finished_at]` が重ならない前提に基づく
- Secret スコープ（`secret.db`）は集計しない
- 範囲外: ログストリーミング、アラート設定、メトリクス export、Health の WS プッシュ
