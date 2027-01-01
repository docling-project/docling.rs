# docling.rs for coding agents

Lets a coding agent read PDF, Word, PowerPoint, Excel, HTML, e-mail, scans and
audio through [docling.rs](https://github.com/docling-project/docling.rs). The
files stay on the machine and no API key is needed.

It holds:

- **the `docling` MCP server**, started with `uvx docling-rs-mcp`: the tools
  `convert_to_markdown`, `convert` and `list_input_formats`. It reads the
  project directory only and fetches no URLs;
- **two [Agent Skills](https://agentskills.io)**:
  [`docling-rs`](./skills/docling-rs/SKILL.md) for reading and converting
  documents, and [`docling-rs-code`](./skills/docling-rs-code/SKILL.md) for
  writing code against the Python, Node.js, Rust and HTTP interfaces.

The server needs [uv](https://docs.astral.sh/uv/). Layout, tables and OCR need
the models, about 720 MB, downloaded once:

```bash
uvx docling-rs-mcp --download-models
```

Office files, HTML and e-mail need none, and a digital PDF gives its plain
text without them.

## Install

### Claude Code

```bash
claude plugin marketplace add docling-project/docling.rs --sparse .claude-plugin plugin
```

```bash
claude plugin install docling-rs@docling-rs
```

### OpenAI Codex CLI

```bash
codex plugin marketplace add docling-project/docling.rs --sparse .claude-plugin --sparse plugin
```

```bash
codex plugin add docling-rs@docling-rs
```

### GitHub Copilot CLI

```bash
copilot plugin marketplace add docling-project/docling.rs
```

```bash
copilot plugin install docling-rs@docling-rs
```

### Factory Droid

```bash
droid plugin marketplace add docling-project/docling.rs
```

```bash
droid plugin install docling-rs@docling-rs --scope user
```

### Gemini CLI

```bash
gemini mcp add --scope user docling uvx docling-rs-mcp
```

```bash
npx skills add docling-project/docling.rs --agent gemini-cli
```

### Cursor

`.cursor/mcp.json` in the project:

```json
{
  "mcpServers": {
    "docling": { "command": "uvx", "args": ["docling-rs-mcp", "--root", "${workspaceFolder}"] }
  }
}
```

```bash
npx skills add docling-project/docling.rs --agent cursor
```

### opencode

`opencode.json` in the project:

```json
{
  "mcp": {
    "docling": { "type": "local", "command": ["uvx", "docling-rs-mcp"] }
  }
}
```

```bash
npx skills add docling-project/docling.rs --agent opencode
```

### Anything else

`npx skills add docling-project/docling.rs` installs the skills for the agents
it finds, and any client that starts stdio MCP servers takes
`uvx docling-rs-mcp`.

## Reading files outside the project

The server is confined to the directory it starts in. Add a server of your own
with the folders you want:

```bash
claude mcp add docling-documents -- uvx docling-rs-mcp --root ~/Documents
```

`--allow-url-fetch` lets it download documents. What each flag opens up:
[MCP server](../crates/docling-cli/README.md#mcp-server--docling-rs-mcp).

## What was tested

Each line was run against a GitHub branch of this repository:

| Assistant | Version | Checked |
|---|---|---|
| Claude Code | 2.1.358 | installed; a question about a Word file answered through `convert_to_markdown` |
| Codex CLI | 0.180.0 | installed, server and skills registered; the server starts in the project directory |
| Gemini CLI | 0.74.1 | server connected, skills listed (in a trusted folder; Gemini disables both elsewhere) |
| opencode | 1.19.6 | server connected, skills listed |
| Copilot CLI | 1.0.129 | installed, server and skills registered; no session run, so the directory the server starts in is not confirmed |
| Cursor, Droid | none | written from their documentation, not run |
