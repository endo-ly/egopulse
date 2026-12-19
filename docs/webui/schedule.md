# EgoPulse WebUI — Schedule Tab

選択中 agent の Pulse と Sleep について、実行監視・設定確認・Pulse intention 編集を行う画面。

## 1. 構成と URL

| 区画 | 役割 | Sidebar 2 行目要約 |
|---|---|---|
| Activity | 問題の要約・Upcoming・History と run 詳細 | `{n} needs attention` / `PULSE.yaml error` / `Next: {時刻}` / `Nothing scheduled` |
| Pulse | agent 設定と intention 定義・編集 | `{有効} of {総数} active` / `Off` / `PULSE.yaml error` |
| Sleep | 次回チェックと実行見込み | 次回時刻 / `Manual only` / `Not scheduled` |

| URL | 状態 |
|---|---|
| `/agents/:agentId/schedule` | Activity |
| `/agents/:agentId/schedule/runs/{pulse\|sleep}/:runId` | Activity + run 詳細 |
| `/agents/:agentId/schedule/pulse` / `.../:intentionId` | Pulse（省略時は先頭選択） |
| `/agents/:agentId/schedule/sleep` | Sleep |

- agent 切替時は Activity へ戻る。手動再読み込みボタンは持たず、表示時に再取得して以降は可視時 10 秒ポーリングで追従する
- Pulse と Sleep は固有色・アイコンで一貫表示する（Pulse: `accent-2` / 波形、Sleep: `accent` / 月）

## 2. Activity

Timeline と run 詳細を左右に並べる（639px 以下は詳細表示時に Timeline を隠し、`×` で戻る）。

### 問題の要約

最新 run に問題があり、その後の成功 run で解消されていない項目のみ表示する（無効な Pulse / intention は対象外）。

| 対象 | 条件 | 表示 |
|---|---|---|
| Pulse intention | 最新 run が `failed` | `{id} failed on its last firing` |
| Pulse intention | 最新 run が `skipped`（配送先未解決） | `{id} could not deliver its last notification` |
| Sleep | 最新の実処理 run（`skipped` 除外）が `failed` / `partial_failure` | `Sleep failed on its last run` / `Sleep partly failed on its last run` |

`PULSE.yaml` のパース失敗時は、発火停止中である旨とパースエラーを同枠に表示する。

### Upcoming と History

- **Upcoming**: 有効 intention の次回発火（スキャン待ち `Due` は先頭）と Sleep 次回チェックを時刻順に表示。Pulse 次回発火はサーバー判定をそのまま使う（フロントで独自計算しない）。Sleep 行は見込みと `41 of 65 new messages` を示す。各行は Pulse / Sleep 区画への入口。`Now` 区切り線を挟んで History に続く
- **History**: Pulse / Sleep run を新しい順に統合し、ローカル日付ごと（`Today` / `Yesterday` / `Mon, Nov 3`）に区切る。表示は時刻・タイトル（`intention_id` または `Sleep` / `Manual sleep` / `Backfill sleep`）・結果・要約
- **Quiet run**: 報告なしの Pulse と実行見送りの Sleep。同日に 2 件以上連続すれば `{n} quiet runs` に折りたたみ、`Show quiet runs` で全展開する。通知未配信の Pulse `skipped` は quiet に含めない
- **ページング**: 初回 20 件取得し、`Load earlier` で 20 件ずつ遡る（[api.md §5.1](../api.md#51-sleep-batch)）。遡り始めたら一覧を凍結してポーリングを停止する（開いている run 詳細は継続追従）。片方の仕組みに古い run が残っている間、その最古時刻より前は表示しない

## 3. Pulse

- **agent 単位設定**: Status（`On` / `Off`）、Timezone、`default_delivery`
- **一覧と定義**: `PULSE.yaml` 定義順。URL 指定の intention が削除済みの場合は先頭へ置換せず不在メッセージを出す。パース失敗時はエラーのみ表示
- **発火状態（`next.state`）**: `scheduled`（`next {時刻}`）/ `due_now` / `attempted_this_period`（`done for this period`）/ `attempted_once`（`already fired`）/ `no_upcoming`
- **配送先解決表示**: 解決順は intention 固有 → `default_delivery` → 直近会話（サーバー解決結果をそのまま表示）。表示名があれば `{Channel} · {Name}`、なければ設定値またはチャネル名（最終メッセージは使わない）。Web は `chat:{id}`。未解決時は有効 intention で skip 警告、無効 intention で有効化後解決の注記を出す
- **Intention 編集**: Pulse 区画から `pulse` ツールと同じ操作（`add` / `update` / `remove` / `enable` / `disable`）を `POST /api/agents/:agentId/pulse/intentions/...` で呼ぶ。`PULSE.yaml` の直接編集経路は設けない（[pulse.md §2](../pulse.md#2-ファイル責務と操作)）

## 4. Sleep

- **Next check**: 次回試行時刻。無効時は手動実行のみ、対象外時は未スケジュールである旨を示す
- **Decision**: scheduled 時は `Expected to run` / `Likely to skip`、それ以外は手動見込み（`Manual run would proceed` / `Manual run would skip`）
- **Messages**: 閾値（既定 64 を超える 65 件目で実行）に対する新規メッセージ数メーター

## 5. Run 詳細と DiffViewer

### Pulse run

- 見出しは `intention_id`（`PULSE.yaml` 残存時は Pulse 区画へのリンク）、メタ行に結果・開始時刻・所要時間
- 本文は結果（`notify` は Markdown 本文 / `silent` / `failed` / `skipped` + 理由）、配送先と `Open in Chat`、run 開始時点の `attention_snapshot`（未記録なら `Not recorded for this run.`）
- Activation 中のツール実行は Chat タブの Pulse trace で確認し、Capsule 内部は表示しない

### Sleep run

- 上段左に Run summary（status・Tokens・Sessions・Started・Took・Run ID 先頭 6 桁）、上段右に Pipeline（Event extraction → Episodic update → Semantic update。失敗ステップはエラー全文）
- 下段全幅に Memory changes（公開済み `success` / `partial_failure` のみ。変更ファイル別チップで DiffViewer 表示。変更なしは `Memory was left unchanged.`）
- 例外: 見送り run は `Did not run: {理由}.` で Pipeline 非表示、ステップ未実行失敗は run エラー表示、`running` 中の未公開 snapshot は非表示

### DiffViewer

Agent タブの Memory と共用する行レベル diff コンポーネント。

- split / unified の 2 モード（既定は `>= 1024px` で split、`<= 1023px` で unified。手動切替を優先）
- 最大高さ 60vh スクロール。500 行超は先頭 500 行のみ表示し `Show all {n} lines` で展開

## 6. データソースと範囲外

- API は [api.md §5.1](../api.md#51-sleep-batch)・[§5.2](../api.md#52-pulse)。問題の要約の Sleep 最新 run は `GET /api/sleep/runs?agent_id=&status=running,success,partial_failure,failed&limit=1` を使用する
- `sleep_runs` には閾値以下スキップ・会話中見送りも理由付き `skipped` として記録され（[sleep.md](../sleep.md)）、`pulse_runs.attention_snapshot` に開始時点の attention が保存される（[pulse.md §8](../pulse.md#8-pulse_runs)）
- 範囲外: Pulse / Sleep の手動実行・再実行・強制 skip、集計（Metrics 側）、LLM プロンプト / Capsule 内部表示、カレンダー表示
