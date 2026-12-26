# EgoPulse WebUI — Agent Tab

選択中 agent の人格（`SOUL.md`）、規約（`AGENTS.md`）、秘密指示（`SECRET.md`）、長期記憶と次回 Sleep 見込み、スキル、実効モデル、自律動作（Activity / Pulse）を確認・編集する画面。

## 1. 構成と URL

Sidebar の Context Section は `Overview`、`Context`（Soul / Rules / Secret / Memory / Skills）、`Autonomy`（Activity / Pulse）で構成する。

| URL | セクション |
|---|---|
| `/agents/:agentId` | Overview |
| `/agents/:agentId/{soul\|rules\|secret\|memory\|skills}` | Context 各セクション |
| `/agents/:agentId/activity` | Activity |
| `/agents/:agentId/activity/runs/{pulse\|sleep}/:runId` | Activity + run 詳細 |
| `/agents/:agentId/pulse` / `/agents/:agentId/pulse/:intentionId` | Pulse（省略時は先頭選択） |

- agent 切替時は現在のセクションを維持する（`activity/runs/...` と `pulse/:intentionId` の詳細選択のみ親一覧へ戻す）
- キャッシュを即時描画しつつ裏で再取得し、可視時 10 秒ポーリングは `Activity` 表示中のみ行う（他セクションは共有キャッシュから反映する）
- `Agent` ナビタブ、`Overview`、`Activity`、`Pulse` には `PULSE.yaml` パースエラーや直近失敗がある場合に異常ドットを表示する
- ファイルはパス・適用状態・コピー・Markdown / 原文切替を持つ共通カードで表示する（長文本文は読み幅 `720px` に収め、表・コード・図などはカード幅いっぱいを使う）
- Pulse と Sleep は固有色・アイコンで一貫表示する（Pulse: 紫 / 波形、Sleep: シアン / 月）

## 2. セクション仕様

| セクション | 内容 | Sidebar 2 行目要約 |
|---|---|---|
| Overview | 問題バナー（該当条件があるときのみ最上部）、アバター（クリックで画像のアップロード・トリミング・削除。[api.md §4.2](../api.md#42-アバター)）・`Default` タグ・既定 provider / model・reasoning effort・bot 紐づけ、Stats（非アーカイブセッション数・Last active・Memory 文字数と Sleep 進捗・Skills 数）、チャネル別実効モデルと解決元（[config.md §4](../config.md#4-モデル解決チェーン)。`Edit in Config` で `/config/agents` へ遷移）、コンテキスト構成比（Soul / Rules / Memory。SECRET.md / スキルカタログは条件注記）、`Up next`（直近最大 3 件、Pulse → Pulse / Sleep → Memory）、`Recent activity`（報告ありの Pulse run・`skipped` 除外の Sleep run・記憶変更を統合して最新 5 件） | 既定モデル名 |
| Soul | `agents/{agent_id}/SOUL.md` とグローバル `SOUL.md` を優先順に表示（[system-prompt.md §2](../system-prompt.md#2-soulmd-読み込み)）。状態は `Applied` / `Not used` / `Empty` / `Not created` | 適用パス / `Not set` |
| Rules | グローバル `AGENTS.md` と agent 別 `AGENTS.md` を注入順に表示（[system-prompt.md §3](../system-prompt.md#3-agentsmd-読み込み)）。不在時は未作成表示 | `N AGENTS.md` / `None` |
| Secret | `agents/{agent_id}/SECRET.md`。本文は `Reveal` 操作時のみ取得・表示し、`Hide` で再非表示できる | `Secret-scope turns only` / `Not created` |
| Memory | 上部に `Next sleep`（次回チェック時刻・実行見込み・新規メッセージ数メーター・`View sleep runs` リンク）、中段に episodic / semantic ファイル（長文は先頭のみ→`Show all (N lines)` で全文展開）、下段に公開済み変更の新しい順リスト（行展開で DiffViewer、最新 1 件は初期展開、相対時刻表示でフル日時は tooltip。Sleep 由来は同タブ内 Activity の run 詳細へリンク） | 文字数（スケジュール有効時は `· Sleep X/Y`） |
| Skills | 組み込み `skills/`・ユーザー `workspace/` の一覧（初期状態で先頭選択）。frontmatter・`SKILL.md` 本文・`references/` 等の同梱ファイルタブを表示（非テキスト / 過大ファイルは種別のみ表示） | `{n} available` |
| Activity | 問題の要約・Upcoming・History（種別フィルタ・`Show quiet runs`・過去閲覧中の一時停止バナー）と run 詳細の 2 ペイン（639px 以下は詳細表示時に Timeline を隠し、`×` で戻る） | `{n} needs attention` / `PULSE.yaml error` / `Next: {時刻}` / `Nothing scheduled` |
| Pulse | agent 単位設定（Status / Timezone / `default_delivery`）と `PULSE.yaml` 定義順の intention 一覧・詳細（直近 `recent_runs` の `Recent firings` から同タブ内 Activity の run 詳細へ遷移） | `{有効} of {総数} active` / `Off` / `PULSE.yaml error` |

## 3. Prompt ファイル編集

編集対象は Soul / Rules / Secret のみ（Memory・Skills・Pulse は閲覧専用）。

1. `Edit` → `Write` / `Preview` で本文編集（本文量に応じて入力欄が自動伸縮し、`Save` / `Cancel` バーは下端に sticky 追従。`Tab` / `Shift+Tab` で 2 スペースインデント、`Cmd/Ctrl+S` で `Write` / `Preview` いずれからも保存可能）、`Changes` で trim 後の差分（増減行数）確認
2. `Save` は編集開始時の内容ハッシュを `expected_hash` として `PUT` 送信し、成功時にトーストを表示する。現在内容と不一致なら `409` で拒否して再取得を促す（draft は保持し、`Reload` で最新へ破棄）

- 保存本文は trim 済み。`draft.trim() === original.trim()` のときは変更なし扱いで `Save` を無効化し、空保存で空ファイル化（その層を無効化）する際は注意書きを表示する
- グローバル `SOUL.md` / `AGENTS.md` の編集は全 agent に波及するため、編集中に警告を表示する
- `SECRET.md` は `Reveal` 後のみ編集可能（非編集時は `Hide` で再非表示可能）
- 未保存変更がある状態での移動・agent 切替・新規セッション作成・離脱時は確認ダイアログを出す
- 既存ファイルが読取不可（権限・不正 UTF-8）、または保存先（親ディレクトリ含む）がシンボリックリンクの場合は保存を拒否する

## 4. Activity・Pulse・Next sleep 詳細

### 問題の要約

最新 run に問題があり、その後の成功 run で解消されていない項目のみを `Overview` と `Activity` で共通表示する（無効な Pulse / intention は対象外）。

| 対象 | 条件 | 表示 |
|---|---|---|
| Pulse intention | 最新 run が `failed` | `{id} failed on its last firing` |
| Pulse intention | 最新 run が `skipped`（配送先未解決） | `{id} could not deliver its last notification` |
| Sleep | 最新の実処理 run（`skipped` 除外）が `failed` / `partial_failure` | `Sleep failed on its last run` / `Sleep partly failed on its last run` |

`PULSE.yaml` のパース失敗時は、対象パス（`agents/{agent_id}/PULSE.yaml`）、発火停止中である旨、パースエラーを同枠に表示する。

### Upcoming と History

- **Upcoming**: 有効 intention の次回発火（スキャン待ち `Due` は先頭）と Sleep 次回チェックを時刻順に表示。Pulse 次回発火はサーバー判定をそのまま使う。Sleep 行は見込みと `41 of 65 new messages` を示し、クリックで `Memory` を開く。Pulse 行は `Pulse` の該当 intention を開く。`Now` 区切り線を挟んで History に続く
- **History**: Pulse / Sleep run を新しい順に統合し、ローカル日付ごと（`Today` / `Yesterday` / `Mon, Nov 3`）に区切る。`All` / `Pulse` / `Sleep` / `Issues` フィルタで絞り込める
- **Quiet run**: 報告なしの Pulse と実行見送りの Sleep。同日に 2 件以上連続すれば `{n} quiet runs` に折りたたみ、`Show quiet runs` で全展開する。通知未配信の Pulse `skipped` は quiet に含めない
- **ページング**: 初回 20 件取得し、`Load earlier` で 20 件ずつ遡る（[api.md §5.1](../api.md#51-sleep-batch)）。遡り始めたら一覧を凍結してポーリングを停止し、一時停止バナーと `Back to latest` ボタンを表示する（開いている run 詳細は継続追従）。片方の仕組みに古い run が残っている間、その最古時刻より前は表示しない

### Pulse

- **発火状態（`next.state`）**: `scheduled`（`next {時刻}`）/ `due_now` / `attempted_this_period`（`done for this period`）/ `attempted_once`（`already fired`）/ `no_upcoming`
- **配送先解決表示**: 解決順は intention 固有 → `default_delivery` → 直近会話（サーバー解決結果をそのまま表示）。表示名があれば `{Channel} · {Name}`、なければ設定値またはチャネル名。Web は `chat:{id}`。未解決時は有効 intention で skip 警告、無効 intention で有効化後解決の注記を出す
- URL 指定の intention が削除済みの場合は先頭へ置換せず不在メッセージを出す

### Next sleep（Memory 上部）

- **Next check**: 次回試行時刻。無効時は手動実行のみ、対象外時は未スケジュールである旨を示す
- **Decision**: scheduled 時は `Expected to run` / `Likely to skip`、それ以外は手動見込み（`Manual run would proceed` / `Manual run would skip`）
- **Messages**: 閾値（既定 64 を超える 65 件目で実行）に対する新規メッセージ数メーター

### Run 詳細と DiffViewer

- **Pulse run**: 見出しは `intention_id`（`PULSE.yaml` 残存時は Pulse 区画へのリンク）、結果・開始時刻・所要時間・本文（`notify` は Markdown / `silent` / `failed` / `skipped` + 理由）、配送先と `Open in Chat`、run 開始時点の `attention_snapshot`
- **Sleep run**: 上段左に Run summary、上段右に Pipeline（Event extraction → Episodic update → Semantic update）、下段全幅に Memory changes（変更ファイル別チップで DiffViewer 表示）。見送り run は `Did not run: {理由}.` で Pipeline 非表示、`running` 中の未公開 snapshot は非表示
- **DiffViewer**: `Memory` と `Sleep run` で共用。split / unified の 2 モード（既定は `>= 1024px` で split、`<= 1023px` で unified）、最大高さ 60vh スクロール、500 行超は先頭 500 行のみ表示して展開可能

## 5. API と範囲外

- API は [api.md §4](../api.md#4-エージェントスキル)・[§5.1](../api.md#51-sleep-batch)・[§5.2](../api.md#52-pulse) を使用する（スキル API は agent 非依存のグローバルパス）
- 範囲外: 合成済み system prompt 全体のプレビュー、Memory 編集、スキルの CRUD、`souls/` の複数人格管理、agent の作成・削除、Pulse intention の WebUI 編集、Pulse / Sleep の手動実行・再実行・強制 skip、集計（Metrics 側）、LLM プロンプト / Capsule 内部表示、カレンダー表示
