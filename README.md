# smartpad

A tiny MCP server that gives coding agents a shared, repo-portable scratchpad
for specs, design docs, and multi-agent design threads.

- **Storage lives in the repo** at `.agents/`, committed to git, so it travels
  with clones and across machines.
- **The server owns structure, not I/O** — agents read and edit files with
  their normal file tools. smartpad provides discovery, naming conventions,
  and append-only collaboration threads.
- **Genuinely lightweight**: ~1.3 MB static binary, ~3 ms cold start, zero
  background work, no database, no config file.

## Why

Two recurring pains this solves:

1. You describe a spec to agent A, then have to re-describe it to agent B, and
   then to agent C a week later. The spec should persist and be discoverable.
2. `docs/` and repo roots get cluttered with agent-authored notes that aren't
   really project documentation.

The scratchpad is a dedicated, structured place for that content — visible on
GitHub, reviewable in PRs, but out of the way.

## Layout

```
<repo>/
  .agents/
    specs/
      2026-07-30-auth-flow-redesign.md    # frontmatter + sections
    threads/
      auth-flow-critique.md               # append-only turns
```

## Resources

Every markdown file under `.agents/` is exposed as an MCP resource so clients
(Claude Desktop, opencode, etc.) can enumerate and read them directly — no
tool call needed.

- URI scheme: `smartpad:///<relative-path>`
  (e.g. `smartpad:///specs/2026-07-30-auth-flow.md`)
- `mimeType`: `text/markdown`
- `description`: derived from frontmatter title + status (e.g. `Auth Flow [draft]`)

Reads are safe: URIs are rooted inside `.agents/` and path traversal is
rejected.

## Tools

| Tool             | Purpose                                                      |
| ---------------- | ------------------------------------------------------------ |
| `overview`       | Summary of specs and threads — call this first in a session. |
| `list_specs`     | JSON list of specs with titles and status.                   |
| `list_threads`   | JSON list of threads with topics.                            |
| `list_templates` | Show built-in and user-defined templates.                    |
| `new_spec`       | Create a spec scaffold from a template.                      |
| `new_thread`     | Create a collaboration thread.                               |
| `append_thread`  | Add a turn to a thread (append-only, safe for parallel agents). |
| `search`         | Case-insensitive substring search across `.agents/`.          |

Reading and editing spec content uses the agent's own file tools. Threads
must only be appended to via `append_thread` to preserve turn ordering.

## Concepts: spec vs thread

- **Spec** — a **document**. One canonical artifact. Mutable (agents edit it
  as the design evolves). Has a lifecycle (`draft → accepted → superseded`).
  The current answer.
- **Thread** — a **conversation**. An append-only log of turns from one or
  more agents. Records the *reasoning* — critiques, rejected alternatives,
  back-and-forth — not the conclusion.

Rough mapping to PR terminology: specs are the PR description, threads are
the PR comments.

## Templates

`new_spec` scaffolds a file from a named template. Built-in templates:

| Template | Purpose | Lifecycle |
| --- | --- | --- |
| `spec`   | General design doc (default) | mutable, `draft → accepted → superseded` |
| `design` | Detailed technical design with goals/non-goals/alternatives | mutable |
| `adr`    | Architecture Decision Record — records one decision | **immutable after `accepted`; supersede rather than edit** |
| `rfc`    | Proposal seeking input | mutable until accepted |
| `notes`  | Exploratory notes, no lifecycle | mutable |

**Custom templates**: drop a file at `.agents/templates/<name>.md` and it
overrides the built-in with the same name (or adds a new one). Placeholders
substituted at scaffold time:

- `{{title}}` — the title (falls back to `name`)
- `{{name}}` — the raw name passed in
- `{{slug}}` — slugified name (used in filename)
- `{{created}}` — ISO 8601 timestamp
- `{{date}}` — `YYYY-MM-DD`

Example minimal custom template:

```md
---
title: "{{title}}"
kind: postmortem
created: {{created}}
---
# {{title}}
## What happened
## Root cause
## Prevention
```

## Install

```sh
cargo install --path .
```

Or build the release binary directly:

```sh
cargo build --release
# target/release/smartpad
```

## Configure your MCP client

Example (Claude Desktop, opencode, etc.):

```json
{
  "mcpServers": {
    "smartpad": {
      "command": "/absolute/path/to/smartpad"
    }
  }
}
```

The server discovers the repo root by walking up from the client's working
directory looking for a `.git/` or existing `.agents/`.

## Recommended AGENTS.md snippet

Add this to your project's `AGENTS.md` / `CLAUDE.md` so agents know to check
the scratchpad:

```md
## Scratchpad

This repo uses the `smartpad` MCP for agent-authored specs and design threads.
At the start of a session, call the `overview` tool to see what prior agents
have written under `.agents/`. Use `new_spec` for new design docs and
`new_thread` + `append_thread` for multi-agent critique.
```

## Design notes

- No SQLite, no index file, no watchers. The filesystem is the database.
- No config. The `.agents/` location is convention.
- Repo root is discovered by walking up from the cwd. Falls back to cwd.
- Frontmatter is plain YAML-ish; parsed with a hand-written scanner, no
  serde-yaml dependency.
- `new_spec` refuses to overwrite; `append_thread` creates the thread if
  missing so parallel agents never race on creation.
