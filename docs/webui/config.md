# EgoPulse WebUI — Config Tab

ランタイム設定（`~/.egopulse/egopulse.config.yaml`）を 1 ページで確認し、再起動不要な項目をその場で編集するグローバル画面。

## 1. 構成とセクション

Header に設定ファイルパスと `revision` を表示し、上部 sticky バーと Sidebar の両方をスクロール追従目次とする。URL（`/config` / `/config/:section`）は初期スクロール先を表す。

| セクション | 内容 | 編集 |
|---|---|---|
| General | 既定 agent / provider / model、timezone、履歴・compaction。Process（log level・state directory）は再起動必須 | Defaults カード |
| Agents | agent ごとの実効モデル・解決元・reasoning effort・bot 紐づけ・channel profiles・声 | agent ごと（名前・provider・model・reasoning effort・bots・声） |
| Providers | base URL・API key 状態・default model・models・追加ヘッダ名・利用 agent | provider ごと（名前・base URL・models・default model・API key Replace / Remove） |
| Speech | 音声合成の全体設定と TTS provider（kind・接続先・利用 agent） | 全体設定カード（有効化・default provider・上限）、TTS provider の追加・編集・削除 |
| Channels | Web / Discord / Telegram / Voice の状態と許可チャネル | — |
| Sleep | 実行時刻・対象 agent・実効モデル・reasoning effort・retry | Sleep batch カード |
| Pulse | `tick_interval`（agent 別定義は Agent の Pulse 側） | Scheduler カード |
| Webhooks | receiver ごとの配送先・agent・token 状態 | — |
| Backup / Web Fetch | 設定値一覧 | —（再起動必須） |
| MCP | サーバー定義・接続状態・探索順 | — |
| YAML file | マスク済み YAML（既定折りたたみ、`Show file` 展開時のみ取得） | — |

編集不可項目の変更方法（YAML 編集＋再起動など）はセクション/カード単位で 1 回だけ示す。注意が必要な状態（API key 未設定・MCP 接続失敗・Backup 無効）はセクションバーにもドット表示する。

## 2. 値の表示規則

- 環境変数上書きは `env NAME` タグ、既定値一致は `default` タグ、未指定継承は解決後の値＋解決元の 2 行表示
- 秘密（API key / token）は値そのものを返さず、設定元のみ表示する

| 秘密の由来 | 表示 |
|---|---|
| `.env` | `Set from {VARIABLE} in .env` |
| プロセス環境変数 | `Set from {VARIABLE} in the process environment`（読み取り専用） |
| `exec` | `Set from a command` |
| YAML 直書き | `Set written in the YAML file` |
| token の環境変数上書き | `Set from the {VARIABLE} environment variable` |
| 未設定 / 不要 | `Not set` / `Not needed` |

秘密値本体、`exec` コマンド文字列、追加ヘッダ値、MCP の `args`・env/header 値・endpoint のパスと query は API から返さない。

## 3. 編集と競合制御

1. カードの `Edit` でフォーム化（同時編集は 1 カードのみ。スクロール移動ではフォームを閉じない）
2. フォーム下に変更差分を常時表示（変更なしで Save 無効）
3. `Save` は変更フィールドのみを `expected_fingerprint` 付きで `PATCH` 送信する。更新はすべてランタイム設定インターフェース経由（[config.md §8](../config.md#8-設定の反映再起動要否秘匿フィールド)）

| 状況 | 振る舞い |
|---|---|
| 編集中の外部変更 / `409 config_conflict` | 未編集フィールドは最新へ追従し、競合フィールドには `Also changed elsewhere; saving replaces it` を表示（下書き維持） |
| `400` | サーバーエラーをフォーム上部へ表示 |
| 未保存変更あり | 画面/agent 切替・履歴移動・ページ離脱時に確認ダイアログ |

- **API key 操作**: 新しい値は `.env` に保存され YAML には SecretRef が記録される。プロセス環境変数由来は変更不可、必須 provider では Remove 無効（Replace を使用）。複数 provider で共有された SecretRef を Replace するとその provider 専用の `.env` 参照へ分離され、Remove 時は他参照が残っていれば `.env` の変数を残す

- **声**: `None` / `File` / `Preset` を選ぶ。`File` は声ディレクトリのファイルを候補に示し、ファイルがない場合は警告する
- **音声合成**: 無効化は provider 定義ごと削除する。agent が参照している TTS provider は削除できず、参照がある間は無効化もできない

## 4. データソースと範囲外

| 用途 | API | ポーリング |
|---|---|---|
| 構造化設定 | `GET /api/config` | 可視時 10 秒 |
| YAML ビュー | `GET /api/config/yaml` | `Show file` 時・`revision` 変化時 |
| MCP 定義 / 接続状態 | `GET /api/config/mcp` / `GET /api/status` | 表示時 / 10 秒 |
| 更新 | `PATCH /api/config/{general,sleep,pulse}`、`PATCH /api/config/speech/tts`、`PATCH /api/config/{agents,providers}/{id}` | — |

API 詳細は [api.md §6](../api.md#6-設定)。

- 範囲外: agent / LLM provider の追加削除、声ファイルのアップロード、channel profiles・model メタデータ・Channels・Webhooks・MCP 定義の編集、`.env` 閲覧、設定バックアップ閲覧・復元、import / export
