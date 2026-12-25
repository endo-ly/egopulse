# EgoPulse WebUI — Config Tab

ランタイム設定（`~/.egopulse/egopulse.config.yaml`）とこのデバイスの通知購読状態を 1 ページで確認し、再起動不要な項目をその場で編集するグローバル画面。

## 1. 構成とセクション

Header に設定ファイルパスと `revision` を表示し、上部 sticky バーと Sidebar の両方をスクロール追従目次とする。URL（`/config` / `/config/:section`）は初期スクロール先を表す。

| セクション | 内容 | 編集 |
|---|---|---|
| General | 既定 agent / provider / model、timezone、履歴・compaction。Process（log level・state directory）は再起動必須 | Defaults カード |
| Agents | agent ごとの実効モデル・解決元・reasoning effort・bot 紐づけ・channel profiles・声 | agent ごと（名前・provider・model・reasoning effort・bots・声） |
| Providers | base URL・API key 状態・default model・models・追加ヘッダ名・利用 agent | provider ごと（名前・base URL・models・default model・API key Replace / Remove） |
| Speech | 音声合成の全体設定と TTS provider（kind・接続先・利用 agent） | 全体設定カード（有効化・default provider・上限）、TTS provider の追加・編集・削除 |
| Channels | Web / Discord / Telegram / Voice の状態と許可チャネル | — |
| Notifications | このデバイスの通知購読状態・種別可否・プレビュー・テスト通知・全デバイス解除 | このデバイスの有効化・無効化・設定、全デバイス解除 |
| Sleep | 実行時刻・対象 agent・実効モデル・reasoning effort・retry | Sleep batch カード |
| Pulse | `tick_interval`（agent 別定義は Agent の Pulse 側） | Scheduler カード |
| Webhooks | receiver ごとの配送先・agent・token 状態 | — |
| Backup / Web Fetch | 設定値一覧 | —（再起動必須） |
| MCP | サーバー定義・接続状態・探索順 | — |
| YAML file | マスク済み YAML（既定折りたたみ、`Show file` 展開時のみ取得） | — |

編集不可項目の変更方法（YAML 編集＋再起動など）はセクション/カード単位で 1 回だけ示す。注意が必要な状態（API key 未設定・MCP 接続失敗・Backup 無効・通知の利用不可 / 権限拒否 / 同期失敗）はセクションバーにもドット表示する。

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
- **音声合成**: 無効化は provider 定義ごと削除する。agent が使用中の TTS provider がある間は、その削除も無効化もできない

## 4. デバイス通知

ランタイム設定（YAML）ではなく、このブラウザ環境の購読状態を扱う。設定の正本はサーバーにあり、未購読時は種別可否やプレビューを編集できない。

| 状態 | 表示と操作 |
|---|---|
| 確認中・処理中 | 確認中・処理中の表示を出し、操作を無効化する |
| 利用不可 | セキュア接続でない、またはブラウザが Service Worker / Web Push / 通知に対応していない理由を表示する。モバイルではホーム画面へ追加して開くよう案内する |
| 未購読 | 権限が未決定または許可済みのとき `Enable notifications` を表示する |
| 権限拒否 | ブラウザ設定で許可して再読み込みする手順を表示し、有効化ボタンは出さない |
| 有効 | `Turn completed` / `Turn failed` / `Pulse` / `Show preview` の切り替え、`Send test notification`、`Turn off notifications` を操作できる |
| 同期失敗 | 失敗内容を表示し、`Try again` で同じ操作を再実行できる。ローカル購読がある場合は `Turn off notifications` で無効化できる |

- 起動時に端末の購読状態をサーバーへ照合する。ローカル購読がなければ未購読とし、新規購読は自動作成しない。端末に購読が残っていてもサーバー側に登録がなければ購読を解除して未購読へ戻す
- 有効化はユーザー操作を起点にのみ行い、起動直後に権限ダイアログを出さない
- テスト送信や設定更新でサーバー側に購読が存在しないと判明した場合、および端末側の購読が失効していた場合は、ローカル購読を解除して未購読へ戻す。購読が交換されていた場合は次回起動時に新しい購読へ切り替える
- サーバーの通知鍵が作り直された場合、端末側の購読も作り直され、種別可否とプレビューは既定値（種別すべて有効・プレビュー無効）に戻る
- 無効化はこの端末の購読解除を先行し、サーバー側の削除を試みる。サーバーと通信できなくてもローカル無効化は完了する
- 種別可否とプレビューはデバイスごとに保存する。プレビュー無効時は種別ごとの固定文を本文に使い、有効時はメッセージ冒頭の抜粋を使う
- `Turn off all devices` は購読状態にかかわらず常に表示し、この端末のローカル購読も解除する
- ロック画面への表示可否はデバイス設定に依存し、プレビューは既定で無効である旨をセクション内に示す

## 5. データソースと範囲外

| 用途 | API | ポーリング |
|---|---|---|
| 構造化設定 | `GET /api/config` | 可視時 10 秒 |
| YAML ビュー | `GET /api/config/yaml` | `Show file` 時・`revision` 変化時 |
| MCP 定義 / 接続状態 | `GET /api/config/mcp` / `GET /api/status` | 表示時 / 10 秒 |
| デバイス通知 | `/api/push/*` | 起動時・操作時 |
| 更新 | `PATCH /api/config/{general,sleep,pulse}`、`PATCH /api/config/speech/tts`、`PATCH /api/config/{agents,providers}/{id}` | — |

API 詳細は [api.md §6](../api.md#6-設定)。

- 範囲外: agent / LLM provider の追加削除、声ファイルのアップロード、channel profiles・model メタデータ・Channels・Webhooks・MCP 定義の編集、`.env` 閲覧、設定バックアップ閲覧・復元、import / export
