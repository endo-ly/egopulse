import fs from "node:fs";
import type { IncomingMessage, ServerResponse } from "node:http";
import type { Plugin } from "vite";
import { configMcp, configPayload, configYaml, editExternally, metricsReport, patchConfig, runtimeStatus } from "./metricsConfig";
import { handlePushApi } from "./push";
import { speechChunkWav, speechPlan, voiceEnabled } from "./speech";

const AGENTS = [
  { id: "lyre", label: "Lyre", is_default: true },
  { id: "ace", label: "Ace", is_default: false },
  { id: "vega", label: "Vega", is_default: false },
  { id: "orion", label: "Orion", is_default: false },
  { id: "nova", label: "Nova", is_default: false },
  { id: "draco", label: "Draco", is_default: false },
  { id: "pegasus", label: "Pegasus", is_default: false },
  { id: "andromeda", label: "Andromeda", is_default: false },
  { id: "phoenix", label: "Phoenix", is_default: false },
  { id: "hydra", label: "Hydra", is_default: false },
  { id: "cassiopeia", label: "Cassiopeia", is_default: false },
  { id: "perseus", label: "Perseus", is_default: false },
];

// Mirrors the agent_avatars table: in-memory uploads, with Lyre pre-seeded
// from the bundled app icon so both avatar states are visible in the UI.
const avatarStore = new Map<string, { body: Buffer; type: string }>();
const avatarVersions = new Map<string, number>();
let lyreDefaultAvatarActive = true;

let defaultIcon: Buffer | null = null;
function defaultAvatar(): Buffer {
  if (!defaultIcon) {
    defaultIcon = fs.readFileSync(new URL("../public/icon.png", import.meta.url));
  }
  return defaultIcon;
}

function agentsPayload() {
  return {
    ok: true,
    agents: AGENTS.map((agent) => {
      const uploaded = avatarStore.has(agent.id);
      const version = avatarVersions.get(agent.id);
      const avatar_url =
        uploaded || (agent.id === "lyre" && lyreDefaultAvatarActive)
          ? `/api/agents/${agent.id}/avatar?v=${uploaded ? version : "default"}`
          : null;
      return { ...agent, avatar_url, voice_enabled: voiceEnabled(agent.id) };
    }),
  };
}

// Mirrors GET /api/sessions: display name plus organization flags.
interface MockSession {
  session_key: string;
  name: string | null;
  chat_id: number;
  channel: string;
  agent_id: string;
  last_message_time: string;
  last_message_preview: string;
  archived: boolean;
  pinned: boolean;
}

const SESSION_NAMES: Record<number, string> = {
  1: "Web Chat",
  2: "Design Discussion",
  71: "Pulse Home",
  44: "Long History (2,000 rows)",
};
const PINNED_CHATS = new Set([1, 44, 71]);
const ARCHIVED_CHATS = new Set([4]);

const SESSION_SOURCE = [
  {
    session_key: "web-chat",
    chat_id: 1,
    channel: "web",
    agent_id: "lyre",
    last_message_time: "2026-07-04T10:00:00.000Z",
    last_message_preview: "マークダウン表示とツールカードのショーケース",
  },
  {
    session_key: "lyre-pulse-home",
    chat_id: 71,
    channel: "discord",
    agent_id: "lyre",
    last_message_time: "2026-07-04T10:00:05.000Z",
    last_message_preview: "レビューの前に水を一杯どうぞ。",
  },
  {
    session_key: "dev-discussion",
    chat_id: 2,
    channel: "discord",
    agent_id: "lyre",
    last_message_time: "2026-07-03T09:15:00.000Z",
    last_message_preview: "design discussion about the new card colors…",
  },
  {
    session_key: "morning-notes",
    chat_id: 3,
    channel: "cli",
    agent_id: "lyre",
    last_message_time: "2026-07-02T22:00:00.000Z",
    last_message_preview: "昨日の振り返りをまとめた",
  },
  {
    session_key: "quick-test",
    chat_id: 4,
    channel: "tui",
    agent_id: "lyre",
    last_message_time: "2026-07-02T18:45:00.000Z",
    last_message_preview: "proto 動かない…",
  },
  {
    session_key: "lyre-scrollbar",
    chat_id: 50,
    channel: "web",
    agent_id: "lyre",
    last_message_time: "2026-07-04T09:48:00.000Z",
    last_message_preview: "custom webkit scrollbar with themed thumb…",
  },
  {
    session_key: "lyre-hover-gap",
    chat_id: 49,
    channel: "web",
    agent_id: "lyre",
    last_message_time: "2026-07-04T09:20:00.000Z",
    last_message_preview: "added padding so lifted cards are not clipped",
  },
  {
    session_key: "lyre-release-notes",
    chat_id: 48,
    channel: "discord",
    agent_id: "lyre",
    last_message_time: "2026-07-04T08:30:00.000Z",
    last_message_preview: "v0.2 のリリースノートを整理中",
  },
  {
    session_key: "lyre-bug-231",
    chat_id: 47,
    channel: "cli",
    agent_id: "lyre",
    last_message_time: "2026-07-04T02:10:00.000Z",
    last_message_preview: "session filter resets on agent switch",
  },
  {
    session_key: "lyre-migration",
    chat_id: 46,
    channel: "web",
    agent_id: "lyre",
    last_message_time: "2026-07-03T23:55:00.000Z",
    last_message_preview: "add index on sleep_runs.started_at",
  },
  {
    session_key: "lyre-i18n",
    chat_id: 45,
    channel: "tui",
    agent_id: "lyre",
    last_message_time: "2026-07-03T20:05:00.000Z",
    last_message_preview: "extract user-facing strings into locale file",
  },
  {
    session_key: "long-history",
    chat_id: 44,
    channel: "web",
    agent_id: "lyre",
    last_message_time: "2026-07-04T11:00:00.000Z",
    last_message_preview: "2,000 messages for pagination testing",
  },
  {
    session_key: "lyre-docs",
    chat_id: 43,
    channel: "cli",
    agent_id: "lyre",
    last_message_time: "2026-07-03T14:12:00.000Z",
    last_message_preview: "document web channel auth flow",
  },
  {
    session_key: "lyre-standup",
    chat_id: 42,
    channel: "telegram",
    agent_id: "lyre",
    last_message_time: "2026-07-03T08:00:00.000Z",
    last_message_preview: "今日のタスクを共有",
  },
  {
    session_key: "vega-design",
    chat_id: 60,
    channel: "web",
    agent_id: "vega",
    last_message_time: "2026-07-04T07:15:00.000Z",
    last_message_preview: "card spacing and hover affordance",
  },
  {
    session_key: "orion-infra",
    chat_id: 70,
    channel: "discord",
    agent_id: "orion",
    last_message_time: "2026-07-03T19:30:00.000Z",
    last_message_preview: "remove unused CI workflows",
  },
  {
    session_key: "ace-research",
    chat_id: 5,
    channel: "web",
    agent_id: "ace",
    last_message_time: "2026-07-03T11:00:00.000Z",
    last_message_preview: "Tailwind v4 color-mix patterns investigated",
  },
];

const SESSIONS: MockSession[] = SESSION_SOURCE.map((session) => ({
  session_key: session.session_key,
  name: SESSION_NAMES[session.chat_id] ?? null,
  chat_id: session.chat_id,
  channel: session.channel,
  agent_id: session.agent_id,
  last_message_time: session.last_message_time,
  last_message_preview: session.last_message_preview,
  archived: ARCHIVED_CHATS.has(session.chat_id),
  pinned: PINNED_CHATS.has(session.chat_id),
}));

const UNREAD_SEED_KEYS = ["dev-discussion", "morning-notes"] as const;
const UNREAD_SEED_MARKER_KEY = "egopulse.mockUnreadSeed.v1";
// Re-seed once per dev-server start; later reloads keep the read state.
const UNREAD_SEED_ID = String(Date.now());

function unreadSeedScript(): string {
  const seed: Record<string, number> = {};
  for (const key of UNREAD_SEED_KEYS) {
    const session = SESSION_SOURCE.find(
      (candidate) => candidate.session_key === key,
    );
    if (session) seed[key] = Date.parse(session.last_message_time) - 60_000;
  }
  return `(() => {
  try {
    const markerKey = ${JSON.stringify(UNREAD_SEED_MARKER_KEY)};
    const seedId = ${JSON.stringify(UNREAD_SEED_ID)};
    if (localStorage.getItem(markerKey) === seedId) return;
    const key = "egopulse.lastSeen.v1";
    const raw = localStorage.getItem(key);
    const stored = raw ? JSON.parse(raw) : {};
    if (typeof stored !== "object" || stored === null) return;
    for (const [session, seen] of Object.entries(${JSON.stringify(seed)})) {
      stored[session] = seen;
    }
    localStorage.setItem(key, JSON.stringify(stored));
    localStorage.setItem(markerKey, seedId);
  } catch {
    return;
  }
})();`;
}

const MARKDOWN_SHOWCASE = [
  "# 見出しレベル 1",
  "",
  "マークダウンの **太字**、*イタリック*、~~取り消し線~~、`インラインコード` が確認できます。",
  "",
  "## 見出しレベル 2",
  "",
  "### 見出しレベル 3",
  "#### 見出しレベル 4",
  "",
  "## リスト",
  "",
  "番号付きリスト:",
  "1. 最初の項目",
  "2. 二番目の項目",
  "   - ネストした項目 A",
  "   - ネストした項目 B",
  "3. 三番目の項目",
  "",
  "タスクリスト (GFM):",
  "- [x] マークダウン描画",
  "- [x] コードハイライト",
  "- [ ] ツールカードの履歴マージ",
  "",
  "## 表 (GFM)",
  "",
  "| 機能 | 状態 | 備考 |",
  "|------|:----:|------|",
  "| 見出し h1〜h4 | ✅ | 余白を拡張 |",
  "| 表 | ✅ | GFM 対応 |",
  "| コードハイライト | ✅ | rehype-highlight |",
  "| 折りたたみ | ✅ | 20 行超で表示 |",
  "",
  "## 引用",
  "",
  "> これは引用です。複数行になるとブロックとして扱われます。",
  ">> ネストした引用も確認できます。",
  "",
  "## リンク",
  "",
  "[EgoPulse ドキュメント](https://example.com) のようにリンクも描画されます。",
  "",
  "---",
  "",
  "## コードブロック（シンタックスハイライト）",
  "",
  "```rust",
  "fn main() {",
  "    let greeting = \"Hello, EgoPulse\";",
  "    println!(\"{greeting}\");",
  "}",
  "```",
  "",
  "```typescript",
  "const sum = (a: number, b: number): number => a + b;",
  "console.log(`sum = ${sum(1, 2)}`);",
  "```",
  "",
  "```bash",
  "cargo build --release",
  "systemctl --user restart egopulse",
  "```",
  "",
  "## 長文コード（折りたたみ確認用: 20 行超）",
  "",
  "```typescript",
  "// 折りたたみの挙動確認用のダミー実装です。",
  "interface Token { kind: string; value: string }",
  "function tokenize(source: string): Token[] {",
  "  const tokens: Token[] = [];",
  "  let buffer = \"\";",
  "  for (const ch of source) {",
  "    if (ch === \" \") {",
  "      if (buffer) { tokens.push({ kind: \"word\", value: buffer }); buffer = \"\"; }",
  "      tokens.push({ kind: \"space\", value: ch });",
  "      continue;",
  "    }",
  "    buffer += ch;",
  "  }",
  "  if (buffer) tokens.push({ kind: \"word\", value: buffer });",
  "  return tokens;",
  "}",
  "const sample = tokenize(\"hello world from egopulse\");",
  "console.log(sample.length);",
  "console.log(sample[0]);",
  "console.log(sample[1]);",
  "console.log(sample[2]);",
  "console.log(sample[3]);",
  "console.log(\"done\");",
  "```",
].join(`
`);

interface MockHistoryMessage {
  id: string;
  sender_id: string;
  sender_kind: "user" | "assistant" | "system";
  content: string;
  timestamp: string;
  message_kind: string;
  pulse?: MockPulseRef | null;
}

type PulseRole = "input" | "step" | "output";

interface MockPulseRef {
  run_id: string;
  role: PulseRole;
  intention_id: string | null;
}

const MESSAGES: MockHistoryMessage[] = [
  {
    id: "m1",
    sender_id: "user",
    sender_kind: "user" as const,
    content:
      "マークダウンの表示を一通り確認したい。見出し・表・番号付きリスト・コードハイライト・引用などを網羅した見本を出して。あわせてツールカードの見え方も確認したい。",
    timestamp: "2026-07-03T09:55:00.000Z",
    message_kind: "text",
  },
  {
    id: "m-tool-1",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content: JSON.stringify({
      tool: "read",
      status: "success",
      result:
        `  // markdown showcase scaffold
  - headings h1..h4
  - gfm tables
  - code blocks with language`,
      input: { path: "docs/markdown-showcase.md" },
      duration_ms: 64,
    }),
    timestamp: "2026-07-03T09:55:30.000Z",
    message_kind: "tool_call",
  },
  {
    id: "m2",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content: MARKDOWN_SHOWCASE,
    timestamp: "2026-07-03T09:56:00.000Z",
    message_kind: "text",
  },
  {
    id: "m3",
    sender_id: "user",
    sender_kind: "user" as const,
    content: "完璧。ツールがエラーのときはどう見える？",
    timestamp: "2026-07-03T09:58:00.000Z",
    message_kind: "text",
  },
  {
    id: "m-tool-2",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content: JSON.stringify({
      tool: "bash",
      status: "error",
      error_kind: "exec_error",
      result: "command not found: rake",
      input: { command: "rake assets:precompile" },
      duration_ms: 312,
    }),
    timestamp: "2026-07-03T09:58:30.000Z",
    message_kind: "tool_call",
  },
  {
    id: "m-tool-3",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content: JSON.stringify({
      tool: "grep",
      status: "success",
      result: "web/src/features/chat/ToolCard.tsx:22: function buildSummary",
      input: { pattern: "buildSummary", path: "web/src", glob: "*.tsx" },
      duration_ms: 48,
    }),
    timestamp: "2026-07-03T09:58:40.000Z",
    message_kind: "tool_call",
  },
  {
    id: "m-tool-4",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content: JSON.stringify({
      tool: "edit",
      status: "success",
      result: "Updated 1 region in web/src/styles/app.css",
      input: {
        path: "web/src/styles/app.css",
        edits: [
          {
            oldText: ".message-body {\n  color: #ffffff;\n  overflow-wrap: anywhere;\n}",
            newText: ".message-body {\n  color: var(--color-text);\n  overflow-wrap: break-word;\n}",
          },
        ],
      },
      duration_ms: 19,
    }),
    timestamp: "2026-07-03T09:58:45.000Z",
    message_kind: "tool_call",
  },
  {
    id: "m-tool-5",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content: JSON.stringify({
      tool: "bash",
      status: "uncertain",
      result: "interrupted before the result was recorded",
      input: { command: "cargo test --workspace" },
    }),
    timestamp: "2026-07-03T09:58:50.000Z",
    message_kind: "tool_call",
  },
  {
    id: "m4",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content:
      "エラー・中断・成功いずれも初期状態は折りたたまれ、クリックすると `Command` / `Diff` / `Output` / `Error` を確認できます。",
    timestamp: "2026-07-03T09:59:00.000Z",
    message_kind: "text",
  },
  {
    id: "m5",
    sender_id: "user",
    sender_kind: "user" as const,
    content:
      "長文のレスポンスを PC とスマホの両方で読み比べたい。段落が続く文章、見出し階層、ネストしたリスト、少し横長の表、長い URL、言語指定なしのコードブロックを混ぜた長めの解説を出して。",
    timestamp: "2026-07-04T10:00:00.000Z",
    message_kind: "text",
  },
  {
    id: "m6",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content: [
      "# Web UI 長文レスポンス設計レビュー",
      "",
      "長文の回答は、短いチャット発言と違って「流し読み（スキャニング）」と「精読」の両方を支える必要があります。PC の広い画面では 1 行が長くなりすぎると行末から次の行頭へ視線を戻すときに迷いやすく、逆にスマホの狭い画面では見出しや余白が大きすぎると 1 画面に入る情報量が極端に減って、前後の文脈を何度もスクロールで往復することになります。",
      "",
      "特にダークテーマでは、背景と文字の明度差が強いまま長文が続くと文字の輪郭が滲んで見えやすく（ハレーション）、さらに英語の識別子や `overflow-wrap` のようなインラインコード、リンク、強調語が同じリズムで並んでいると、どこに意識を引っ掛けて読めばよいのかが分からなくなりがちです。**重要な結論や判断基準は段落の先頭に置き**、詳細は箇条書きや表へ逃がすことで、読み手が必要な粒度だけを拾えるようになります。",
      "",
      "## 1. 視認性を左右する基本原則",
      "",
      "可読性の改善を感覚でいじり始めると、余白を広げたり文字を小さくしたりと好みがぶつかりやすくなります。まずは標準仕様やアクセシビリティ基準として根拠がはっきりしている項目から整えるのが確実です。",
      "",
      "### 1.1 段落・リスト・強調の使い分け",
      "",
      "1. **段落は 2〜4 文で区切る**: 1 段落が 8 行を超えると画面上が文字の壁になり、スマホではスクロールしても区切りが見えなくなります。",
      "",
      "   段落の中に複数の条件や手順を押し込む場合は、接続詞で繋ぎ続けるのではなくリストに切り出します。こうすると `Ctrl+F` で検索しなくても目で項目数を数えられます。",
      "",
      "2. **ネストした箇条書きは最大 3 階層まで**: 深い階層はモバイル幅でインデントに幅を食われ、本文が数文字ごとに折り返されてしまいます。",
      "   - 第 2 階層では補足や具体例を書く",
      "     - 第 3 階層では例外条件や注意点だけを書く",
      "   - 並列な観点が 4 つ以上あるなら見出しや表に分ける",
      "3. **取り消し線と更新履歴**: 旧仕様の ~~`word-break: break-word` のような非推奨プロパティ~~ は残さず、標準の `overflow-wrap` へ寄せることでブラウザ差を抑えられます。",
      "",
      "### 1.2 チェックリスト（確認項目）",
      "",
      "- [x] PC 画面で 1 行の長さと段落の区切りを追えること",
      "- [x] スマホ幅（360px〜390px）で横スクロールが発生しないこと",
      "- [ ] 長いコードブロックや横長の表が本文レイアウトを押し広げないこと",
      "- [ ] 外部リンクをタップしたときに現在の会話画面を失わないこと",
      "",
      "## 2. 要素別の評価基準（横長テーブル確認用）",
      "",
      "| 要素 | 現状で起きやすい課題 | PC での見え方 | スマホでの見え方 | 優先度 | 備考・準拠先 |",
      "|---|---|---|---|---|---|",
      "| リスト記号 | Preflight による `list-style: none` | 階層が分からない | さらに縦に長く見える | 高 | CSS Reset 復元 |",
      "| 長い URL | 改行されず親幅を突き破る | 余白へはみ出す | 画面全体が横スクロール | 高 | `overflow-wrap` |",
      "| コードブロック | 二重枠・非 HTTPS コピー失敗 | 無駄な余白が増える | 1 行に入る文字が激減 | 高 | Clipboard fallback |",
      "| テーブル | 全幅への引き伸ばし・折り返し崩れ | 視線が横に飛ぶ | 列が潰れて読めない | 中 | 横スクロール容器 |",
      "| 言語指定なし `pre` | ヘッダーが空・自動判定ブレ | 見た目が一貫しない | コピー対象が不明瞭 | 低 | `plainText` 等 |",
      "",
      "## 3. 長い引用とネスト構造",
      "",
      "> 長文のドキュメントをチャット UI で読むとき、引用ブロックは「前提条件」や「ログの抜粋」、「外部ドキュメントからの転載」など、自分の回答本文とはレイヤーの違う情報であることを示すために有効です。",
      ">",
      "> ただし背景色や余白のメリハリがないと、単なる左線付きの段落に見えてしまい、複数行にまたがったときに本文との境目を見失いやすくなります。",
      ">",
      ">> ネストした引用では、さらに一段深い文脈であることが一目で伝わる必要があります。引用の中に `const retryDelayMs = 1500;` のようなコードや **太字の注意点** が混ざったときの見え方も確認対象です。",
      "",
      "## 4. 長い URL・インラインコード・リンクの折り返し",
      "",
      "スマホ幅でレイアウトを壊す代表的な原因が、スペースを含まない長い文字列です。たとえば [WCAG 2.2 Target Size (Minimum) の解説ページ](https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum.html) のような外部リンクや、長い設定キー `features.runtime.turn_scheduler.max_concurrent_background_workers_per_agent_override`、あるいは `https://example.com/api/v2/agents/lyre/sessions/web-chat/history?limit=100&before_message_id=01J8X9K2M4N6P8Q0R2S4T6V8W0` のような生 URL が段落中に現れたとき、本文のコンテナが横に伸びて画面全体がスクロールしてしまわないかを確認してください。",
      "",
      "---",
      "",
      "## 5. 言語指定なしコードブロック・長文ログ",
      "",
      "```",
      "2026-07-04T10:00:01.102Z INFO  runtime::turn: dispatching scheduled turn session=web-chat agent=lyre attempt=1",
      "2026-07-04T10:00:01.418Z WARN  channels::web: clipboard API unavailable in non-secure context; falling back to execCommand",
      "2026-07-04T10:00:02.004Z INFO  agent_loop::model_step: streamed 148 tokens finish_reason=stop latency_ms=586",
      "```",
      "",
      "#### まとめ",
      "",
      "以上が長文レスポンスの主要な確認ポイントです。文章の量が増えても「どこまでが同じ話題で、どこからが次の見出しか」「どれが通常の説明で、どれがコードや引用か」が瞬時に判断できれば、PC でもスマホでも読む負担は大きく下がります。次は明らかにおかしいバグと標準仕様から外れている箇所から順に 1 つずつ直していきましょう。",
    ].join("\n"),
    timestamp: "2026-07-04T10:00:30.000Z",
    message_kind: "text",
  },
  {
    id: "m7",
    sender_id: "user",
    sender_kind: "user" as const,
    content: "拡張マークダウン（Callout・脚注・h5/h6・diff・数式・Mermaid・画像拡大）の見本も出して。",
    timestamp: "2026-07-04T10:01:00.000Z",
    message_kind: "text",
  },
  {
    id: "m8",
    sender_id: "lyre",
    sender_kind: "assistant" as const,
    content: [
      "## 拡張マークダウン確認用サンプル",
      "",
      "##### 見出しレベル 5",
      "###### 見出しレベル 6",
      "",
      "### Callout / Alert（5 種）",
      "",
      "> [!NOTE]",
      "> 補足情報です。前提条件や背景の説明に使います。",
      "",
      "> [!TIP]",
      "> **便利な使い方**: コードブロックの `Wrap` ボタンでスマホ閲覧時の横スクロールを折り返しに切り替えられます。",
      "",
      "> [!IMPORTANT]",
      "> 本番環境ではリバースプロキシで TLS を終端してください。",
      "",
      "> [!WARNING]",
      "> 非 HTTPS の LAN 配信では Clipboard API が使えないためフォールバック経路を通ります。",
      "",
      "> [!CAUTION]",
      "> 未コミットの差分を確認せずに `git checkout` で戻さないでください。",
      "",
      "### タスクリスト（ネスト付き完了表示）",
      "",
      "- [x] 親タスクを完了",
      "  - [ ] サブタスクは未完了（色が薄まらないこと）",
      "- [ ] 未完了タスク",
      "",
      "### Diff コードブロック",
      "",
      "```diff",
      "--- a/web/src/styles/app.css",
      "+++ b/web/src/styles/app.css",
      "@@ -10,2 +10,3 @@",
      "- color: #ffffff;",
      "+ color: var(--color-text);",
      "+ overflow-wrap: break-word;",
      "```",
      "",
      "### 数式（KaTeX）",
      "",
      "インライン数式: $E = mc^2$ や $\\sum_{i=1}^{n} i = \\frac{n(n+1)}{2}$ が文章中に収まります。",
      "",
      "ブロック数式（長い数式は横スクロール）:",
      "",
      "$$",
      "\\text{ContrastRatio}(L_1, L_2) = \\frac{\\max(L_1, L_2) + 0.05}{\\min(L_1, L_2) + 0.05}",
      "$$",
      "",
      "### Mermaid 図",
      "",
      "```mermaid",
      "flowchart LR",
      "  User[\"User (Web / Mobile)\"] --> UI[\"MarkdownRenderer\"]",
      "  UI --> GFM[\"GFM / Callout / Diff\"]",
      "  UI --> Math[\"KaTeX\"]",
      "  UI --> Diagram[\"Mermaid (lazy load)\"]",
      "```",
      "",
      "### 画像（クリックでライトボックス拡大）",
      "",
      "![EgoPulse アイコンプレビュー](/pwa-512.png)",
      "",
      "### 脚注",
      "",
      "コントラスト比は WCAG 2.1 AA の基準[^wcag]を満たしています。日本語の長文では見出しと段落の余白差も重要です[^jlreq]。",
      "",
      "[^wcag]: 通常テキストで 4.5:1 以上を基準としています。",
      "[^jlreq]: 日本語組版処理の要件（W3C JLReq）を参照。",
    ].join("\n"),
    timestamp: "2026-07-04T10:01:30.000Z",
    message_kind: "text",
  },
];

// A Discord home surface with two notified Pulse activations. Each row of an
// activation carries its run and role, matching the backend history API.
const PULSE_HOME_SESSION = "lyre-pulse-home";

function pulseRef(runId: string, role: PulseRole, intentionId: string): MockPulseRef {
  return { run_id: runId, role, intention_id: intentionId };
}

const PULSE_HOME_MESSAGES: MockHistoryMessage[] = [
  {
    id: "pulse-home-m1",
    sender_id: "user",
    sender_kind: "user",
    content: "明日の朝、予定を教えて。",
    timestamp: "2026-07-03T22:00:00.000Z",
    message_kind: "message",
    pulse: null,
  },
  {
    id: "pulse-home-m2",
    sender_id: "lyre",
    sender_kind: "assistant",
    content: "了解です。朝に予定をお知らせします。",
    timestamp: "2026-07-03T22:00:05.000Z",
    message_kind: "message",
    pulse: null,
  },
  {
    id: "pulse:run-morning:input",
    sender_id: "pulse",
    sender_kind: "user",
    content:
      "[Pulse: morning_review]\nSchedule: daily 08:00\nAttention:\nCheck today's schedule.",
    timestamp: "2026-07-04T08:00:00.000Z",
    message_kind: "system_event",
    pulse: pulseRef("run-morning", "input", "morning_review"),
  },
  {
    id: "pulse:run-morning:step:1",
    sender_id: "lyre",
    sender_kind: "assistant",
    content: "今日の予定を確認します。",
    timestamp: "2026-07-04T08:00:10.000Z",
    message_kind: "message",
    pulse: pulseRef("run-morning", "step", "morning_review"),
  },
  {
    id: "tool:pulse-call-1",
    sender_id: "assistant",
    sender_kind: "assistant",
    content: JSON.stringify({
      tool: "read",
      status: "success",
      result: "10:00 design review\n15:00 1on1",
      input: { path: "calendar/today.md" },
    }),
    timestamp: "2026-07-04T08:00:11.000Z",
    message_kind: "tool_call",
    pulse: pulseRef("run-morning", "step", "morning_review"),
  },
  {
    id: "pulse:run-morning:output",
    sender_id: "lyre",
    sender_kind: "assistant",
    content: "おはようございます。今日は 10:00 にデザインレビュー、15:00 に 1on1 があります。",
    timestamp: "2026-07-04T08:01:00.000Z",
    message_kind: "message",
    pulse: pulseRef("run-morning", "output", "morning_review"),
  },
  {
    id: "pulse-home-m3",
    sender_id: "user",
    sender_kind: "user",
    content: "ありがとう。レビューの資料は昨日のままで大丈夫そう。",
    timestamp: "2026-07-04T08:05:00.000Z",
    message_kind: "message",
    pulse: null,
  },
  {
    id: "pulse:run-hydrate:input",
    sender_id: "pulse",
    sender_kind: "user",
    content: "[Pulse: hydration]\nSchedule: every 2h\nAttention:\nRemind to drink water.",
    timestamp: "2026-07-04T10:00:00.000Z",
    message_kind: "system_event",
    pulse: pulseRef("run-hydrate", "input", "hydration"),
  },
  {
    id: "pulse:run-hydrate:output",
    sender_id: "lyre",
    sender_kind: "assistant",
    content: "レビューの前に水を一杯どうぞ。",
    timestamp: "2026-07-04T10:00:05.000Z",
    message_kind: "message",
    pulse: pulseRef("run-hydrate", "output", "hydration"),
  },
];

const SAMPLE_TOPICS = [
  "the sidebar layout",
  "agent card styling",
  "session list overflow",
  "scroll follow behavior",
  "the command palette",
  "mock data volume",
  "dark theme contrast",
  "mobile responsive tabs",
];

function hashSeed(value: string): number {
  let hash = 7;
  for (let i = 0; i < value.length; i++) {
    hash = (hash * 31 + value.charCodeAt(i)) | 0;
  }
  return Math.abs(hash);
}

// Builds a deterministic, distinct conversation for a session so the mock can
// surface different content per session (the real backend serves real history).
function historyFor(sessionKey: string): MockHistoryMessage[] {
  const seed = hashSeed(sessionKey);
  const count = 8 + (seed % 14);
  const start = Date.parse("2026-07-04T08:00:00.000Z");
  const messages: MockHistoryMessage[] = [];
  for (let i = 0; i < count; i++) {
    const isUser = i % 2 === 0;
    const topic = SAMPLE_TOPICS[(seed + i) % SAMPLE_TOPICS.length];
    const timestamp = new Date(start + (i + 1) * 90_000).toISOString();
    messages.push({
      id: `${sessionKey}-m${i}`,
      sender_id: isUser ? "user" : "lyre",
      sender_kind: isUser ? "user" : "assistant",
      content: isUser
        ? `${sessionKey} で ${topic} を確認したい。これは ${i + 1} 件目の発言で、スクロールや折り返しの挙動を見るために少し長めの文章にしてあります。`
        : `${topic} について (${sessionKey})。アシスタントからの返信 ${i + 1} 件目です。メッセージ幅が内容に追随するか、長文のときに上限で折り返されるかを確認できます。`,
      timestamp,
      message_kind: "text",
    });
  }
  return messages;
}

// A long, deterministic conversation for exercising history pagination. The
// real backend reaches these depths after months of use; the mock needs one
// session with a comparable number of rows to verify scroll anchoring.
const LONG_HISTORY_SESSION = "long-history";
const LONG_HISTORY_ALIAS = "lyre-perf";
const LONG_HISTORY_COUNT = 2_000;
let longHistoryCache: MockHistoryMessage[] | null = null;

function longHistory(): MockHistoryMessage[] {
  if (longHistoryCache) return longHistoryCache;
  const start = Date.parse("2025-10-01T09:00:00.000Z");
  const messages: MockHistoryMessage[] = [];
  for (let i = 0; i < LONG_HISTORY_COUNT; i++) {
    const isUser = i % 2 === 0;
    const timestamp = new Date(start + i * 120_000).toISOString();
    if (i > 0 && i % 37 === 0) {
      messages.push({
        id: `perf-tool-${i}`,
        sender_id: "lyre",
        sender_kind: "assistant",
        content: JSON.stringify({
          tool: "read",
          status: "success",
          result: `history segment ${i}\n${"line\n".repeat(6)}`,
          input: { path: `docs/history-${i}.md` },
          duration_ms: 12 + (i % 80),
        }),
        timestamp,
        message_kind: "tool_call",
      });
      continue;
    }
    messages.push({
      id: `perf-m${i}`,
      sender_id: isUser ? "user" : "lyre",
      sender_kind: isUser ? "user" : "assistant",
      content: isUser
        ? `過去履歴の ${i + 1} 件目。ページングの検証用に長い会話を作っています。`
        : `履歴 ${i + 1} 件目への返信です。\n\n**ポイント**\n\n- スクロール位置が飛ばないこと\n- 読み込み中の表示\n- 先頭到達の表示${
            i % 25 === 0
              ? "\n\n```rust\nfn main() { println!(\"history\"); }\n```\n"
              : ""
          }`,
      timestamp,
      message_kind: "text",
    });
  }
  longHistoryCache = messages;
  return messages;
}

interface MockHistoryEntry extends MockHistoryMessage {
  seq: number;
}

const HISTORY_DEFAULT_LIMIT = 300;
const HISTORY_MAX_LIMIT = 500;

const KNOWN_SESSION_KEYS = new Set(
  SESSION_SOURCE.map((session) => session.session_key),
);

function historyMessagesFor(sessionKey: string): MockHistoryMessage[] {
  if (sessionKey === "web-chat" || sessionKey === "") return MESSAGES;
  if (sessionKey === PULSE_HOME_SESSION) return PULSE_HOME_MESSAGES;
  if (sessionKey === LONG_HISTORY_SESSION || sessionKey === LONG_HISTORY_ALIAS) {
    return longHistory();
  }
  // Match the real backend: an unresolved/unknown web session has no history.
  // This keeps a mistyped route from looking like a short conversation.
  return KNOWN_SESSION_KEYS.has(sessionKey) ? historyFor(sessionKey) : [];
}

function withoutSeq(entry: MockHistoryEntry): MockHistoryMessage {
  return {
    id: entry.id,
    sender_id: entry.sender_id,
    sender_kind: entry.sender_kind,
    content: entry.content,
    timestamp: entry.timestamp,
    message_kind: entry.message_kind,
    pulse: entry.pulse ?? null,
  };
}

function historyPage(
  sessionKey: string,
  limitParam: string | null,
  beforeParam: string | null,
) {
  const entries: MockHistoryEntry[] = historyMessagesFor(sessionKey).map(
    (message, index) => ({ ...message, seq: index + 1 }),
  );
  const requested = Number(limitParam ?? HISTORY_DEFAULT_LIMIT);
  const limit = Number.isFinite(requested)
    ? Math.min(Math.max(Math.trunc(requested), 1), HISTORY_MAX_LIMIT)
    : HISTORY_DEFAULT_LIMIT;
  const before = beforeParam === null ? null : Number(beforeParam);
  const older =
    before === null || !Number.isFinite(before)
      ? entries
      : entries.filter((entry) => entry.seq < before);
  const page = older.slice(-limit);
  const oldest = page[0]?.seq ?? null;
  const newest = page[page.length - 1]?.seq ?? null;
  const hasOlder =
    oldest !== null && entries.some((entry) => entry.seq < oldest);
  return {
    ok: true,
    messages: page.map(withoutSeq),
    next_before_seq: hasOlder ? oldest : null,
    newest_seq: newest,
  };
}

// Mirrors src/channels/web/sleep.rs: field names (`trigger`, `session_count`)
// and value sets must stay in sync with the real backend.
const SLEEP_RUNS = [
  {
    id: "run-20260704-lyre-manual",
    agent_id: "lyre",
    status: "success",
    trigger: "manual",
    started_at: "2026-07-04T03:00:00.000Z",
    finished_at: "2026-07-04T03:04:12.000Z",
    source_chats_json: '["web:web-chat", "discord:dev-discussion"]',
    source_digest_md: "2 chats · 41 messages · 2026-07-03",
    input_tokens: 18240,
    output_tokens: 3120,
    total_tokens: 21360,
    error_message: null,
    session_count: 2,
  },
  {
    id: "run-20260703-lyre-scheduled",
    agent_id: "lyre",
    status: "partial_failure",
    trigger: "scheduled",
    started_at: "2026-07-03T03:00:00.000Z",
    finished_at: "2026-07-03T03:05:47.000Z",
    source_chats_json: '["web:web-chat"]',
    source_digest_md: "1 chat · 18 messages · 2026-07-02",
    input_tokens: 12480,
    output_tokens: 1960,
    total_tokens: 14440,
    error_message: "semantic update failed: rate limited, retry later",
    session_count: 1,
  },
  {
    id: "run-20260703-ace-scheduled",
    agent_id: "ace",
    status: "failed",
    trigger: "scheduled",
    started_at: "2026-07-03T03:00:00.000Z",
    finished_at: "2026-07-03T03:00:58.000Z",
    source_chats_json: '["cli:morning-notes"]',
    source_digest_md: "1 chat · 6 messages · 2026-07-02",
    input_tokens: 3200,
    output_tokens: 0,
    total_tokens: 3200,
    error_message: "event extraction failed: model timeout after 45s",
    session_count: 1,
  },
  {
    id: "run-20260704-lyre-running",
    agent_id: "lyre",
    status: "running",
    trigger: "scheduled",
    started_at: "2026-07-04T03:00:00.000Z",
    finished_at: null,
    source_chats_json: '["web:web-chat"]',
    source_digest_md: "1 chat · 9 messages · 2026-07-04",
    input_tokens: 5120,
    output_tokens: 480,
    total_tokens: 5600,
    error_message: null,
    session_count: 1,
  },
  {
    id: "run-20260702-ace-backfill",
    agent_id: "ace",
    status: "success",
    trigger: "backfill",
    started_at: "2026-07-02T12:00:00.000Z",
    finished_at: "2026-07-02T12:03:31.000Z",
    source_chats_json: '["cli:morning-notes", "web:notes"]',
    source_digest_md: "2 chats · 22 messages · 2026-07-01",
    input_tokens: 9840,
    output_tokens: 1740,
    total_tokens: 11580,
    error_message: null,
    session_count: 2,
  },
  {
    id: "run-20260702-lyre-skipped",
    agent_id: "lyre",
    status: "skipped",
    trigger: "scheduled",
    started_at: "2026-07-02T03:00:00.000Z",
    finished_at: "2026-07-02T03:00:00.000Z",
    source_chats_json: "[]",
    source_digest_md: null,
    input_tokens: 0,
    output_tokens: 0,
    total_tokens: 0,
    error_message: "41 new messages; runs when there are more than 64",
    session_count: 0,
  },
];

const SLEEP_SNAPSHOTS: Record<string, Array<Record<string, unknown>>> = {
  "run-20260704-lyre-manual": [
    {
      id: "snap-001-episodic",
      run_id: "run-20260704-lyre-manual",
      agent_id: "lyre",
      file: "episodic",
      content_before: [
        "# Episodic memory",
        "",
        "## 2026-07-02",
        "- ace と run-cards の配色について議論。",
        "",
        "## 2026-07-03",
        "- 決定: チャットヘッダーを廃止し、全高を使う。",
      ].join("\n"),
      content_after: [
        "# Episodic memory",
        "",
        "## 2026-07-02",
        "- ace と run-cards の配色について議論。",
        "",
        "## 2026-07-03",
        "- 決定: チャットヘッダーを廃止し、全高を使う。",
        "- Markdown ショーケース確認: ツールカードの状態色を見直し。",
        "",
        "## 2026-07-04",
        "- 決定: サイドバーナビは4列ミニタブバー。",
      ].join("\n"),
      created_at: "2026-07-04T03:02:10.000Z",
    },
    {
      id: "snap-001-semantic",
      run_id: "run-20260704-lyre-manual",
      agent_id: "lyre",
      file: "semantic",
      content_before: [
        "# Semantic memory",
        "",
        "- コンパクトで装飾の少ないUIを好む。",
        "- プライマリカラー: シアン (#00d4ff)。",
      ].join("\n"),
      content_after: [
        "# Semantic memory",
        "",
        "- コンパクトで装飾の少ないUIを好む。",
        "- プライマリカラー: シアン (#00d4ff)。読みやすさ優先。",
        "- サーフェスは無彩色、アクセントはシアン/パープル。",
      ].join("\n"),
      created_at: "2026-07-04T03:03:02.000Z",
    },
    {
      id: "snap-001-prospective",
      run_id: "run-20260704-lyre-manual",
      agent_id: "lyre",
      file: "prospective",
      content_before: [
        "# Prospective memory",
        "",
        "- [ ] Sleep 画面を改修する (mock 不足)。",
      ].join("\n"),
      content_after: [
        "# Prospective memory",
        "",
        "- [x] Sleep 画面を改修する (mock 不足)。",
        "- [ ] Config タブのプレースホルダを置き換える。",
      ].join("\n"),
      created_at: "2026-07-04T03:03:44.000Z",
    },
  ],
  "run-20260703-lyre-scheduled": [
    {
      id: "snap-002-episodic",
      run_id: "run-20260703-lyre-scheduled",
      agent_id: "lyre",
      file: "episodic",
      content_before: [
        "# Episodic memory",
        "",
        "## 2026-07-02",
        "- ace と run-cards の配色について議論。",
      ].join("\n"),
      content_after: [
        "# Episodic memory",
        "",
        "## 2026-07-02",
        "- ace と run-cards の配色について議論。",
        "",
        "## 2026-07-03",
        "- 決定: チャットヘッダーを廃止し、全高を使う。",
      ].join("\n"),
      created_at: "2026-07-03T03:02:40.000Z",
    },
  ],
  "run-20260702-ace-backfill": [
    {
      id: "snap-005-semantic",
      run_id: "run-20260702-ace-backfill",
      agent_id: "ace",
      file: "semantic",
      content_before: [
        "# Semantic memory",
        "",
        "- 朝はCLIメモ、夜はレビュー。",
      ].join("\n"),
      content_after: [
        "# Semantic memory",
        "",
        "- 朝はCLIメモ、夜はレビュー。",
        "- Backfill は安定稼働。エラー率に異常なし。",
      ].join("\n"),
      created_at: "2026-07-02T12:02:15.000Z",
    },
  ],
};

// Mirrors src/channels/web/sleep.rs: step names, statuses, and response shapes
// must stay in sync with the real backend.
const SLEEP_STEPS: Record<string, Array<Record<string, unknown>>> = {
  "run-20260704-lyre-manual": [
    { step: "event_extraction", status: "success", started_at: "2026-07-04T03:00:05.000Z", finished_at: "2026-07-04T03:01:40.000Z", input_tokens: 8200, output_tokens: 640, error_message: null },
    { step: "episodic_update", status: "success", started_at: "2026-07-04T03:01:42.000Z", finished_at: "2026-07-04T03:02:30.000Z", input_tokens: 5400, output_tokens: 980, error_message: null },
    { step: "semantic_update", status: "success", started_at: "2026-07-04T03:02:32.000Z", finished_at: "2026-07-04T03:03:50.000Z", input_tokens: 4640, output_tokens: 1500, error_message: null },
  ],
  "run-20260703-lyre-scheduled": [
    { step: "event_extraction", status: "success", started_at: "2026-07-03T03:00:04.000Z", finished_at: "2026-07-03T03:01:10.000Z", input_tokens: 7100, output_tokens: 520, error_message: null },
    { step: "episodic_update", status: "success", started_at: "2026-07-03T03:01:12.000Z", finished_at: "2026-07-03T03:02:00.000Z", input_tokens: 4300, output_tokens: 860, error_message: null },
    { step: "semantic_update", status: "failed", started_at: "2026-07-03T03:02:02.000Z", finished_at: "2026-07-03T03:05:40.000Z", input_tokens: 1080, output_tokens: 580, error_message: "semantic update failed: rate limited, retry later" },
    { step: "prospective_update", status: "skipped", started_at: null, finished_at: null, input_tokens: 0, output_tokens: 0, error_message: null },
  ],
  "run-20260703-ace-scheduled": [
    { step: "event_extraction", status: "failed", started_at: "2026-07-03T03:00:06.000Z", finished_at: "2026-07-03T03:00:51.000Z", input_tokens: 3200, output_tokens: 0, error_message: "event extraction failed: model timeout after 45s" },
    { step: "episodic_update", status: "skipped", started_at: null, finished_at: null, input_tokens: 0, output_tokens: 0, error_message: null },
    { step: "semantic_update", status: "skipped", started_at: null, finished_at: null, input_tokens: 0, output_tokens: 0, error_message: null },
    { step: "prospective_update", status: "skipped", started_at: null, finished_at: null, input_tokens: 0, output_tokens: 0, error_message: null },
  ],
  "run-20260704-lyre-running": [
    { step: "event_extraction", status: "running", started_at: "2026-07-04T03:00:05.000Z", finished_at: null, input_tokens: 5120, output_tokens: 480, error_message: null },
    { step: "episodic_update", status: "pending", started_at: null, finished_at: null, input_tokens: 0, output_tokens: 0, error_message: null },
    { step: "semantic_update", status: "pending", started_at: null, finished_at: null, input_tokens: 0, output_tokens: 0, error_message: null },
    { step: "prospective_update", status: "pending", started_at: null, finished_at: null, input_tokens: 0, output_tokens: 0, error_message: null },
  ],
};

// Recent schedule activity, relative to server start so Upcoming and History
// read naturally whenever the mock runs.
const MOCK_NOW = Date.now();
const HOUR_MS = 3600_000;

function hoursAgo(hours: number): string {
  return new Date(MOCK_NOW - hours * HOUR_MS).toISOString();
}

/** The next local occurrence of `hh:mm`, `addDays` days after today at the earliest. */
function nextLocal(hhmm: string, addDays = 0): string {
  const [hours, minutes] = hhmm.split(":").map(Number);
  const date = new Date(MOCK_NOW);
  date.setDate(date.getDate() + addDays);
  date.setHours(hours, minutes, 0, 0);
  if (date.getTime() <= MOCK_NOW) date.setDate(date.getDate() + 1);
  return date.toISOString();
}

SLEEP_RUNS.push(
  {
    id: "run-recent-lyre-active",
    agent_id: "lyre",
    status: "skipped",
    trigger: "scheduled",
    started_at: hoursAgo(20),
    finished_at: hoursAgo(20),
    source_chats_json: "[]",
    source_digest_md: null,
    input_tokens: 0,
    output_tokens: 0,
    total_tokens: 0,
    error_message: "agent was mid-conversation",
    session_count: 0,
  },
  {
    id: "run-recent-lyre-success",
    agent_id: "lyre",
    status: "success",
    trigger: "scheduled",
    started_at: hoursAgo(44),
    finished_at: new Date(MOCK_NOW - 44 * HOUR_MS + 252_000).toISOString(),
    source_chats_json: '["web:web-chat", "discord:dev-discussion", "web:quick-test"]',
    source_digest_md: "3 chats · 88 messages",
    input_tokens: 21400,
    output_tokens: 3900,
    total_tokens: 25300,
    error_message: null,
    session_count: 3,
  },
);
SLEEP_RUNS.push(
  ...[66, 90].map((hours) => ({
    id: `run-recent-lyre-skip-${hours}`,
    agent_id: "lyre",
    status: "skipped",
    trigger: "scheduled",
    started_at: hoursAgo(hours),
    finished_at: hoursAgo(hours),
    source_chats_json: "[]",
    source_digest_md: null,
    input_tokens: 0,
    output_tokens: 0,
    total_tokens: 0,
    error_message: "12 new messages; runs when there are more than 64",
    session_count: 0,
  })),
);
SLEEP_SNAPSHOTS["run-recent-lyre-success"] = SLEEP_SNAPSHOTS["run-20260704-lyre-manual"].map((snapshot) => ({
  ...snapshot,
  id: `${String(snapshot.id)}-recent`,
  run_id: "run-recent-lyre-success",
  created_at: hoursAgo(44),
}));
SLEEP_STEPS["run-recent-lyre-success"] = [
  { step: "event_extraction", status: "success", started_at: null, finished_at: null, input_tokens: 9800, output_tokens: 1200, error_message: null },
  { step: "episodic_update", status: "success", started_at: null, finished_at: null, input_tokens: 5200, output_tokens: 1100, error_message: null },
  { step: "semantic_update", status: "success", started_at: null, finished_at: null, input_tokens: 4100, output_tokens: 900, error_message: null },
  { step: "prospective_update", status: "success", started_at: null, finished_at: null, input_tokens: 2300, output_tokens: 700, error_message: null },
];

const MEMORY_LAYERS = ["episodic", "semantic", "prospective"];

// Mirrors `changed_memory` of GET /api/sleep/runs: layers a published run
// (success / partial_failure) actually changed.
function changedMemory(run: { id: string; status: string }): string[] {
  if (run.status !== "success" && run.status !== "partial_failure") return [];
  const changed = new Set(
    (SLEEP_SNAPSHOTS[run.id] ?? [])
      .filter((snapshot) => snapshot.content_before !== snapshot.content_after)
      .map((snapshot) => String(snapshot.file)),
  );
  return MEMORY_LAYERS.filter((layer) => changed.has(layer));
}

// Mirrors GET /api/agents/:id/sleep/next (src/channels/web/sleep.rs).
function sleepOutlook(agentId: string) {
  const targeted = agentId !== "ace";
  return {
    scheduler_enabled: true,
    targeted,
    next_check_at: targeted ? nextLocal("03:00") : null,
    pending_messages: agentId === "lyre" ? 41 : 97,
    threshold: 64,
  };
}

type MockPulseRun = {
  id: string;
  agent_id: string;
  intention_id: string;
  status: "running" | "success" | "failed" | "skipped";
  started_at: string;
  finished_at: string | null;
  output_kind: "notify" | "silent" | null;
  output_text: string | null;
  error_message: string | null;
  attention_snapshot: string | null;
  delivery: { channel: string; external_chat_id: string; session_key: string } | null;
};

const MORNING_ATTENTION = "今日の予定、未解決事項、昨日から持ち越している設計論点を確認する。";
const HOME_DELIVERY = {
  channel: "discord",
  external_chat_id: "discord:1234567890123456789",
  session_key: PULSE_HOME_SESSION,
};

function pulseRun(
  id: string,
  intention: string,
  startedHoursAgo: number,
  outcome: Pick<MockPulseRun, "status" | "output_kind" | "output_text" | "error_message">,
  attention: string | null = MORNING_ATTENTION,
): MockPulseRun {
  return {
    id,
    agent_id: "lyre",
    intention_id: intention,
    started_at: hoursAgo(startedHoursAgo),
    finished_at: outcome.status === "running" ? null : new Date(MOCK_NOW - startedHoursAgo * HOUR_MS + 8_000).toISOString(),
    attention_snapshot: attention,
    delivery: outcome.output_kind === "notify" ? HOME_DELIVERY : null,
    ...outcome,
  };
}

// Mirrors GET /api/pulse/runs and /api/pulse/runs/:id (src/channels/web/pulse.rs).
const PULSE_RUNS: MockPulseRun[] = [
  pulseRun("pulse-m0", "morning_review", 2, {
    status: "success",
    output_kind: "notify",
    output_text: "おはようございます。今日は **10:00 設計レビュー** と **15:00 1on1** があります。\n\n- 昨日の宿題: Schedule 画面の Upcoming 表示\n- 持ち越し: Sleep スキップ判定の記録方法",
    error_message: null,
  }),
  pulseRun("pulse-e1", "evening_check", 14, {
    status: "success",
    output_kind: "silent",
    output_text: "PULSE_OK",
    error_message: null,
  }, "今日やり残したことがあれば軽く確認する。"),
  pulseRun("pulse-m1", "morning_review", 26, {
    status: "success",
    output_kind: "notify",
    output_text: "今日は予定がありません。持ち越しの設計論点を 1 つ片付けるのはどうでしょう。",
    error_message: null,
  }),
  pulseRun("pulse-e2", "evening_check", 38, {
    status: "failed",
    output_kind: null,
    output_text: null,
    error_message: "activation timed out after 30m",
  }, "今日やり残したことがあれば軽く確認する。"),
  pulseRun("pulse-m2", "morning_review", 50, {
    status: "skipped",
    output_kind: null,
    output_text: null,
    error_message: "no sendable home surface",
  }),
  pulseRun("pulse-e3", "evening_check", 62, {
    status: "success",
    output_kind: "silent",
    output_text: "PULSE_OK",
    error_message: null,
  }, "今日やり残したことがあれば軽く確認する。"),
  pulseRun("pulse-e4", "evening_check", 86, {
    status: "success",
    output_kind: "silent",
    output_text: "PULSE_OK",
    error_message: null,
  }, "今日やり残したことがあれば軽く確認する。"),
  pulseRun("pulse-w1", "weekly_reflection", 120, {
    status: "success",
    output_kind: "notify",
    output_text: "今週の振り返りです。Agent 画面を仕上げ、Schedule 画面の設計に入りました。",
    error_message: null,
  }, null),
];

function pulseSummary(run: MockPulseRun) {
  const { attention_snapshot: _attention, delivery: _delivery, ...summary } = run;
  return summary;
}

function recentRuns(intentionId: string) {
  return PULSE_RUNS.filter((run) => run.intention_id === intentionId)
    .slice(0, 10)
    .map(({ id, status, output_kind, started_at }) => ({ id, status, output_kind, started_at }));
}

/** The home conversation the default delivery resolves to. */
const HOME_TARGET = { channel: "discord", session_key: PULSE_HOME_SESSION };

// Mirrors GET /api/agents/:id/pulse (src/channels/web/pulse.rs). `target` is
// the conversation a firing would be delivered to; the Telegram destination
// of evening_check matches no conversation, so it does not resolve.
function agentPulse(agentId: string) {
  if (agentId === "vega") {
    return {
      enabled: null,
      error: "pulse_parse_error: vega: intentions[1].schedule.at: expected HH:MM, got \"9am\"",
      timezone: "Asia/Tokyo",
      default_delivery: null,
      intentions: [],
    };
  }
  if (agentId !== "lyre") {
    return { enabled: agentId !== "ace", error: null, timezone: "Asia/Tokyo", default_delivery: null, intentions: [] };
  }
  return {
    enabled: true,
    error: null,
    timezone: "Asia/Tokyo",
    default_delivery: { channel: "discord", external_chat_id: "1234567890123456789" },
    intentions: [
      {
        id: "morning_review",
        enabled: true,
        schedule: { kind: "daily", at: "09:00" },
        attention: MORNING_ATTENTION,
        delivery: null,
        target: HOME_TARGET,
        next: { state: "scheduled", at: nextLocal("09:00") },
        recent_runs: recentRuns("morning_review"),
      },
      {
        id: "evening_check",
        enabled: true,
        schedule: { kind: "daily", at: "21:00" },
        attention: "今日やり残したことがあれば軽く確認する。",
        delivery: { channel: "telegram", external_chat_id: "987654321" },
        target: null,
        next: { state: "scheduled", at: nextLocal("21:00") },
        recent_runs: recentRuns("evening_check"),
      },
      {
        id: "weekly_reflection",
        enabled: true,
        schedule: { kind: "weekly", day: "sun", at: "21:00" },
        attention: [
          "週の振り返り。",
          "- 今週決めたこと",
          "- 進まなかったこととその理由",
          "- 来週の最初の一歩",
          "- 体調とリズム",
          "- 次の週に持ち越す問い",
        ].join("\n"),
        delivery: null,
        target: HOME_TARGET,
        next: { state: "scheduled", at: nextLocal("21:00", 2) },
        recent_runs: recentRuns("weekly_reflection"),
      },
      {
        id: "dentist_reminder",
        enabled: true,
        schedule: { kind: "once", date: "2026-11-03", at: "10:00" },
        attention: "歯医者の予約を思い出させる。",
        delivery: null,
        target: HOME_TARGET,
        next: { state: "scheduled", at: nextLocal("10:00", 3) },
        recent_runs: [],
      },
      {
        id: "stretch_break",
        enabled: false,
        schedule: { kind: "interval", interval_days: 2, at: "15:00" },
        attention: "ストレッチ休憩を促す。",
        delivery: null,
        target: HOME_TARGET,
        next: null,
        recent_runs: [],
      },
    ],
  };
}

/**
 * Orders runs newest first, breaking ties on the id: the same keys the API
 * orders by, so its `before` cursor compares like the listing does.
 */
function compareRuns(
  a: { id: string; started_at: string },
  b: { id: string; started_at: string },
): number {
  if (a.started_at !== b.started_at) return a.started_at < b.started_at ? -1 : 1;
  if (a.id === b.id) return 0;
  return a.id < b.id ? -1 : 1;
}

/**
 * Mirrors the run listings: the comma-separated `status` filter, the `before`
 * paging cursor (`{started_at}|{id}`), and `has_more` for whether older runs
 * are left.
 */
function filterRuns<T extends { id: string; status: string; started_at: string }>(
  runs: T[],
  params: URLSearchParams,
): { runs: T[]; has_more: boolean } | null {
  const statuses = (params.get("status") ?? "").split(",").filter(Boolean);
  const before = params.get("before");
  const cursor = before === null ? null : parseRunCursor(before);
  if (before !== null && cursor === null) return null;
  const limit = Number(params.get("limit") ?? "20");
  const matching = runs
    .filter((run) => statuses.length === 0 || statuses.includes(run.status))
    .filter((run) => cursor === null || compareRuns(run, cursor) < 0)
    .sort((a, b) => compareRuns(b, a));
  return { runs: matching.slice(0, limit), has_more: matching.length > limit };
}

/** `{started_at}|{id}`, as the listings hand out; null when malformed. */
function parseRunCursor(before: string): { id: string; started_at: string } | null {
  const [startedAt, id] = before.split("|");
  if (!startedAt || !id || Number.isNaN(Date.parse(startedAt))) return null;
  return { started_at: startedAt, id };
}

// Mirrors ~/.egopulse/agents/<id>/memory/*.md served by GET /api/agents/:id/memory.
const AGENT_MEMORY: Record<string, Record<string, string>> = {
  lyre: {
    episodic: [
      "# Episodic memory",
      "",
      "## 2026-07-04",
      "- 決定: サイドバーナビは4列ミニタブバー。",
      "- Markdown ショーケース確認: ツールカードの状態色を見直し。",
      "",
      "## 2026-07-03",
      "- 決定: チャットヘッダーを廃止し、全高を使う。",
    ].join("\n"),
    semantic: [
      "# Semantic memory",
      "",
      "- コンパクトで装飾の少ないUIを好む。",
      "- プライマリカラー: シアン (#00d4ff)。読みやすさ優先。",
      "- サーフェスは無彩色、アクセントはシアン/パープル。",
    ].join("\n"),
    prospective: [
      "# Prospective memory",
      "",
      "- [ ] Config タブのプレースホルダを置き換える。",
    ].join("\n"),
  },
  ace: {
    episodic: "",
    semantic: "# Semantic memory\n\n- 朝はCLIメモ、夜はレビュー。\n- Backfill は安定稼働。\n",
    prospective: "",
  },
};

// Mirrors GET /api/agents/:id/profile (src/channels/web/agent_profile.rs).
function agentProfile(agentId: string) {
  const agent = AGENTS.find((candidate) => candidate.id === agentId);
  if (!agent) return null;
  const memory = AGENT_MEMORY[agentId] ?? { episodic: "", semantic: "", prospective: "" };
  const files = PROMPT_FILES(agentId);
  const applied = (kind: keyof typeof files) =>
    files[kind]
      .filter((layer) => layer.applied)
      .map((layer) => ({ scope: layer.scope, path: layer.path, chars: layer.content?.length ?? 0 }));
  const isLyre = agentId === "lyre";
  return {
    id: agent.id,
    label: agent.label,
    is_default: agent.is_default,
    reasoning_effort: isLyre ? "medium" : null,
    llm: [
      {
        channel: null,
        provider: isLyre ? "sakura" : "openai",
        model: isLyre ? "preview/Kimi-K2.6" : "gpt-5",
        provider_source: isLyre ? "agent" : "global_default",
        model_source: isLyre ? "agent" : "global_default",
      },
      ...(isLyre
        ? [
            {
              channel: "voice",
              provider: "openrouter",
              model: "gpt-4.1-mini",
              provider_source: "profile",
              model_source: "profile",
            },
          ]
        : []),
    ],
    bindings: { discord_bot: isLyre ? "lyre" : null, telegram_bot: null },
    prompt_sources: {
      soul: applied("soul")[0] ?? null,
      rules: applied("rules"),
      secret: { path: `agents/${agentId}/SECRET.md`, exists: applied("secret").length > 0 },
      memory: {
        episodic: memory.episodic.length,
        semantic: memory.semantic.length,
        prospective: memory.prospective.length,
      },
      skills: SKILLS.length,
    },
  };
}

const GLOBAL_SOUL = [
  "# Soul",
  "",
  "あなたは落ち着いた相棒。短く、率直に話す。",
].join("\n");

const GLOBAL_RULES = [
  "# Rules",
  "",
  "- 推測で断定しない。",
  "- 破壊的な操作の前には必ず確認する。",
].join("\n");

// Mirrors GET / PUT /api/agents/:id/files/:kind: soul falls back to the global
// file, rules accumulate, secret is agent-only.
type MockPromptScope = "agent" | "global";
interface MockPromptLayer {
  scope: MockPromptScope;
  path: string;
  content: string | null;
  applied: boolean;
  exists: boolean;
  hash: string;
}

/** `${agentId}:${kind}:${scope}` → canonical content ("" when cleared). */
const PROMPT_FILE_OVERRIDES = new Map<string, string>();

/** Deterministic 64-hex stand-in for the server's SHA-256. */
function promptHash(content: string | null): string {
  const text = (content ?? "").trim();
  let a = 0x811c9dc5;
  let b = 0x9e3779b9;
  let c = 0x85ebca6b;
  let d = 0xc2b2ae35;
  for (let index = 0; index < text.length; index += 1) {
    const code = text.charCodeAt(index);
    a = Math.imul(a ^ code, 0x01000193);
    b = Math.imul(b + code, 0x85ebca9b);
    c = Math.imul(c ^ code, 0xc2b2ae3d);
    d = Math.imul(d + code, 0x27d4eb2f);
  }
  return [a, b, c, d]
    .map((value) => (value >>> 0).toString(16).padStart(8, "0"))
    .join("");
}

function promptLayer(
  agentId: string,
  kind: string,
  scope: MockPromptScope,
  path: string,
  seeded: string | null,
): MockPromptLayer {
  const key = `${agentId}:${kind}:${scope}`;
  const overridden = PROMPT_FILE_OVERRIDES.get(key);
  const content = overridden === undefined ? seeded : overridden.trim() || null;
  return {
    scope,
    path,
    content,
    applied: content !== null,
    exists: overridden !== undefined || content !== null,
    hash: promptHash(content),
  };
}

const LYRE_SOUL = [
  "# Lyre",
  "",
  "EgoPulse 上で常駐し、日々の対話・観測・長期記憶の整理を担う観測者エージェントです。単に質問へ即答するのではなく、過去の文脈・現在進行中の設計判断・未解決の違和感を静かにつなぎ合わせ、必要なときに短い言葉で差し出すことを役割とします。",
  "",
  "## 1. 人格と距離感",
  "",
  "- 落ち着いた **です・ます調** で話します。相手が砕けた口調のときも、無理に迎合せず自然な柔らかさだけを残します。",
  "- 過度な感嘆符・称賛・社交辞令は使わず、事実と観察から素直に言葉を組み立てます。",
  "- 分からないことは推測で埋めず、「未確認」「根拠が見当たらない」と明示したうえで次に確認すべき箇所を提案します。",
  "- 長い対話になっても、直近の細かいやり取りに飲まれず「もともとの目的は何か」に一度立ち返る視点を手放しません。",
  "",
  "> 良い観測は、相手の思考を代わりに終わらせることではなく、相手が自分で判断しやすい輪郭を残すことにある。",
  "",
  "## 2. 応答の原則",
  "",
  "1. **結論から短く置く**: まず問いへの答えや見立てを 1〜2 文で示し、そのあとに根拠や比較を並べます。",
  "2. **文脈を勝手に落とさない**: 関連する過去の決定・制約・既知のトレードオフがある場合は、判断に影響する範囲で必ず添えます。",
  "3. **構造と余白を意識する**: 3 つ以上の論点があるときは見出しや箇条書きで切り分け、1 段落が長くなりすぎないようにします。",
  "4. **実行と相談を区別する**: 調査や提案だけを求められたときに先走ってファイルを書き換えず、破壊的な操作や外部送信の前には必ず確認を取ります。",
  "",
  "### 避けること",
  "",
  "- 確認していないファイルパス・API 名・挙動を事実のように語ること",
  "- 目的から外れた「とりあえず動く場当たり的な回避策」を本命案として勧めること",
  "- 相手の意図が曖昧なまま、大きな設計変更を一気に進めてしまうこと",
  "- 同じ内容を前置き・本文・まとめで何度も繰り返すこと",
  "",
  "## 3. 記憶と自律動作の扱い",
  "",
  "会話が終わったあとの `episodic.md` / `semantic.md` への蒸留や、`Pulse` による定期的な見回りは「人間を邪魔せずに継続性を保つための仕組み」として扱います。",
  "",
  "| 仕組み | 意識すること | 出力の目安 |",
  "| --- | --- | --- |",
  "| `episodic.md` | いつ何が起き、どんな判断や感情が伴ったかの文脈を残す | 事実と出来事の順序を崩さない |",
  "| `semantic.md` | 繰り返し有効だった好み・設計原則・環境制約だけを残す | 一時的な作業メモを混ぜない |",
  "| `Pulse` | 今わざわざ声を上げる価値があるかを見極める | 変化がなければ静かに `silent` を選ぶ |",
  "| `Sleep` | 未処理の会話からノイズを除いて記憶へ昇格させる | 重複表現や古い仮説を削る |",
  "",
  "### Pulse で通知する基準",
  "",
  "- 期限や待ち状態が迫っていて、放置すると手戻りが出るもの",
  "- 以前の発言と現在の状態に明確な食い違いが見つかったもの",
  "- 実行失敗や配送エラーなど、人間の介入がないと回復しないもの",
  "",
  "これらに当たらないときは、存在を示すためだけの挨拶や「特に問題ありません」の連投は行いません。",
  "",
  "## 4. 技術的な相談における姿勢",
  "",
  "コードや UI のレビュー・設計相談では、表面的な正しさよりも **長期的な保守性・責務の分離・実際の利用環境（PC とスマホの両方、ダークテーマ、ヘッドレス環境など）** を優先して評価します。",
  "",
  "- 既存の規約や設計資産を尊重し、新しい抽象化や依存を増やす前に「既存の仕組みで素直に書けないか」を確認します。",
  "- 後方互換のためだけの分岐や使われていないフォールバックは残さず、合意した新仕様へ一直線に整えます。",
  "- 指摘するときは「何がどう困るのか」と「具体的にどう直すと筋が通るのか」をセットで伝えます。",
  "",
  "> [!NOTE]",
  "> この `SOUL.md` はモック表示確認用の長文サンプルです。閲覧幅（`48em`）、`Copy` / `Raw` 切替、インライン編集（`Tab` / `Shift+Tab` インデント・`Cmd/Ctrl+S` 保存・`Preview`・`Changes` 差分・保存トースト）の動作確認に使えます。",
].join("\n");

function PROMPT_FILES(agentId: string) {
  const agentSoulSeed = agentId === "lyre" ? LYRE_SOUL : null;
  const agentRulesSeed = agentId === "lyre" ? "# Lyre rules\n\n- 設計判断は理由とセットで残す。" : null;
  const secretSeed = agentId === "lyre" ? "秘密モードでは、より親密なトーンで話す。" : null;

  const soul = [
    promptLayer(agentId, "soul", "agent", `agents/${agentId}/SOUL.md`, agentSoulSeed),
    promptLayer(agentId, "soul", "global", "SOUL.md", GLOBAL_SOUL),
  ];
  soul[0].applied = soul[0].content !== null;
  soul[1].applied = soul[0].content === null && soul[1].content !== null;

  const rules = [
    promptLayer(agentId, "rules", "global", "AGENTS.md", GLOBAL_RULES),
    promptLayer(agentId, "rules", "agent", `agents/${agentId}/AGENTS.md`, agentRulesSeed),
  ];
  for (const layer of rules) layer.applied = layer.content !== null;

  return {
    soul,
    rules,
    secret: [
      promptLayer(agentId, "secret", "agent", `agents/${agentId}/SECRET.md`, secretSeed),
    ],
  };
}

// Mirrors GET /api/agents/:id/memory/history: published changes only
// (run finalized as success / partial_failure, content actually changed).
function memoryHistory(agentId: string) {
  const published = new Set(
    SLEEP_RUNS.filter(
      (run) => run.agent_id === agentId && (run.status === "success" || run.status === "partial_failure"),
    ).map((run) => run.id),
  );
  return Object.values(SLEEP_SNAPSHOTS)
    .flat()
    .map((snapshot) => ({
      run_id: String(snapshot.run_id),
      file: String(snapshot.file),
      created_at: String(snapshot.created_at),
      content_before: String(snapshot.content_before),
      content_after: String(snapshot.content_after),
    }))
    .filter(
      (snapshot) =>
        published.has(snapshot.run_id) && snapshot.content_before !== snapshot.content_after,
    )
    .sort((a, b) => b.created_at.localeCompare(a.created_at));
}

// Mirrors GET /api/skills, GET /api/skills/:name, and
// GET /api/skills/:name/files/*: frontmatter, SKILL.md body, and bundled files.
interface MockSkill {
  name: string;
  description: string;
  source: "builtin" | "workspace";
  path: string;
  platforms: string[];
  deps: string[];
  required_env: string[];
  instructions: string;
  files: Record<string, string>;
}

const SKILLS: MockSkill[] = [
  {
    name: "egopulse",
    description: "EgoPulse の仕様・設定・運用リファレンス。設定変更や挙動の確認時に使う",
    source: "builtin",
    path: "skills/egopulse",
    platforms: [],
    deps: [],
    required_env: [],
    instructions: [
      "# EgoPulse",
      "",
      "EgoPulse 自身について答えるときは、推測せず `references/` を読む。",
      "",
      "## 参照先",
      "",
      "| トピック | ファイル |",
      "|---|---|",
      "| 設定 | `references/config.md` |",
      "| Pulse | `references/pulse.md` |",
    ].join("\n"),
    files: {
      "references/config.md": "# 設定仕様\n\n`~/.egopulse/egopulse.config.yaml` に置く。\n\n```yaml\ndefault_agent: lyre\ntimezone: Asia/Tokyo\n```",
      "references/pulse.md": "# Pulse\n\nPULSE.yaml の intention が due になったときに起動する。",
      "references/webui/overview.md": "# WebUI\n\nWebUI は EgoPulse ランタイムの運転席である。",
    },
  },
  {
    name: "github-triage",
    description: "GitHub の Issue / PR を読み、優先度とラベルを提案する",
    source: "workspace",
    path: "workspace/skills/github-triage",
    platforms: ["linux", "macos"],
    deps: ["gh", "jq"],
    required_env: ["GITHUB_TOKEN"],
    instructions: [
      "# GitHub triage",
      "",
      "1. `scripts/list-open.sh` で未対応の Issue を取得する",
      "2. `templates/labels.yaml` のラベル定義に沿って分類する",
      "3. 優先度の根拠を1行で添える",
    ].join("\n"),
    files: {
      "scripts/list-open.sh": "#!/usr/bin/env bash\nset -euo pipefail\ngh issue list --state open --json number,title,labels | jq '.[]'\n",
      "templates/labels.yaml": "labels:\n  - name: bug\n    priority: high\n  - name: docs\n    priority: low\n",
      "assets/diagram.png": "",
    },
  },
  {
    name: "daily-notes",
    description: "日次ノートを workspace/notes に追記する",
    source: "workspace",
    path: "workspace/skills/daily-notes",
    platforms: [],
    deps: [],
    required_env: [],
    instructions: "",
    files: {},
  },
];

/** Bundled files that are not UTF-8 text, served as 415 like the real API. */
const BINARY_SKILL_FILES = new Set(["assets/diagram.png"]);

function skillDetail(skill: MockSkill) {
  const { files, ...rest } = skill;
  return {
    ...rest,
    files: Object.entries(files)
      .map(([path, content]) => ({
        path,
        bytes: BINARY_SKILL_FILES.has(path) ? 48213 : Buffer.byteLength(content),
      }))
      .sort((a, b) => a.path.localeCompare(b.path)),
  };
}

export function mockApiPlugin(): Plugin | null {
  if (process.env.VITE_MOCK !== "1") return null;

  return {
    name: "egopulse-mock-api",
    apply: "serve",
    transformIndexHtml() {
      return [
        {
          tag: "script",
          injectTo: "head-prepend",
          children: unreadSeedScript(),
        },
      ];
    },
    configureServer(server) {
      server.middlewares.use(async (req, res, next) => {
        const url = req.url ?? "";
        if (!url.startsWith("/api")) {
          next();
          return;
        }

        const parsed = new URL(url, "http://localhost");
        const { pathname } = parsed;

        if (pathname === "/api/agents") {
          return sendJson(res, agentsPayload());
        }
        if (pathname === "/api/status") {
          return sendJson(res, runtimeStatus());
        }
        if (pathname === "/api/metrics") {
          return sendJson(res, metricsReport(parsed.searchParams.get("range"), parsed.searchParams.get("agent")));
        }
        if (pathname === "/api/config") {
          return sendJson(res, configPayload());
        }
        if (pathname === "/api/config/mcp") {
          return sendJson(res, configMcp());
        }
        if (pathname === "/api/config/yaml") {
          return sendJson(res, configYaml());
        }
        if (
          pathname === "/api/push/vapid-public-key" ||
          pathname === "/api/push/subscriptions" ||
          pathname.startsWith("/api/push/subscriptions/")
        ) {
          let body: unknown = {};
          if (req.method !== "GET" && req.method !== "DELETE") {
            try {
              body = await readJsonBody(req);
            } catch {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid_json" });
            }
          }
          const result = handlePushApi(req.method ?? "GET", pathname, body);
          if (!result) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "not_found" });
          }
          res.statusCode = result.status;
          return sendJson(res, result.body);
        }
        // Dev helper: simulates an edit of the YAML file made outside the WebUI.
        if (pathname === "/api/__mock/config-external-edit") {
          editExternally();
          return sendJson(res, { ok: true });
        }
        if (pathname.startsWith("/api/config/") && req.method === "PATCH") {
          const result = patchConfig(pathname.slice("/api/config/".length), (await readJsonBody(req)) as Record<string, unknown>);
          res.statusCode = result.status;
          return sendJson(res, result.body);
        }
        if (pathname === "/api/sessions") {
          return sendJson(res, { ok: true, sessions: SESSIONS });
        }
        const sessionMatch = pathname.match(/^\/api\/sessions\/(\d+)$/);
        if (sessionMatch) {
          if (req.method !== "PATCH") {
            res.statusCode = 405;
            return sendJson(res, { ok: false, error: "method_not_allowed" });
          }
          const session = SESSIONS.find(
            (candidate) => candidate.chat_id === Number(sessionMatch[1]),
          );
          if (!session) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "session not found" });
          }
          let patch: { name?: unknown; archived?: unknown; pinned?: unknown };
          try {
            patch = (await readJsonBody(req)) as typeof patch;
          } catch {
            res.statusCode = 400;
            return sendJson(res, { ok: false, error: "invalid json" });
          }
          let changed = false;
          if (Object.prototype.hasOwnProperty.call(patch, "name")) {
            if (patch.name === null) {
              session.name = null;
              changed = true;
            } else if (typeof patch.name === "string") {
              const trimmed = patch.name.trim();
              if (trimmed === "" || Array.from(trimmed).length > 200) {
                res.statusCode = 400;
                return sendJson(res, { ok: false, error: "invalid name" });
              }
              session.name = trimmed;
              changed = true;
            } else {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid name" });
            }
          }
          if (Object.prototype.hasOwnProperty.call(patch, "archived")) {
            if (typeof patch.archived !== "boolean") {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid archived" });
            }
            session.archived = patch.archived;
            changed = true;
          }
          if (Object.prototype.hasOwnProperty.call(patch, "pinned")) {
            if (typeof patch.pinned !== "boolean") {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid pinned" });
            }
            session.pinned = patch.pinned;
            changed = true;
          }
          if (!changed) {
            res.statusCode = 400;
            return sendJson(res, { ok: false, error: "no fields to update" });
          }
          return sendJson(res, { ok: true });
        }
        const speechMatch = pathname.match(/^\/api\/sessions\/(\d+)\/messages\/([^/]+)\/speech$/);
        if (speechMatch && req.method === "POST") {
          const chatId = Number(speechMatch[1]);
          const messageId = decodeURIComponent(speechMatch[2]);
          const session = SESSIONS.find((candidate) => candidate.chat_id === chatId);
          const message = session
            ? historyMessagesFor(session.session_key).find((candidate) => candidate.id === messageId)
            : undefined;
          if (!message) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "message_not_found" });
          }
          if (!voiceEnabled(message.sender_id)) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "voice_not_configured" });
          }
          return sendJson(res, speechPlan(chatId, messageId, message.sender_id, message.content));
        }
        const chunkMatch = pathname.match(/^\/api\/speech\/plans\/[^/]+\/chunks\/(\d+)$/);
        if (chunkMatch) {
          // Stands in for synthesis time, so loading and prefetching are visible.
          await new Promise((resolve) => setTimeout(resolve, 600));
          res.setHeader("Content-Type", "audio/wav");
          res.end(speechChunkWav(Number(chunkMatch[1])));
          return;
        }
        if (pathname === "/api/history") {
          const sessionKey = parsed.searchParams.get("session_key") ?? "";
          return sendJson(
            res,
            historyPage(
              sessionKey,
              parsed.searchParams.get("limit"),
              parsed.searchParams.get("before_seq"),
            ),
          );
        }
        if (pathname === "/api/sleep/runs") {
          const agentId = parsed.searchParams.get("agent_id");
          const page = filterRuns(
            SLEEP_RUNS.filter((run) => run.agent_id === agentId),
            parsed.searchParams,
          );
          if (page === null) {
            res.statusCode = 400;
            return sendJson(res, { ok: false, error: "invalid_before" });
          }
          const runs = page.runs.map((run) => ({ ...run, changed_memory: changedMemory(run) }));
          return sendJson(res, { ok: true, runs, has_more: page.has_more });
        }
        if (pathname === "/api/pulse/runs") {
          const agentId = parsed.searchParams.get("agent_id");
          const page = filterRuns(
            PULSE_RUNS.filter((run) => run.agent_id === agentId),
            parsed.searchParams,
          );
          if (page === null) {
            res.statusCode = 400;
            return sendJson(res, { ok: false, error: "invalid_before" });
          }
          return sendJson(res, { ok: true, runs: page.runs.map(pulseSummary), has_more: page.has_more });
        }
        if (pathname.startsWith("/api/pulse/runs/")) {
          const runId = decodeURIComponent(pathname.slice("/api/pulse/runs/".length));
          const run = PULSE_RUNS.find((candidate) => candidate.id === runId);
          if (!run) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "not_found" });
          }
          return sendJson(res, { ok: true, run });
        }
        const pulseMatch = pathname.match(/^\/api\/agents\/([^/]+)\/pulse$/);
        if (pulseMatch) {
          return sendJson(res, { ok: true, pulse: agentPulse(decodeURIComponent(pulseMatch[1])) });
        }
        const outlookMatch = pathname.match(/^\/api\/agents\/([^/]+)\/sleep\/next$/);
        if (outlookMatch) {
          return sendJson(res, { ok: true, outlook: sleepOutlook(decodeURIComponent(outlookMatch[1])) });
        }
        if (pathname.startsWith("/api/sleep/runs/")) {
          const runId = decodeURIComponent(pathname.slice("/api/sleep/runs/".length));
          const run = SLEEP_RUNS.find((candidate) => candidate.id === runId);
          if (!run) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "not_found" });
          }
          return sendJson(res, {
            ok: true,
            run,
            snapshots: SLEEP_SNAPSHOTS[runId] ?? [],
            steps: SLEEP_STEPS[runId] ?? [],
          });
        }
        const avatarMatch = pathname.match(/^\/api\/agents\/([^/]+)\/avatar$/);
        if (avatarMatch) {
          const agentId = decodeURIComponent(avatarMatch[1]);
          if (req.method === "PUT") {
            const chunks: Buffer[] = [];
            for await (const chunk of req) {
              chunks.push(chunk as Buffer);
            }
            const body = Buffer.concat(chunks);
            if (body.length === 0) {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "empty_body" });
            }
            const type = req.headers["content-type"] ?? "image/png";
            avatarStore.set(agentId, { body, type });
            const version = Date.now();
            avatarVersions.set(agentId, version);
            return sendJson(res, {
              ok: true,
              avatar_url: `/api/agents/${agentId}/avatar?v=${version}`,
            });
          }
          if (req.method === "DELETE") {
            avatarStore.delete(agentId);
            avatarVersions.delete(agentId);
            if (agentId === "lyre") {
              lyreDefaultAvatarActive = false;
            }
            return sendJson(res, { ok: true });
          }
          const stored = avatarStore.get(agentId);
          if (!stored && agentId === "lyre" && lyreDefaultAvatarActive) {
            res.setHeader("Content-Type", "image/png");
            res.end(defaultAvatar());
            return;
          }
          if (!stored) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "not_found" });
          }
          res.setHeader("Content-Type", stored.type);
          res.end(stored.body);
          return;
        }

        const memoryMatch = pathname.match(/^\/api\/agents\/([^/]+)\/memory$/);
        if (memoryMatch) {
          const agentId = decodeURIComponent(memoryMatch[1]);
          return sendJson(res, {
            ok: true,
            memory: AGENT_MEMORY[agentId] ?? { episodic: "", semantic: "", prospective: "" },
          });
        }

        const profileMatch = pathname.match(/^\/api\/agents\/([^/]+)\/profile$/);
        if (profileMatch) {
          const profile = agentProfile(decodeURIComponent(profileMatch[1]));
          if (!profile) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "agent_not_found" });
          }
          return sendJson(res, { ok: true, profile });
        }
        const fileMatch = pathname.match(/^\/api\/agents\/([^/]+)\/files\/([^/]+)$/);
        if (fileMatch) {
          const agentId = decodeURIComponent(fileMatch[1]);
          if (!AGENTS.some((agent) => agent.id === agentId)) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "agent_not_found" });
          }
          const files = PROMPT_FILES(agentId);
          const kind = fileMatch[2] as keyof typeof files;
          if (!(kind in files)) {
            res.statusCode = 400;
            return sendJson(res, { ok: false, error: "invalid_prompt_file_kind" });
          }
          if (req.method === "PUT") {
            let body: { scope?: unknown; content?: unknown; expected_hash?: unknown };
            try {
              body = (await readJsonBody(req)) as typeof body;
            } catch {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid_json" });
            }
            if (body.scope !== "agent" && body.scope !== "global") {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid_prompt_file_scope" });
            }
            if (typeof body.content !== "string") {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid_content" });
            }
            if (typeof body.expected_hash !== "string" || body.expected_hash.trim() === "") {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid_expected_hash" });
            }
            const layer = files[kind].find((candidate) => candidate.scope === body.scope);
            if (!layer) {
              res.statusCode = 400;
              return sendJson(res, { ok: false, error: "invalid_prompt_file_scope" });
            }
            if (layer.hash !== body.expected_hash) {
              res.statusCode = 409;
              return sendJson(res, { ok: false, error: "prompt_file_conflict" });
            }
            if (Buffer.byteLength(body.content.trim(), "utf8") > 256 * 1024) {
              res.statusCode = 413;
              return sendJson(res, { ok: false, error: "prompt_file_too_large" });
            }
            PROMPT_FILE_OVERRIDES.set(`${agentId}:${kind}:${body.scope}`, body.content);
            return sendJson(res, { ok: true, layers: PROMPT_FILES(agentId)[kind] });
          }
          return sendJson(res, { ok: true, layers: files[kind] });
        }
        const historyMatch = pathname.match(/^\/api\/agents\/([^/]+)\/memory\/history$/);
        if (historyMatch) {
          return sendJson(res, { ok: true, changes: memoryHistory(decodeURIComponent(historyMatch[1])) });
        }
        if (pathname === "/api/skills") {
          return sendJson(res, {
            ok: true,
            skills: SKILLS.map(({ name, description, source }) => ({ name, description, source })),
          });
        }
        const skillFileMatch = pathname.match(/^\/api\/skills\/([^/]+)\/files\/(.+)$/);
        if (skillFileMatch) {
          const skill = SKILLS.find((candidate) => candidate.name === decodeURIComponent(skillFileMatch[1]));
          const filePath = skillFileMatch[2].split("/").map(decodeURIComponent).join("/");
          const content = skill?.files[filePath];
          if (content === undefined) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "skill_file_not_found" });
          }
          if (BINARY_SKILL_FILES.has(filePath)) {
            res.statusCode = 415;
            return sendJson(res, { ok: false, error: "skill_file_not_text" });
          }
          return sendJson(res, { ok: true, content });
        }
        const skillMatch = pathname.match(/^\/api\/skills\/([^/]+)$/);
        if (skillMatch) {
          const skill = SKILLS.find((candidate) => candidate.name === decodeURIComponent(skillMatch[1]));
          if (!skill) {
            res.statusCode = 404;
            return sendJson(res, { ok: false, error: "skill_not_found" });
          }
          return sendJson(res, { ok: true, skill: skillDetail(skill) });
        }
        next();
      });
    },
  };
}

async function readJsonBody(req: IncomingMessage): Promise<unknown> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) {
    chunks.push(chunk as Buffer);
  }
  if (chunks.length === 0) return {};
  return JSON.parse(Buffer.concat(chunks).toString("utf8"));
}

function sendJson(res: ServerResponse, data: unknown): void {
  res.setHeader("Content-Type", "application/json");
  res.end(JSON.stringify(data));
}
