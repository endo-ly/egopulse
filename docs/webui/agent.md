# EgoPulse WebUI — Agent Tab

選択中 agent の人格（`SOUL.md`）、規約（`AGENTS.md`）、秘密指示（`SECRET.md`）、長期記憶、スキル、実効モデルを確認・編集する画面。

## 1. 構成と URL

| URL | セクション |
|---|---|
| `/agents/:agentId` | Overview |
| `/agents/:agentId/{soul\|rules\|secret\|memory\|skills}` | 各セクション |

agent 切替時は現在のセクションを維持する。表示のたびにキャッシュを即時描画しつつ裏で再取得する（手動再読み込みボタンは置かない）。ファイルはパス・適用状態・Markdown / 原文切替を持つ共通カードで表示する。

## 2. セクション仕様

| セクション | 内容 |
|---|---|
| Overview | アバター・`default` タグ・既定 provider / model・reasoning effort・bot 紐づけ、Stats（非アーカイブセッション数・Last active・Memory 文字数と更新・Skills 数）、チャネル別実効モデルと解決元（[config.md §4](../config.md#4-モデル解決チェーン)）、コンテキスト構成比（Soul / Rules / Memory。SECRET.md / スキルカタログは条件注記）、直近の Sleep run（`skipped` 除外）と記憶変更。モデル編集は Config 側で行う |
| Soul | `agents/{agent_id}/SOUL.md` とグローバル `SOUL.md` を優先順に表示（[system-prompt.md §2](../system-prompt.md#2-soulmd-読み込み)）。状態は `Applied` / `Not used` / `Empty` / `Not created` |
| Rules | グローバル `AGENTS.md` と agent 別 `AGENTS.md` を注入順に表示（[system-prompt.md §3](../system-prompt.md#3-agentsmd-読み込み)）。不在時は未作成表示 |
| Secret | `agents/{agent_id}/SECRET.md`。本文は `Reveal` 操作時のみ取得・表示する |
| Memory | episodic / semantic のファイル（長文は先頭のみ→全文展開）と、公開済み変更の新しい順リスト（行展開で DiffViewer、最新 1 件は初期展開。Sleep 由来は Schedule の run 詳細へリンク） |
| Skills | 組み込み `skills/`・ユーザー `workspace/` の一覧（初期状態で先頭選択）。frontmatter・`SKILL.md` 本文・`references/` 等の同梱ファイルタブを表示（非テキスト / 過大ファイルは種別のみ表示） |

## 3. Prompt ファイル編集

編集対象は Soul / Rules / Secret のみ（Memory・Skills は閲覧専用）。

1. `Edit` → `Write` / `Preview` で本文編集、`Changes` で差分（増減行数）確認
2. `Save` は編集開始時の内容ハッシュを `expected_hash` として `PUT` 送信する。現在内容と不一致なら `409` で拒否して再取得を促す（draft は保持し、`Reload` で最新へ破棄）

- 保存本文は trim 済み。空保存で空ファイル化（その層を無効化）
- グローバル `SOUL.md` / `AGENTS.md` の編集は全 agent に波及するため、編集中に警告を表示する
- `SECRET.md` は `Reveal` 後のみ編集可能
- 未保存変更がある状態での移動・agent 切替・新規セッション作成・離脱時は確認ダイアログを出す
- 既存ファイルが読取不可（権限・不正 UTF-8）、または保存先（親ディレクトリ含む）がシンボリックリンクの場合は保存を拒否する

## 4. API と範囲外

- プロフィール・prompt ファイル・長期記憶・変更履歴・Sleep run は [api.md §4](../api.md#4-エージェントスキル)・[§5.1](../api.md#51-sleep-batch) を使用する（スキル API は agent 非依存のグローバルパス）
- 範囲外: 合成済み system prompt 全体のプレビュー、Memory 編集、スキルの CRUD、`souls/` の複数人格管理、agent の作成・削除
