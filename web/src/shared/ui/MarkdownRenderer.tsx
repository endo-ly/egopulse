import { isValidElement, memo, useEffect, useRef, useState, type ComponentProps } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import rehypeHighlight from "rehype-highlight";
import { copyText } from "../lib/clipboard";

const FOLD_THRESHOLD = 20;

export interface MarkdownRendererProps {
  content: string;
}

export const MarkdownRenderer = memo(function MarkdownRenderer({
  content,
}: MarkdownRendererProps) {
  return (
    <div className="markdown-content">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        rehypePlugins={[rehypeHighlight]}
        components={{ pre: CodeBlockPre, table: MarkdownTable, a: MarkdownLink }}
      >
        {content}
      </ReactMarkdown>
    </div>
  );
});

type PreProps = Omit<ComponentProps<"pre">, "node">;
type TableProps = Omit<ComponentProps<"table">, "node">;
type AnchorProps = Omit<ComponentProps<"a">, "node">;

function MarkdownLink({ node: _, href, children, ...props }: AnchorProps & { node?: unknown }) {
  const isExternal = typeof href === "string" && /^https?:\/\//i.test(href);
  return (
    <a
      {...props}
      href={href}
      target={isExternal ? "_blank" : undefined}
      rel={isExternal ? "noopener noreferrer" : undefined}
    >
      {children}
    </a>
  );
}

function MarkdownTable({ node: _, children, ...props }: TableProps & { node?: unknown }) {
  return (
    <div className="markdown-table-wrap">
      <table {...props}>{children}</table>
    </div>
  );
}

type CopyState = "idle" | "copied" | "failed";

function CodeBlockPre({ node: _, children, ...props }: PreProps & { node?: unknown }) {
  const [copyState, setCopyState] = useState<CopyState>("idle");
  const [expanded, setExpanded] = useState(false);
  const resetTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (resetTimerRef.current !== null) {
        clearTimeout(resetTimerRef.current);
        resetTimerRef.current = null;
      }
    };
  }, []);

  const rawText = extractText(children).replace(/^\n+|\n+$/g, "");
  const language = extractLanguage(children);
  const lineCount = rawText.split("\n").length;
  const isLong = lineCount > FOLD_THRESHOLD;
  const collapsed = isLong && !expanded;

  const handleCopy = () => {
    void copyText(rawText).then((copied) => {
      if (!mountedRef.current) return;
      if (resetTimerRef.current !== null) {
        clearTimeout(resetTimerRef.current);
      }
      setCopyState(copied ? "copied" : "failed");
      resetTimerRef.current = setTimeout(() => {
        setCopyState("idle");
        resetTimerRef.current = null;
      }, 2000);
    });
  };

  const copyLabel =
    copyState === "copied" ? "Copied" : copyState === "failed" ? "Failed" : "Copy";

  return (
    <div className="code-block">
      <div className="code-block-header">
        <span className="code-block-lang">{language ?? ""}</span>
        <button
          type="button"
          className="code-block-copy"
          onClick={handleCopy}
        >
          {copyLabel}
        </button>
      </div>
      <div className={collapsed ? "code-block-body code-block-collapsed" : "code-block-body"}>
        <pre {...props}>{children}</pre>
      </div>
      {isLong && (
        <div className="code-block-footer">
          <button
            type="button"
            className="code-block-fold"
            aria-expanded={expanded}
            onClick={() => setExpanded((e) => !e)}
          >
            {expanded ? "Collapse" : `Show all (${lineCount} lines)`}
          </button>
        </div>
      )}
    </div>
  );
}

function extractLanguage(node: unknown): string | null {
  if (!isValidElement<{ className?: string }>(node)) return null;
  const className = node.props.className;
  if (typeof className !== "string") return null;
  const match = className.match(/(?:^|\s)language-([^\s]+)/);
  return match ? match[1] : null;
}

function extractText(node: unknown): string {
  if (typeof node === "string") return node;
  if (Array.isArray(node)) return node.map(extractText).join("");
  if (node && typeof node === "object" && "props" in node) {
    const props = (node as { props: { children?: unknown } }).props;
    if (props.children == null) return "";
    return extractText(props.children);
  }
  return "";
}
