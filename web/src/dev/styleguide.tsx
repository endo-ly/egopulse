/**
 * Every token and shared component on one page, served by the dev server at
 * /styleguide.html. The production build starts from index.html and never
 * includes it.
 */
import { useState, type ReactNode } from "react";
import { createRoot } from "react-dom/client";

import "../app.css";
import "./styleguide.css";
import { AgentAvatar } from "../shared/ui/AgentAvatar";
import { Badge } from "../shared/ui/Badge";
import { Button, IconButton, TextLink } from "../shared/ui/Button";
import { ChannelIcon } from "../shared/ui/ChannelIcon";
import { EmptyState } from "../shared/ui/EmptyState";
import { Checkbox, Input, Radio, Range, Select, Textarea } from "../shared/ui/form";
import { CAMERA_ICON, CLOSE_ICON, MOON_ICON, PLUS_ICON } from "../shared/ui/icons";
import { MarkdownRenderer } from "../shared/ui/MarkdownRenderer";
import { Modal } from "../shared/ui/Modal";
import { SegmentedControl } from "../shared/ui/SegmentedControl";
import { Spinner } from "../shared/ui/Spinner";
import { StatTile } from "../shared/ui/StatTile";
import { StatusDot, type StatusTone } from "../shared/ui/StatusDot";
import { Toast, type ToastTone } from "../shared/ui/Toast";
import darkCss from "../styles/tokens/dark.css?raw";
import scaleCss from "../styles/tokens/scale.css?raw";

/** Token names in file order, so the page follows the token files by itself. */
function tokenNames(css: string, prefix: string): string[] {
  const names = [...css.matchAll(/^\s*(--[\w-]+):/gm)].map((match) => match[1]);
  return [...new Set(names)].filter((name) => name.startsWith(prefix));
}

const TONES: StatusTone[] = ["live", "unread", "success", "warning", "error", "idle"];
const CHANNELS = ["web", "discord", "telegram", "cli", "tui", "voice"];
const TOASTS: ToastTone[] = ["info", "success", "warning", "error"];
const VARIANTS = ["primary", "secondary", "ghost", "danger"] as const;
const RANGES = ["24h", "7d", "30d"].map((value) => ({ value, label: value }));

const MARKDOWN = `## Heading

Prose with **strong**, \`inline code\`, and a [link](#).

- First
- Second

> [!WARNING]
> A callout.

| Name | Value |
| --- | --- |
| Row | 42 |

\`\`\`ts
// A comment
export function greet(name: string): string {
  return \`Hello, \${name}\` + 42;
}
\`\`\`

\`\`\`mermaid
flowchart LR
  Pulse --> Agent --> Sleep
\`\`\`
`;

function Section({ title, children }: { title: string; children: ReactNode }) {
  return (
    <section className="guide-section">
      <h2 className="section-heading">{title}</h2>
      {children}
    </section>
  );
}

function Tokens({ prefix, sample }: { prefix: string; sample: (name: string) => ReactNode }) {
  return (
    <ul className="guide-tokens">
      {tokenNames(scaleCss, prefix).map((name) => (
        <li key={name}>
          <code>{name}</code>
          {sample(name)}
        </li>
      ))}
    </ul>
  );
}

function Styleguide() {
  const [range, setRange] = useState("7d");
  const [modalOpen, setModalOpen] = useState(false);
  const [toast, setToast] = useState<ToastTone | null>(null);

  return (
    <main className="guide">
      <h1 className="panel-title">Styleguide</h1>

      <Section title="Color">
        <ul className="guide-colors">
          {tokenNames(darkCss, "--color-").map((name) => (
            <li key={name}>
              <span className="guide-swatch" style={{ background: `var(${name})` }} />
              <code>{name.replace("--color-", "")}</code>
            </li>
          ))}
        </ul>
      </Section>

      <Section title="Type">
        <Tokens prefix="--text-" sample={(name) => <span style={{ fontSize: `var(${name})` }}>EgoPulse エゴパルス</span>} />
        <div className="guide-stack">
          <span className="panel-title">Screen title</span>
          <span className="section-heading">Section heading</span>
          <span className="card-title">Card title</span>
          <span className="eyebrow">Eyebrow</span>
        </div>
      </Section>

      <Section title="Space and radius">
        <Tokens prefix="--space-" sample={(name) => <span className="guide-bar" style={{ width: `var(${name})` }} />} />
        <Tokens prefix="--radius-" sample={(name) => <span className="guide-corner" style={{ borderRadius: `var(${name})` }} />} />
      </Section>

      <Section title="Buttons">
        {(["md", "sm"] as const).map((size) => (
          <div key={size} className="guide-row">
            {VARIANTS.map((variant) => (
              <Button key={variant} variant={variant} size={size}>
                {variant}
              </Button>
            ))}
            <Button size={size} disabled>
              Disabled
            </Button>
            <Button size={size} busy>
              Busy
            </Button>
          </div>
        ))}
        <div className="guide-row">
          <IconButton size="md" aria-label="Add">
            {PLUS_ICON}
          </IconButton>
          <IconButton aria-label="Picture">{CAMERA_ICON}</IconButton>
          <IconButton size="xs" aria-label="Close">
            {CLOSE_ICON}
          </IconButton>
          <TextLink>Text link</TextLink>
          <SegmentedControl label="Range" value={range} options={RANGES} onChange={setRange} />
          <SegmentedControl size="sm" label="Range, small" value={range} options={RANGES} onChange={setRange} />
        </div>
      </Section>

      <Section title="Form controls">
        <div className="guide-form">
          <Input aria-label="Text" placeholder="Placeholder" />
          <Input aria-label="Filled" defaultValue="Value" />
          <Input aria-label="Invalid" defaultValue="Invalid" aria-invalid />
          <Input aria-label="Disabled" defaultValue="Disabled" disabled />
          <Select aria-label="Select">
            <option>First option</option>
            <option>Second option</option>
          </Select>
          <Textarea aria-label="Textarea" rows={3} placeholder="Several lines" />
        </div>
        <div className="guide-row">
          <Input size="sm" aria-label="Small text" placeholder="Small" className="guide-small-input" />
          <Select size="sm" aria-label="Small select">
            <option>Small</option>
          </Select>
          <Button size="sm">Same height</Button>
        </div>
        <div className="guide-row">
          <label className="check-label">
            <Checkbox defaultChecked /> Checked
          </label>
          <label className="check-label">
            <Checkbox /> Unchecked
          </label>
          <label className="check-label">
            <Radio name="guide" defaultChecked /> One
          </label>
          <label className="check-label">
            <Radio name="guide" /> Other
          </label>
          <Range aria-label="Range" />
        </div>
      </Section>

      <Section title="Status">
        <div className="guide-row">
          {TONES.map((tone) => (
            <span key={tone} className="inline-status">
              <StatusDot tone={tone} />
              {tone}
            </span>
          ))}
          <Spinner />
        </div>
        <div className="guide-row">
          <Badge>badge</Badge>
          <span className="badge badge-success">On</span>
          <span className="badge badge-warning">Warning</span>
          <span className="chip">Chip</span>
          <button type="button" className="chip" aria-pressed>
            Selected chip
          </button>
        </div>
        <div className="run-error">Something went wrong.</div>
      </Section>

      <Section title="Identity">
        <div className="guide-row">
          {(["sm", "md", "lg"] as const).map((size) => (
            <AgentAvatar key={size} name="Lyre" url={undefined} size={size} />
          ))}
          {CHANNELS.map((channel) => (
            <ChannelIcon key={channel} channel={channel} className="session-channel" />
          ))}
        </div>
      </Section>

      <Section title="Surfaces and overlays">
        <dl className="stat-grid">
          <StatTile label="Tokens" value="1.2M" hint="Input and output" />
          <StatTile label="Failures" value="3" hint="In the last 7 days" tone="danger" />
        </dl>
        <div className="card">
          <EmptyState icon={MOON_ICON} title="Nothing yet" description="What appears here, and how to get it." />
        </div>
        <div className="guide-row">
          <Button onClick={() => setModalOpen(true)}>Open modal</Button>
          {TOASTS.map((tone) => (
            <Button key={tone} variant="ghost" onClick={() => setToast(tone)}>
              Toast: {tone}
            </Button>
          ))}
        </div>
      </Section>

      <Section title="Markdown and code">
        <MarkdownRenderer content={MARKDOWN} />
      </Section>

      <Modal open={modalOpen} onClose={() => setModalOpen(false)} labelledBy="guide-modal-title">
        <div className="modal-body">
          <h2 id="guide-modal-title" className="section-heading">
            Modal
          </h2>
          <label className="modal-field">
            Field
            <Input />
          </label>
          <div className="modal-footer">
            <span>A short note.</span>
            <Button variant="primary" onClick={() => setModalOpen(false)}>
              Done
            </Button>
          </div>
        </div>
      </Modal>
      {toast && (
        <div className="toast-container">
          <Toast key={toast} tone={toast} message={`Sample ${toast} message.`} onClose={() => setToast(null)} />
        </div>
      )}
    </main>
  );
}

createRoot(document.getElementById("root") as HTMLElement).render(<Styleguide />);
