import { describe, it, expect, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MarkdownRenderer } from "../MarkdownRenderer";

vi.mock("mermaid", () => ({
  default: {
    initialize: vi.fn(),
    render: vi.fn(async (_id: string, code: string) => {
      if (code.includes("INVALID")) {
        throw new Error("syntax error");
      }
      return { svg: "<svg data-testid=\"mermaid-svg\"><text>ok</text></svg>" };
    }),
  },
}));

describe("MarkdownRenderer", () => {
  it("markdown_renders_elements_and_code_block_has_header_and_copy", () => {
    const md = "# Title\n\n- item1\n- item2\n\n```js\nconsole.log('hi');\n```";
    const { container } = render(<MarkdownRenderer content={md} />);

    const h1 = container.querySelector("h1");
    expect(h1?.textContent).toBe("Title");

    const ul = container.querySelector("ul");
    expect(ul).toBeTruthy();

    const items = container.querySelectorAll("li");
    expect(items.length).toBe(2);

    const codeBlock = container.querySelector(".code-block");
    expect(codeBlock).toBeTruthy();
    expect(codeBlock?.querySelector(".code-block-lang")?.textContent).toBe("js");
    expect(codeBlock?.querySelector(".code-block-copy")).toBeTruthy();
    expect(codeBlock?.querySelector("pre")).toBeTruthy();
  });

  it("markdown_wraps_table_for_horizontal_scroll", () => {
    const md = "| A | B |\n|---|---|\n| 1 | 2 |";
    const { container } = render(<MarkdownRenderer content={md} />);

    const wrap = container.querySelector(".markdown-table-wrap");
    expect(wrap?.querySelector("table")).toBeTruthy();
  });

  it("markdown_opens_external_links_in_new_tab_only", () => {
    // Arrange
    const md = "[Docs](https://example.com) and [Section](#overview)";

    // Act
    const { container } = render(<MarkdownRenderer content={md} />);
    const links = container.querySelectorAll("a");

    // Assert
    expect(links).toHaveLength(2);
    expect(links[0].getAttribute("target")).toBe("_blank");
    expect(links[0].getAttribute("rel")).toBe("noopener noreferrer");
    expect(links[1].getAttribute("target")).toBeNull();
    expect(links[1].getAttribute("rel")).toBeNull();
  });

  it("code_block_copy_shows_failed_when_copy_fails", async () => {
    // Arrange
    const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    const originalExecCommand = Object.getOwnPropertyDescriptor(document, "execCommand");
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      writable: true,
      value: undefined,
    });
    Object.defineProperty(document, "execCommand", {
      configurable: true,
      writable: true,
      value: vi.fn().mockReturnValue(false),
    });

    try {
      // Act
      const { container } = render(<MarkdownRenderer content={"```\nhello\n```"} />);
      const copyBtn = container.querySelector(".code-block-copy") as HTMLButtonElement;
      fireEvent.click(copyBtn);
      await new Promise((r) => setTimeout(r, 0));

      // Assert
      expect(copyBtn.textContent).toBe("Failed");
    } finally {
      if (originalClipboard) {
        Object.defineProperty(navigator, "clipboard", originalClipboard);
      } else {
        delete (navigator as { clipboard?: unknown }).clipboard;
      }
      if (originalExecCommand) {
        Object.defineProperty(document, "execCommand", originalExecCommand);
      } else {
        delete (document as { execCommand?: unknown }).execCommand;
      }
    }
  });

  it("code_block_copy_calls_clipboard", async () => {
    // Arrange
    const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      writable: true,
      value: { writeText },
    });

    try {
      const md = "```\nhello world\n```";
      const { container } = render(<MarkdownRenderer content={md} />);

      // Act
      const copyBtn = container.querySelector(".code-block-copy") as HTMLButtonElement;
      fireEvent.click(copyBtn);
      await new Promise((r) => setTimeout(r, 0));

      // Assert
      expect(writeText).toHaveBeenCalled();
      expect(writeText.mock.calls[0][0]).toContain("hello world");
      expect(copyBtn.textContent).toBe("Copied");
    } finally {
      if (originalClipboard) {
        Object.defineProperty(navigator, "clipboard", originalClipboard);
      } else {
        delete (navigator as { clipboard?: unknown }).clipboard;
      }
    }
  });

  it("code_block_fold_respects_line_threshold", () => {
    const cases = [
      {
        content:
          "```\n" +
          Array.from({ length: 25 }, (_, i) => `line ${i}`).join("\n") +
          "\n```",
        folds: true,
      },
      { content: "```\nline1\nline2\n```", folds: false },
    ];

    for (const { content, folds } of cases) {
      const { container } = render(<MarkdownRenderer content={content} />);
      const foldButton = container.querySelector(".code-block-fold");
      if (folds) {
        expect(foldButton).toBeTruthy();
        expect(foldButton?.textContent).toContain("Show all (25 lines)");
        expect(foldButton?.getAttribute("aria-expanded")).toBe("false");
        expect(container.querySelector(".code-block-collapsed")).toBeTruthy();
        expect(foldButton?.closest(".code-block-collapsed")).toBeNull();
        fireEvent.click(foldButton!);
        const toggled = container.querySelector(".code-block-fold");
        expect(toggled?.textContent).toBe("Collapse");
        expect(toggled?.getAttribute("aria-expanded")).toBe("true");
        expect(container.querySelector(".code-block-collapsed")).toBeNull();
      } else {
        expect(foldButton).toBeFalsy();
      }
      cleanup();
    }
  });

  it("markdown_renders_h5_h6_and_footnotes", () => {
    // Arrange
    const md = "##### H5\n\n###### H6\n\nRef[^1].\n\n[^1]: Footnote body.";

    // Act
    const { container } = render(<MarkdownRenderer content={md} />);

    // Assert
    expect(container.querySelector("h5")?.textContent).toBe("H5");
    expect(container.querySelector("h6")?.textContent).toBe("H6");
    expect(container.querySelector("a[data-footnote-ref]")).toBeTruthy();
    expect(container.querySelector("section.footnotes")?.textContent).toContain(
      "Footnote body.",
    );
  });

  it("markdown_renders_callouts_and_preserves_plain_blockquote", () => {
    // Arrange
    const md = [
      "> [!NOTE]\n> Same paragraph note.",
      "",
      "> [!TIP]\n>\n> Separate paragraph tip.",
      "",
      "> [!WARNING]\n> **Bold** warning.",
      "",
      "> [!NOTE] inline text stays a quote.",
      "",
      "> Plain quote.",
    ].join("\n");

    // Act
    const { container } = render(<MarkdownRenderer content={md} />);

    // Assert
    expect(container.querySelector(".markdown-callout-note")?.textContent).toContain(
      "Same paragraph note.",
    );
    expect(container.querySelector(".markdown-callout-tip")?.textContent).toContain(
      "Separate paragraph tip.",
    );
    const warning = container.querySelector(".markdown-callout-warning");
    expect(warning?.querySelector("strong")?.textContent).toBe("Bold");
    const quotes = Array.from(container.querySelectorAll("blockquote")).map(
      (q) => q.textContent?.trim(),
    );
    expect(quotes).toEqual([
      "[!NOTE] inline text stays a quote.",
      "Plain quote.",
    ]);
  });

  it("code_block_wrap_toggle_and_diff_class", () => {
    // Arrange
    const md = "```diff\n- old\n+ new\n```";

    // Act
    const { container } = render(<MarkdownRenderer content={md} />);
    const block = container.querySelector(".code-block");
    const wrapBtn = container.querySelector(".code-block-action") as HTMLButtonElement;

    // Assert
    expect(block?.classList.contains("code-block-diff")).toBe(true);
    expect(wrapBtn.getAttribute("aria-pressed")).toBe("false");
    fireEvent.click(wrapBtn);
    expect(wrapBtn.getAttribute("aria-pressed")).toBe("true");
    expect(wrapBtn.textContent).toBe("No wrap");
    expect(container.querySelector(".code-block-wrapped")).toBeTruthy();
  });

  it("markdown_renders_katex_math_without_code_block_wrapper", () => {
    // Arrange
    const md = "Inline $E = mc^2$ here.\n\n$$\n\\frac{1}{2}\n$$";

    // Act
    const { container } = render(<MarkdownRenderer content={md} />);

    // Assert
    expect(container.querySelectorAll(".katex").length).toBeGreaterThanOrEqual(2);
    expect(container.querySelector(".katex-display")).toBeTruthy();
    expect(container.querySelector(".code-block")).toBeNull();
  });

  it("mermaid_block_renders_diagram_and_toggles_source", async () => {
    // Arrange
    const md = "```mermaid\nflowchart LR\n  A --> B\n```";

    // Act
    const { container } = render(<MarkdownRenderer content={md} />);

    // Assert
    await waitFor(() => {
      expect(container.querySelector("[data-testid='mermaid-svg']")).toBeTruthy();
    });
    const toggleBtn = container.querySelector(".code-block-action") as HTMLButtonElement;
    expect(toggleBtn.textContent).toBe("Source");
    fireEvent.click(toggleBtn);
    expect(toggleBtn.textContent).toBe("Diagram");
    expect(container.querySelector(".mermaid-block pre code")?.textContent).toContain("A --> B");
  });

  it("mermaid_block_uses_unique_render_ids_across_updates", async () => {
    // Arrange
    const mermaidMod = await import("mermaid");
    const renderMock = vi.mocked(mermaidMod.default.render);
    renderMock.mockClear();

    // Act
    const { rerender } = render(
      <MarkdownRenderer content={"```MERMAID\nflowchart LR\n  A --> B\n```"} />,
    );
    await waitFor(() => expect(renderMock).toHaveBeenCalledTimes(1));
    rerender(
      <MarkdownRenderer content={"```mermaid\nflowchart LR\n  A --> C\n```"} />,
    );
    await waitFor(() => expect(renderMock).toHaveBeenCalledTimes(2));

    // Assert
    expect(renderMock.mock.calls[0][0]).not.toBe(renderMock.mock.calls[1][0]);
  });

  it("mermaid_block_falls_back_to_source_on_error", async () => {
    // Arrange
    const md = "```mermaid\nINVALID\n```";

    // Act
    const { container } = render(<MarkdownRenderer content={md} />);

    // Assert
    await waitFor(() => {
      expect(container.querySelector(".mermaid-error")?.textContent).toContain("syntax error");
    });
    expect(container.querySelector(".mermaid-block pre code")?.textContent).toContain("INVALID");
  });

  it("markdown_image_opens_and_closes_lightbox", () => {
    // Arrange
    const md = "![Preview](/pwa-512.png)";
    const { container } = render(<MarkdownRenderer content={md} />);

    // Act
    fireEvent.click(container.querySelector(".markdown-image-trigger") as HTMLButtonElement);

    // Assert
    expect(screen.getByRole("dialog")).toBeTruthy();
    expect(screen.getByRole("dialog").textContent).toContain("Preview");

    fireEvent.click(screen.getByRole("button", { name: "Close" }));
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
