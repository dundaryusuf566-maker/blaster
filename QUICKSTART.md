# Blaster quick start

Blaster tells you, before you push, which code in which service and language
breaks when you change a symbol, and why. It reads Go, TypeScript / JavaScript,
Python, Rust, Java, Kotlin and C#, and links services through their HTTP
routes, gRPC / protobuf, message topics and JSON field names.

## 0. Get it

Unzip the release archive. On Windows, double-click `install.cmd` in the
unzipped folder: it copies `blaster.exe` to `%LOCALAPPDATA%\Programs\Blaster`
and puts it on your `PATH` (no administrator rights; open a new terminal
afterwards). Elsewhere, run `./blaster` from the folder or put it on your
`PATH`. The commands below assume `blaster` is on the `PATH`.

## 1. See it on the bundled example

```
blaster analyze examples/shopfront internal/model.Order.TotalCents --min 0.8
blaster contracts examples/shopfront          # every cross-service link, with evidence
blaster ui examples/shopfront
```

`blaster ui` serves a live map on http://127.0.0.1:7878. Pick a symbol, then
edit and save a file under `examples/shopfront`: the map updates by itself.

## 2. Point it at your repository

Blaster finds services by their manifests: `go.mod`, `package.json` /
`tsconfig.json`, `pyproject.toml` / `setup.py` / `requirements.txt`,
`Cargo.toml` with a `[package]`, `pom.xml` / `build.gradle(.kts)` (Java or
Kotlin), `*.csproj`. `.proto` files anywhere in the repository are shared
contracts.

```
blaster ui C:\path\to\repo --store C:\path\to\repo\.blaster.rl
```

`--store` keeps the graph in a durable Relate file; restarts reconcile it with
the working tree. Without `--store` the graph lives in memory.

## 3. Give it to your coding agent (MCP)

Add the server to your MCP client (see `mcp.example.json`):

```json
{ "mcpServers": { "blaster": { "command": "C:/path/to/blaster.exe", "args": ["serve", "C:/path/to/repo"] } } }
```

The agent gets `blast_radius`, `impact_of_change`, `find_symbol`,
`explain_path`, `list_contracts`, `graph_stats` and, with `--store`, a
read-only `cypher` tool. The graph re-indexes on every file save.

## 4. Check a pull request

```
blaster diff origin/main            # Markdown report of what the branch breaks
blaster diff origin/main --fail-on-untouched   # exit 1 if a must-change symbol is not in the diff
```

In GitHub Actions, `uses: dundaryusuf566-maker/blaster@v0.1.2` posts the same report as a
PR comment (see `action.yml`).

## 5. Open the graph in Neo4j tools

```
blaster index C:\path\to\repo --store graph.rl
relate serve --bolt 7687 --database graph.rl --read-only --auth none --ws-allow-origin https://browser.neo4j.io
```

Then connect Neo4j Browser to `bolt://localhost:7687`. Queries and the Aura
push are in `docs/NEO4J.md` and `docs/CYPHER.md`.

## Commands

| Command | What it does |
|---|---|
| `blaster ui <repo> [--store f.rl] [--port 7878]` | live web map and blast radius |
| `blaster serve <repo> [--store f.rl]` | MCP server over stdio |
| `blaster watch <repo> --symbol <name>` | print every incremental update in the terminal |
| `blaster analyze <repo> <symbol> [--min 0.2]` | one-shot blast radius |
| `blaster diff [base] [--format md\|json] [--fail-on-untouched]` | impact of a git change set (PR mode) |
| `blaster index <repo> --store f.rl` | index once, print a report, for Neo4j Browser / Aura |
| `blaster contracts <repo> [--format md\|tsv] [--sample N]` | every cross-service link and field bridge, with both locations and the evidence |
| `blaster bench-e2e [--domains 12]` | generate a ~100k-line polyglot repo and benchmark it end to end |
| `blaster --version` | version |
