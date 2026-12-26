import {
  Children,
  isValidElement,
  memo,
  useId,
  useState,
  type ComponentProps,
  type ReactNode,
} from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import remarkMath from "remark-math";
import rehypeKatex from "rehype-katex";
import rehypeHighlight from "rehype-highlight";
import { useCopyButton } from "../hooks/useCopyButton";
import { MermaidBlock } from "./MermaidBlock";
import { Button, IconButton } from "./Button";
import { CLOSE_ICON } from "./icons";
import { Modal } from "./Modal";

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
        remarkPlugins={[remarkGfm, remarkMath]}
        rehypePlugins={[rehypeKatex, [rehypeHighlight, { plainText: ["mermaid"] }]]}
        components={{
          pre: CodeBlockPre,
          table: MarkdownTable,
          a: MarkdownLink,
          blockquote: MarkdownBlockquote,
          img: MarkdownImage,
        }}
      >
        {content}
      </ReactMarkdown>
    </div>
  );
});

type PreProps = Omit<ComponentProps<"pre">, "node">;
type TableProps = Omit<ComponentProps<"table">, "node">;
type AnchorProps = Omit<ComponentProps<"a">, "node">;
type BlockquoteProps = Omit<ComponentProps<"blockquote">, "node">;
type ImgProps = Omit<ComponentProps<"img">, "node">;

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

function MarkdownImage({ node: _, src, alt, ...props }: ImgProps & { node?: unknown }) {
  const [open, setOpen] = useState(false);
  const titleId = useId();
  if (!src) return null;
  const caption = alt?.trim() || "Image preview";

  return (
    <>
      <button
        type="button"
        className="markdown-image-trigger"
        aria-label={`Expand image: ${caption}`}
        onClick={() => setOpen(true)}
      >
        <img {...props} src={src} alt={alt ?? ""} loading="lazy" />
      </button>
      <Modal open={open} onClose={() => setOpen(false)} labelledBy={titleId}>
        <div className="markdown-lightbox">
          <div className="markdown-lightbox-header">
            <span id={titleId} className="card-title markdown-lightbox-title">
              {caption}
            </span>
            <IconButton aria-label="Close" onClick={() => setOpen(false)}>
              {CLOSE_ICON}
            </IconButton>
          </div>
          <div className="markdown-lightbox-body">
            <img className="markdown-lightbox-img" src={src} alt={alt ?? ""} />
          </div>
        </div>
      </Modal>
    </>
  );
}

type CalloutKind = "note" | "tip" | "important" | "warning" | "caution";

const CALLOUT_LABELS: Record<CalloutKind, string> = {
  note: "Note",
  tip: "Tip",
  important: "Important",
  warning: "Warning",
  caution: "Caution",
};

const CALLOUT_MARKER_RE = /^\[!(NOTE|TIP|IMPORTANT|WARNING|CAUTION)\][ \t]*(?:\r?\n|$)/i;

function MarkdownBlockquote({
  node: _,
  children,
  ...props
}: BlockquoteProps & { node?: unknown }) {
  const callout = parseCallout(children);
  if (!callout) {
    return <blockquote {...props}>{children}</blockquote>;
  }

  return (
    <div
      className={`markdown-callout markdown-callout-${callout.kind}`}
      role="note"
    >
      <div className="markdown-callout-title">
        <CalloutIcon kind={callout.kind} />
        <span>{CALLOUT_LABELS[callout.kind]}</span>
      </div>
      {callout.body.length > 0 && (
        <div className="markdown-callout-body">{callout.body}</div>
      )}
    </div>
  );
}

function parseCallout(children: ReactNode): { kind: CalloutKind; body: ReactNode[] } | null {
  const nodes = Children.toArray(children).filter(
    (child) => !(typeof child === "string" && child.trim() === ""),
  );
  if (nodes.length === 0) return null;
  const first = nodes[0];
  if (!isValidElement<{ children?: ReactNode }>(first) || first.type !== "p") {
    return null;
  }
  const pChildren = Children.toArray(first.props.children);
  if (pChildren.length === 0 || typeof pChildren[0] !== "string") {
    return null;
  }
  const match = pChildren[0].match(CALLOUT_MARKER_RE);
  if (!match) return null;

  const kind = match[1].toLowerCase() as CalloutKind;
  const remainderText = pChildren[0].slice(match[0].length);
  const restInFirst = [
    ...(remainderText ? [remainderText] : []),
    ...pChildren.slice(1),
  ];
  const body: ReactNode[] = [];
  if (restInFirst.length > 0) {
    body.push(<p key="callout-first">{restInFirst}</p>);
  }
  body.push(...nodes.slice(1));
  return { kind, body };
}

function CalloutIcon({ kind }: { kind: CalloutKind }) {
  switch (kind) {
    case "note":
      return (
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
          <circle cx="12" cy="12" r="10" />
          <line x1="12" y1="16" x2="12" y2="12" />
          <line x1="12" y1="8" x2="12.01" y2="8" />
        </svg>
      );
    case "tip":
      return (
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
          <path d="M9 18h6" />
          <path d="M10 22h4" />
          <path d="M12 2a7 7 0 0 0-4 12.74V17h8v-2.26A7 7 0 0 0 12 2Z" />
        </svg>
      );
    case "important":
      return (
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
          <path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2Z" />
          <line x1="12" y1="7" x2="12" y2="11" />
          <line x1="12" y1="14" x2="12.01" y2="14" />
        </svg>
      );
    case "warning":
      return (
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
          <path d="m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3Z" />
          <line x1="12" y1="9" x2="12" y2="13" />
          <line x1="12" y1="17" x2="12.01" y2="17" />
        </svg>
      );
    case "caution":
      return (
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
          <polygon points="7.86 2 16.14 2 22 7.86 22 16.14 16.14 22 7.86 22 2 16.14 2 7.86 7.86 2" />
          <line x1="12" y1="8" x2="12" y2="12" />
          <line x1="12" y1="16" x2="12.01" y2="16" />
        </svg>
      );
  }
}

function CodeBlockPre({ node: _, children, ...props }: PreProps & { node?: unknown }) {
  const [expanded, setExpanded] = useState(false);
  const [wrapped, setWrapped] = useState(false);
  const { copy, label: copyLabel } = useCopyButton();

  const rawText = extractText(children).replace(/^\n+|\n+$/g, "");
  const language = extractLanguage(children);
  if (language === "mermaid") {
    return <MermaidBlock code={rawText} />;
  }

  const lineCount = rawText.split("\n").length;
  const isLong = lineCount > FOLD_THRESHOLD;
  const collapsed = isLong && !expanded;
  const blockCls = language === "diff" ? "code-block code-block-diff" : "code-block";
  const bodyCls = [
    "code-block-body",
    collapsed ? "code-block-collapsed" : "",
    wrapped ? "code-block-wrapped" : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div className={blockCls}>
      <div className="code-block-header">
        <span className="code-block-lang">{language ?? ""}</span>
        <div className="code-block-actions">
          <Button
            variant="ghost"
            size="sm"
            className="code-block-action"
            aria-pressed={wrapped}
            onClick={() => setWrapped((w) => !w)}
          >
            {wrapped ? "No wrap" : "Wrap"}
          </Button>
          <Button
            variant="ghost"
            size="sm"
            className="code-block-copy"
            onClick={() => copy(rawText)}
          >
            {copyLabel}
          </Button>
        </div>
      </div>
      <div className={bodyCls}>
        <pre {...props}>{children}</pre>
      </div>
      {isLong && (
        <div className="code-block-footer">
          <Button
            size="sm"
            className="code-block-fold"
            aria-expanded={expanded}
            onClick={() => setExpanded((e) => !e)}
          >
            {expanded ? "Collapse" : `Show all (${lineCount} lines)`}
          </Button>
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
  return match ? match[1].toLowerCase() : null;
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
