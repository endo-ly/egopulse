import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";

export default defineConfig({
  site: "https://endo-ly.github.io",
  base: "/egopulse",
  trailingSlash: "always",
  integrations: [
    starlight({
      title: "EgoPulse",
      logo: {
        dark: "./src/assets/logo-dark.svg",
        light: "./src/assets/logo-light.svg",
        alt: "",
      },
      components: {
        Head: "./src/components/Head.astro",
        PageTitle: "./src/components/PageTitle.astro",
        ThemeSelect: "./src/components/ThemeSelect.astro",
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
      expressiveCode: {
        themes: ["github-dark-default", "github-light-default"],
        defaultProps: {
          frame: "code",
        },
        styleOverrides: {
          borderRadius: "6px",
          borderColor: "var(--sl-color-hairline-light)",
          codeFontFamily: "var(--sl-font-mono)",
          codeFontSize: "0.8125rem",
          codeLineHeight: "1.6",
          frames: {
            frameBoxShadowCssValue: "none",
          },
        },
      },
      customCss: ["./src/styles/custom.css"],
      sidebar: [
        {
          label: "Guide",
          items: [
            { label: "Install & Deploy", link: "deploy" },
            { label: "Commands", link: "commands" },
            { label: "Configuration", link: "config" },
            { label: "Directory Layout", link: "directory" },
            { label: "Channels", link: "channels" },
            { label: "Tools & MCP", link: "tools" },
            { label: "Speech", link: "speech" },
            { label: "Security", link: "security" },
            { label: "Pulse", link: "pulse" },
            { label: "Sleep Batch", link: "sleep" },
          ],
        },
        {
          label: "Internals",
          items: [
            { label: "Architecture", link: "architecture" },
            { label: "Session Lifecycle", link: "session-lifecycle" },
            { label: "System Prompt", link: "system-prompt" },
            { label: "HTTP API", link: "api" },
            { label: "DB Schema", link: "db" },
          ],
        },
      ],
    }),
  ],
});
