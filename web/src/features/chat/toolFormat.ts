export type ToolCategory =
  | "file"
  | "terminal"
  | "search"
  | "send"
  | "pulse"
  | "skill"
  | "tool";

export interface EditDiffBlock {
  oldText: string;
  newText: string;
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  return value as Record<string, unknown>;
}

function singleLine(text: string): string {
  return text.replace(/\s+/g, " ").trim();
}

export function toolCategory(name: string): ToolCategory {
  switch (name) {
    case "read":
    case "write":
    case "edit":
      return "file";
    case "bash":
    case "shell":
      return "terminal";
    case "grep":
    case "find":
    case "ls":
      return "search";
    case "agent_send":
    case "send_attachment":
    case "speak":
      return "send";
    case "pulse":
      return "pulse";
    case "activate_skill":
      return "skill";
    default:
      return "tool";
  }
}

export function formatDuration(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "";
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const seconds = ms / 1000;
  if (seconds < 60) return `${seconds.toFixed(1)}s`;
  const minutes = Math.floor(seconds / 60);
  const remSeconds = Math.floor(seconds % 60);
  return `${minutes}m ${String(remSeconds).padStart(2, "0")}s`;
}

/**
 * Formats a concise single-line summary matching EgoPulse's built-in tool
 * schemas, falling back gracefully for MCP and custom tools.
 */
export function summarizeToolInput(name: string, input: unknown): string {
  const obj = asRecord(input);
  if (!obj) return name;

  if (name === "grep" || name === "find") {
    const pattern = typeof obj.pattern === "string" ? obj.pattern : null;
    const path = typeof obj.path === "string" ? obj.path : null;
    const glob = typeof obj.glob === "string" ? obj.glob : null;
    const parts = [name];
    if (pattern) parts.push(`"${singleLine(pattern)}"`);
    if (path) parts.push(`in ${path}`);
    if (glob && name === "grep") parts.push(`(${glob})`);
    return parts.join(" ");
  }

  if (name === "ls") {
    return typeof obj.path === "string" ? `${name} ${obj.path}` : `${name} .`;
  }

  if (name === "read") {
    if (typeof obj.path === "string") {
      const suffix = typeof obj.offset === "number" ? `:${obj.offset}` : "";
      return `${name} ${obj.path}${suffix}`;
    }
  }

  if (name === "edit") {
    if (typeof obj.path === "string") {
      const count = Array.isArray(obj.edits) ? obj.edits.length : 0;
      const suffix = count > 1 ? ` (${count} edits)` : "";
      return `${name} ${obj.path}${suffix}`;
    }
  }

  if (name === "write") {
    if (typeof obj.path === "string") return `${name} ${obj.path}`;
  }

  if (name === "bash" || name === "shell") {
    if (typeof obj.command === "string") return `${name} ${singleLine(obj.command)}`;
  }

  if (name === "pulse") {
    const parts = [name];
    if (typeof obj.op === "string") parts.push(obj.op);
    if (typeof obj.id === "string") parts.push(obj.id);
    return parts.join(" ");
  }

  if (name === "agent_send") {
    if (typeof obj.to === "string") return `${name} → ${obj.to}`;
  }

  if (name === "activate_skill") {
    if (typeof obj.name === "string") return `${name} ${obj.name}`;
  }

  if (name === "send_attachment") {
    if (typeof obj.attachment_path === "string") return `${name} ${obj.attachment_path}`;
    if (typeof obj.path === "string") return `${name} ${obj.path}`;
  }

  if (name === "speak") {
    if (typeof obj.text === "string") return `${name} "${singleLine(obj.text)}"`;
  }

  for (const field of ["query", "q", "search", "pattern"]) {
    if (typeof obj[field] === "string") {
      return `${name} "${singleLine(obj[field] as string)}"`;
    }
  }
  for (const field of ["path", "file", "filename", "command", "cmd", "url"]) {
    if (typeof obj[field] === "string") {
      return `${name} ${singleLine(obj[field] as string)}`;
    }
  }
  if (typeof obj.to === "string") return `${name} → ${obj.to}`;

  for (const value of Object.values(obj)) {
    if (typeof value === "string" || typeof value === "number") {
      return `${name} ${singleLine(String(value))}`;
    }
  }
  return name;
}

/** Splits a formatted tool summary into its tool name and optional arguments. */
export function splitToolSummary(
  name: string,
  input: unknown,
): { name: string; args: string; full: string } {
  const full = summarizeToolInput(name, input);
  const args = full.startsWith(name) ? full.slice(name.length).trimStart() : "";
  return { name, args, full };
}

export function extractEditBlocks(
  name: string,
  input: unknown,
): { path: string; edits: EditDiffBlock[] } | null {
  if (name !== "edit") return null;
  const obj = asRecord(input);
  if (!obj || typeof obj.path !== "string" || !Array.isArray(obj.edits)) return null;
  const edits: EditDiffBlock[] = [];
  for (const item of obj.edits) {
    const rec = asRecord(item);
    if (!rec || typeof rec.oldText !== "string" || typeof rec.newText !== "string") {
      return null;
    }
    edits.push({ oldText: rec.oldText, newText: rec.newText });
  }
  return edits.length > 0 ? { path: obj.path, edits } : null;
}

export function extractBashCommand(name: string, input: unknown): string | null {
  if (name !== "bash" && name !== "shell") return null;
  const obj = asRecord(input);
  return obj && typeof obj.command === "string" ? obj.command : null;
}

export function extractWriteContent(
  name: string,
  input: unknown,
): { path: string; content: string } | null {
  if (name !== "write") return null;
  const obj = asRecord(input);
  if (!obj || typeof obj.path !== "string" || typeof obj.content !== "string") {
    return null;
  }
  return { path: obj.path, content: obj.content };
}
