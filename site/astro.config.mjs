import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";

export default defineConfig({
  site: "https://endo-ly.github.io",
  base: "/egopulse",
  trailingSlash: "always",
  integrations: [
    starlight({
      title: "EgoPulse",
      components: {
        Head: "./src/components/Head.astro",
      },
      social: [
        {
          icon: "github",
          label: "GitHub",
          href: "https://github.com/endo-ly/egopulse",
        },
      ],
      defaultLocale: "root",
      locales: {
        root: { label: "日本語", lang: "ja" },
      },
      customCss: ["./src/styles/custom.css"],
      sidebar: [
        {
          label: "ガイド・リファレンス",
          items: [
            { label: "インストール・運用", link: "deploy" },
            { label: "コマンド", link: "commands" },
            { label: "設定仕様", link: "config" },
            { label: "ディレクトリ構成", link: "directory" },
            { label: "チャネル仕様", link: "channels" },
            { label: "ツール・MCP", link: "tools" },
            { label: "セキュリティ", link: "security" },
            { label: "Pulse", link: "pulse" },
            { label: "Sleep Batch", link: "sleep" },
          ],
        },
        {
          label: "内部設計・開発",
          items: [
            { label: "全体設計", link: "architecture" },
            { label: "セッションライフサイクル", link: "session-lifecycle" },
            { label: "System Prompt", link: "system-prompt" },
            { label: "HTTP API", link: "api" },
            { label: "DB スキーマ", link: "db" },
          ],
        },
      ],
    }),
  ],
});
