import { describe, it, expect, vi } from "vitest";
import { cleanup, fireEvent, render } from "@testing-library/react";
import { MarkdownRenderer } from "../MarkdownRenderer";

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
});
