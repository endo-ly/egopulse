# EgoPulse WebUI — Overview

WebUI は単一ブラウザセッションから agent との対話、人格・記憶・スキルの管理、自律動作の監査、ランタイム全体の監視と設定を行う運転席である。

## 1. 設計原則

| 原則 | 内容 |
|---|---|
| Agent-First | agent 画面は Sidebar で選択中の agent を文脈にし、agent に従属しない監視・設定だけをグローバル画面に分ける |
| Observe, then Act | 他チャネル（Discord / Telegram / CLI / TUI / Voice）の会話は観測専用で、書き込めるのは Web 起源のセッションのみ。ファイル・設定編集は楽観的同時実行制御と差分確認を経る |
| URL as Source of Truth | 選択 agent・画面・セクション・セッション・run を URL に持ち、in-memory state はドラフトや開閉状態など一時状態に限る |
| Streaming First | LLM 応答・ツール実行・Pulse / Sleep の進行は完了を待たず UI へ反映する |

## 2. 画面構成とレイアウト

### 画面一覧

| 区分 | 画面 | 役割 |
|---|---|---|
| agent | **Chat** | Web セッションの対話と他チャネルセッションの観測 |
| agent | **Agent** | 人格・規約・秘密指示・長期記憶（次回 Sleep 見込み含む）・スキル・実効モデル・自律動作（Activity / Pulse）の確認と編集 |
| global | **Metrics** | ランタイムの健全性と agent 別の利用・信頼性の推移 |
| global | **Config** | 全設定の確認と、再起動不要な項目のその場編集 |

agent 画面は Sidebar の選択 agent を対象とし、agent を切り替えても画面を維持する（run ID・intention ID など agent 固有の詳細選択のみ親一覧へ戻す）。グローバル画面で agent を選ぶと、その agent の Agent 画面へ遷移する。

### Sidebar と Context Section

Desktop は Sidebar と Main の 2 領域、Mobile（`< 640px`）は全画面の Main と Sidebar overlay で構成する。Mobile では左上に浮かぶメニューボタンか右スワイプで Sidebar を開き、接続に異常があるときはボタンにドットを付ける。

| 領域 | 契約 |
|---|---|
| Brand Row | 左に製品名、右端に検索ボタン（Command Palette）と collapse ボタン |
| Nav | agent 画面（Chat / Agent）を横並びの切替で示し、3 つ以上ではアイコンの下にラベルを置く。現在位置を `aria-current="page"` で示し、Agent タブに異常ドットを表示する |
| Agents | 設定済み全 agent（`/api/agents`）。アバター（画像または頭文字）と名前を並べ、選択中を強調し、既定 agent に `Default` を添える。右端のドットは未読セッションがあることを示す |
| Context Section | 表示中の画面に応じて切り替わる。Chat は Sessions、Agent は Overview / Context / Autonomy の各セクション一覧（名前 + 実効値の 1 行要約）、グローバル画面は各セクション一覧 |
| Footer | 左に WS 接続状態（`Connected` / `Reconnecting` / `Offline`）、右にグローバル画面（Metrics / Config） |
| Collapse | Desktop で 48px の icon-only 幅に縮小可能。状態は `?sidebar=collapsed` で保持 |

Chat 画面の Context Section（Sessions）:

- 選択 agent のセッションを `Pinned` / `Active` / `Archived`（折りたたみ）に分け、サーバー返却順（ピン留め → 最終更新降順）で並べる
- 各行は channel アイコン + 表示名 + 最終メッセージ 1 行（未読は太字 + 右端のドット）。行末の `⋯` / 右クリックで Rename / Pin / Archive / Copy session ID
- ヘッダーに channel フィルタと New Session（`+`）。フィルタの選択肢は選択 agent のセッションがある channel だけで、2 つ以上あるときに表示する。絞り込み中はボタンに channel 名を示す
- New Session は任意名で draft セッションを作成して Chat へ遷移し、初回送信の ACK 時に chat レコードと名前を永続化する

### レスポンシブと状態表示

Agent / Metrics / Config の本文は同じ中央の列（最大 `1040px`）に置き、画面を切り替えても見出しと本文の左右端を動かさない。Chat は返答と入力欄を同じ列（最大 `850px`）に置き、自分の発言は画面の右端に寄せる。文章の折り返し幅はチャットの返答も Agent の文書も `720px` で、Command Palette の幅もこれに揃える。

| 幅 | Sidebar | 2 ペイン画面（Activity 等） | DiffViewer 既定 |
|---|---|---|---|
| `< 640px`（`sm`） | overlay（メニューボタン・左右スワイプで開閉。開閉は URL 非保持） | 1 ペイン（詳細時は全画面） | unified |
| `640–1023px`（`md`） | 常時表示 | 1 ペイン | unified |
| `>= 1024px`（`lg`） | 常時表示（collapse 可） | 一覧 + 詳細の 2 ペイン | split |

- ロード表示は共通パターンに従う: 初回は中央 spinner、再取得は既存内容を維持して小 spinner、失敗は EmptyState + Retry、空は次アクション付きの EmptyState

## 3. URL 構造

| 画面 | URL | スコープ |
|---|---|---|
| Chat | `/agents/:agentId/chat`、`/agents/:agentId/chat/s/:sessionKey` | agent |
| Agent | `/agents/:agentId`（Overview）、`/agents/:agentId/{soul\|rules\|secret\|memory\|skills}`、`/agents/:agentId/activity`、`/agents/:agentId/activity/runs/{pulse\|sleep}/:runId`、`/agents/:agentId/pulse`、`/agents/:agentId/pulse/:intentionId` | agent |
| Metrics | `/metrics`（`?range=&agent=`、既定値は省略） | global |
| Config | `/config`（General）、`/config/:section` | global |

`/` は既定 agent の Chat を開く。Config は 1 ページ構成で、`:section` は初期表示時のスクロール先を表す（スクロール操作だけでは URL を書き換えない）。

## 4. トランスポートと状態管理

### 通信と認証

| 経路 | 役割 |
|---|---|
| WebSocket (`/ws`) | チャット送信・ストリーミング応答・ツール実行・セッション更新・Pulse / Sleep の開始終了 |
| REST (`/api/*`) | 一覧・詳細・集計の取得、およびストリーミングを伴わない更新（設定・ファイル編集） |

`/api/*` と `/ws` は `channels.web.auth_token` の Bearer 認証を要求する。未設定時、HTTP 401、または WS `unauthorized` 受信時は AuthModal を表示する。API の詳細は [api.md](../api.md)。

### 状態層とキャッシュ無効化

| 分類 | 保持場所 | 主なデータ |
|---|---|---|
| URL State | URL | agent / 画面 / セクション / セッション / run / Metrics フィルタ |
| Server State | キャッシュ層（無効化・再試行・可視時ポーリング） | セッション・履歴・run・記憶・設定・メトリクス |
| Streaming State | WS 派生の in-memory store | 進行中の応答・ツール実行 |
| Ephemeral UI State | React ローカル state | 入力ドラフト・編集中フォーム・モーダル・パレット |

| トリガ | 無効化対象 |
|---|---|
| チャット送信完了 / `session_updated` | セッション一覧・当該セッション履歴 |
| Pulse / Sleep の開始・終了 | Agent の Autonomy（Activity / Pulse）・Memory |
| ファイル・設定の保存成功 | 当該ファイル / 設定 |

表示中の無効化キーは既存内容を維持したまま再取得し、非表示のキーは破棄して次回表示時に取得する。楽観的更新はチャット送信時のユーザーメッセージ挿入のみに限定する。

### `localStorage` キー

| キー | 内容 |
|---|---|
| `egopulse.webAuthToken` | Bearer 認証トークン |
| `egopulse.lastSeen.v1` | セッションごとの既読時刻（未読ドット判定用。初回観測時は既読扱いで初期化） |
| `egopulse.draft.{sessionKey}` | Chat Composer の入力ドラフト |
| `egopulse.paletteHistory` | Command Palette の Recent 履歴 |
| `egopulse.pushSubscriptionId.v1` | デバイス通知の購読 ID（起動時同期に使用） |

プライベートモード等で `localStorage` が使えない場合、各機能は例外を握り潰してメモリ動作へ縮小する。

## 5. Command Palette とショートカット

| キー | 動作 |
|---|---|
| `Cmd/Ctrl + K` | Command Palette の開閉 |
| `Esc` | Modal / Palette / Mobile Sidebar overlay / メニューを閉じる |

Command Palette は検索対象にサーバー状態キャッシュのみを使い（再 fetch しない）、単純な部分一致で絞り込む（fuzzy match・スラッシュコマンド実行・MCP 直接呼出は非対応）。

| セクション | 内容・制約 |
|---|---|
| Recent | 直近に実行した項目（最大 5 件、`{ id, label, section }` を `egopulse.paletteHistory` に保存） |
| Quick Actions | `New Session` / `Refresh current tab` |
| Navigation | Chat / Agent / Metrics / Config への遷移 |
| Agents | 選択中以外の agent への切替（現在の画面を維持） |
| Sessions | 選択 agent の非アーカイブセッション。未入力時は先頭 5 件、クエリ入力時は全件を検索する |
| Messages | クエリ入力時のみアクティブセッションの本文を検索（`tool_call` 除外、新しい順に上限 20 件、Recent 非記録）。別タブ実行時は Chat へ遷移してジャンプ |

## 6. UI 共通規約

見た目の値はすべてデザイントークンで管理し、正本は `web/src/styles/tokens/` とする。

| 層 | 役割 | 参照できる場所 |
|---|---|---|
| テーマ | 用途ごとの色と影（背景・文字・枠線・操作・状態など）。`<html>` の `data-theme` で切り替わる | 全スタイル |
| 尺度 | 文字・余白・角丸・部品の高さ・アイコンの大きさ・レイアウト幅・重なり順・モーション。テーマによらず共通 | 全スタイル |

- **テーマ**: 提供するのはダークのみ。テーマの追加は用途ごとの色を定義するファイルを 1 つ足して行い、部品や画面のスタイルは変更しない
- **色の使い分け**: 主操作のボタンとチェック状態は紫、リンク・未読・進行中・キーボード操作時のフォーカス枠はシアン、正常は緑、注意は黄、失敗は赤。枠線と選択中の行は無彩色とし、入力欄のフォーカスは枠線を明るくして示す。Chat の入力欄とツールカードは枠線を持たず、背景色で区別する
- **共通部品**: ボタン・入力欄・選択肢・切替・カード・表・一覧行・バッジは `web/src/shared/ui/` と `web/src/styles/ui/` の共通部品を使い、画面固有のスタイルは配置だけを担う。入力欄とボタンは同じ高さの尺度を共有し、タッチ端末では一段大きくなる
- **スタイルの検査**: 色・文字・余白・角丸・重なり順・遷移時間・画面幅の区切り・アイコン寸法・主要なレイアウト幅の直書き、未定義・未使用のトークン、コントラスト不足は `npm test --prefix web` が失敗として検出する。1 つの部品だけで使う寸法は部品のスタイルに直接書く
- **部品一覧**: 開発サーバーの `/styleguide.html` で全トークンと共通部品を確認できる（本番ビルドには含まれない）
- **アイコン**: 外部アイコンライブラリは導入せず、24×24 の SVG コンポーネントで内製する
- **アクセシビリティ**: 操作要素のキーボード到達性、`:focus-visible`、icon-only button の `aria-label`、Modal / Palette の focus trap と復帰、ライブ領域（timeline・Metrics 数値）の `aria-live="polite"`、コントラスト比（本文 7:1 以上 / 補助 4.5:1 以上）を満たす。`prefers-reduced-motion: reduce` ではアニメーションを即時化する
- **channel の表示**: 無彩色で統一し、セッション一覧ではアイコンで示して正式名を tooltip / `aria-label` で補う
- **Modal / Toast**: Modal は backdrop click・`Esc` で閉じ、`role="dialog"` / `aria-modal="true"` / `aria-labelledby` を持つ。Toast は右上に最大 4 件まで表示し、自動消去は info/success 4 秒・warning 6 秒・error 8 秒（hover 中は一時停止）。`role` は info/success が `status`、warning/error が `alert`

## 7. PWA と Web Push 通知

WebSocket 常時接続を前提とするため、通信のキャッシュ・オフライン対応には Service Worker を使わない。manifest とアイコンでホーム画面アプリ化し、Service Worker は Web Push 通知の受信と通知クリックの処理だけに使う（fetch イベントは処理しない）。

| ファイル | 役割 |
|---|---|
| `web/public/manifest.webmanifest` | `start_url` / `scope: "/"`、`display: standalone`、`background_color` / `theme_color: "#141416"` |
| `web/public/pwa-192.png` / `pwa-512.png` / `pwa-maskable-512.png` | アプリ・アダプティブアイコン（maskable は安全領域 80%） |
| `web/public/apple-touch-icon.png` | iOS ホーム画面アイコン（180px） |
| `web/public/sw.js` | Push 専用 Service Worker（通知表示・クリック遷移・即時有効化） |
| `web/index.html` | manifest・`theme-color`・iOS 用メタタグ |

- **Android（Chrome）**: HTTPS 必須。開発時は `npm run dev:mock:https -- --host 0.0.0.0 --port 5173`（自己署名）を使い、本番はリバースプロキシで正規 TLS を終端する（HTTP のままだとショートカット追加止まり）
- **iOS（Safari）**: 共有メニューの「ホーム画面に追加」（追加自体は HTTPS 不要）。通知には HTTPS（セキュアコンテキスト）が必要で、ホーム画面に追加したアプリから開いた場合にのみ利用できる
- オフライン時は接続失敗をそのまま表示する
- 通知の有効化・設定・テスト送信は Config 画面のデバイス通知セクションで行う
- 表示中のセッションへの通知は表示されず、通知をクリックすると該当セッションを開く
