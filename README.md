# EgoPulse

**English** | [日本語](./README.ja.md)

**A self-hosted personal AI agent that remembers, notices, and runs side by side.**

In the same space as always-on personal AI agents like OpenClaw, Hermes Agent, Muse, and Dots, EgoPulse is an open-source implementation built for long-term self-hosting — on your own machine, with your own data, and with the LLMs you choose. Distributed as a single Rust (Tokio) + SQLite binary, it runs multiple agents side by side with independent memory, personas, and tool permissions across Web UI, Discord, Telegram, TUI, CLI, and Voice.

---

## Features

### Agent-First Multi-Agent Architecture
Sessions, long-term memory, personas (`SOUL.md` / `AGENTS.md`), tool visibility, voice, and autonomous actions are all bound to `agent_id`. Multiple agents run side by side in a single process with isolated memory, and can collaborate or delegate to each other via Discord / Telegram Multi-Agent Rooms and the `agent_send` tool.

### Sleep Batch & On-Demand Memory Recall
Conversation history is periodically encoded into structured events (`episode_events`) and distilled into two atomically published long-term memory layers:
- **Episodic Memory (`episodic.md`)**: Current-week events alongside weekly and monthly rollup summaries
- **Semantic Memory (`semantic.md`)**: Durable knowledge and principles distilled across time

Older memories and surrounding conversation context not loaded into the prompt can be searched and expanded on demand by the agent via the `memory_recall` tool.

### PULSE (Time-Driven Attention Activation)
Rather than cron-style "what to run at what time", each agent manages "what to pay attention to at what time" (Temporal Intentions) in its own `PULSE.yaml`:
- Activates briefly only when passing the gate (schedule due, deduplication, and active-turn deferral)
- Stays silent with `PULSE_OK` when there is nothing to report, and notifies only when needed in the usual conversation place (Home Surface)
- Shares the exact same system prompt as normal turns so prompt caching stays intact

### Multi-Channel, Single Binary
Everything — including the embedded Web UI — ships in a single executable binary.

| Interface | Overview |
|---|---|
| **Web UI** | Embedded React UI for chat, observing other channels, editing personas/memory/config, viewing metrics, and Web Push notifications |
| **Discord / Telegram** | Multi-agent per-bot routing, Multi-Agent Rooms, editable tool progress messages, and file attachments |
| **TUI** | Inline viewport TUI connecting to the running process over a Unix domain socket while preserving native terminal scrollback |
| **CLI (`-p`)** | Non-interactive execution over stdin/stdout for scripts and pipelines |
| **Voice / Webhook** | Synchronous HTTP API (`/api/voice/turn`) for external voice clients, plus event-driven Webhook Triggers |

### Built-in Tools, Skills, and MCP
Ships with 14 built-in tools covering file operations (including image reading), `bash`, `rg`/`fd` search, URL fetching (`web_fetch`), file attachments, speech synthesis (`speak`), `memory_recall`, `pulse`, and `agent_send`.
Extend capabilities further with an on-demand skill catalog (`activate_skill`) and MCP servers (`stdio` / `streamable_http` with automatic reconnection and per-agent visibility control).

### Built for Operations & Defense-in-Depth Security
- **Durable Turns & Crash Recovery**: Turn intake, tool execution ledger, and context compaction are persisted in SQLite (WAL mode). Crashes or failures stop safely and schedule recovery automatically
- **Multi-Layer Security Guard**:
  - Command and path inspection with automatic stop after 3 policy denials
  - Three-layer output redaction (known values, secret prefixes, and contextual patterns) across all tool outputs (including MCP) and memory batches
  - OS-level subprocess isolation via `bubblewrap` (`bwrap`) on Linux for `bash`, `grep`, and `find`
  - `SecretRef` (`.env` / `exec`) to keep secret values out of YAML config files
  - **Secret Mode (`secret: true`)** to physically isolate conversation DBs and archives from normal storage, Sleep Batch, and PULSE
- **Observability**: Per-turn `trace_id` structured logging and `/health`, `/api/status`, and `/telemetry` endpoints

---

## Architecture Overview

```text
┌──────────────────────────────┐
│ TUI / CLI                    │
│   Local API Client           │
└──────────────┬───────────────┘
               │ Unix Domain Socket
               ▼
┌──────────────────────────────────────────────────────────┐
│ EgoPulse (Single Binary)                                 │
│   Web UI / Discord / Telegram / Voice / Webhook          │
│                    │                                     │
│         Turn Intake & Scheduler                          │
│                    │                                     │
│               Agent Loop  ◄──►  Sleep Batch / PULSE      │
└────────────────────┼─────────────────────────────────────┘
           ┌─────────┴─────────┐
     ┌─────▼─────┐       ┌─────▼─────┐
     │  Storage  │       │ LLM / MCP │
     │ (SQLite)  │       │  & Tools  │
     └───────────┘       └───────────┘
```

See [architecture.md](./docs/architecture.md) for details.

---

## Quick Start

Supported platforms: Linux (`x86_64` / `arm64` with systemd), macOS (Apple Silicon)

### 1. Install

```bash
curl -fsSL https://raw.githubusercontent.com/endo-ly/egopulse/main/scripts/install.sh | bash
```

> **Recommended on Linux**: Install `bubblewrap` (e.g. `sudo apt install bubblewrap`) to enable subprocess isolation for `bash`, `grep`, and `find`. EgoPulse still runs without it, with isolation disabled.

See [deploy.md](./docs/deploy.md) for building from source or installing prebuilt binaries manually.

### 2. Setup & Start

```bash
egopulse setup             # interactive setup wizard
egopulse gateway install   # register and start the systemd user service
```

Once started, open `http://127.0.0.1:10961` in your browser to access the Web UI.

---

## Basic Usage

| Purpose | Command | Description |
|---|---|---|
| Service management | `egopulse gateway install` / `start` / `stop` / `restart` / `status` | Manage Web / Discord / Telegram as a systemd user service |
| TUI | `egopulse` | Interactive TUI attached to the running process (`/sessions` to switch) |
| Non-interactive CLI | `egopulse -p "your prompt"` | Run a single turn and print only the response body to stdout |
| Update | `egopulse update` | Update to the latest release and restart the service |

See [commands.md](./docs/commands.md) for all CLI options and chat slash commands (`/new`, `/compact`, `/model`, etc.).

---

## Configuration

All configuration lives in `~/.egopulse/egopulse.config.yaml`, while secrets are kept in `~/.egopulse/.env` and referenced via `SecretRef`. EgoPulse works with OpenAI-compatible APIs, allowing you to mix providers such as OpenAI, OpenRouter, and Ollama by switching `base_url`.

See [config.md](./docs/config.md) and [egopulse.config.example.yaml](./egopulse.config.example.yaml) for the full reference.

---

## Tech Stack

| Layer | Technology |
|---|---|
| Core | Rust (Tokio) |
| Persistence | SQLite (WAL mode) |
| HTTP / WebSocket | Axum |
| Web UI | React, Vite (embedded in binary) |
| TUI | Ratatui (inline viewport) |
| LLM | OpenAI-compatible API |

---

## Documentation

| Category | Topic | Document |
|---|---|---|
| Setup & Ops | Installation, systemd, Tailscale | [deploy.md](./docs/deploy.md) |
| Setup & Ops | Configuration reference | [config.md](./docs/config.md) |
| Setup & Ops | CLI & slash commands | [commands.md](./docs/commands.md) |
| Core Design | Architecture overview | [architecture.md](./docs/architecture.md) |
| Core Design | Session lifecycle, compaction & recovery | [session-lifecycle.md](./docs/session-lifecycle.md) |
| Core Design | System prompt construction | [system-prompt.md](./docs/system-prompt.md) |
| Memory & Autonomy | Sleep Batch (long-term memory) | [sleep.md](./docs/sleep.md) |
| Memory & Autonomy | PULSE (time-driven attention activation) | [pulse.md](./docs/pulse.md) |
| Integrations | Channels (Web / Discord / Telegram / Voice / TUI / CLI / Webhook) | [channels.md](./docs/channels.md) |
| Integrations | Tools (Built-in / MCP) | [tools.md](./docs/tools.md) |
| Security & Data | Security guards & isolation | [security.md](./docs/security.md) |
| Security & Data | Database schema | [db.md](./docs/db.md) |
| Security & Data | Directory layout | [directory.md](./docs/directory.md) |

---

## License

Licensed under either of [MIT](./LICENSE-MIT) or [Apache License 2.0](./LICENSE-APACHE) at your option.
