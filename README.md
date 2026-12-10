# Blaster — polyglot semantic blast radius for AI coding agents

[![CI](https://github.com/dundaryusuf566-maker/blaster/actions/workflows/ci.yml/badge.svg)](https://github.com/dundaryusuf566-maker/blaster/actions/workflows/ci.yml)

**Try it in your browser, no install:** [dundaryusuf566-maker.github.io/blaster](https://dundaryusuf566-maker.github.io/blaster/) · **Demo video (1:45):** [watch on YouTube](https://youtu.be/yYkuOlY9lXU) · the same file is in this repo: [docs/media/blaster-demo.mp4](docs/media/blaster-demo.mp4)

[![Blaster demo video](https://img.youtube.com/vi/yYkuOlY9lXU/hqdefault.jpg)](https://youtu.be/yYkuOlY9lXU)

> *"If I change this Go struct field, which TypeScript component, which
> Python pipeline and which Java service break?"* — answered as an exact graph
> path with a confidence score, in microseconds, on the developer's own
> machine, in the agent's MCP tools, in Neo4j Browser and on every pull request.

Blaster parses every service of a polyglot codebase into one language-agnostic
**Code Property Graph (CPG)**, links services across language boundaries
through their **wire contracts** (HTTP routes, topics, JSON/serde/proto field
names), keeps the graph up to date **incrementally on every file save**, and
serves **blast-radius queries** to AI agents over MCP. Languages: Go,
TypeScript / JavaScript, Python, Rust, Java (Spring, Jackson, Kafka/Rabbit/JMS,
Feign, JAX-RS), Kotlin (Spring, Ktor, kotlinx / Jackson) and C# (ASP.NET Core,
System.Text.Json, Confluent.Kafka); contracts: HTTP routes (Next.js, FastAPI,
Flask, actix, Spring, ASP.NET, Ktor, Go routers), message topics, JSON field
names and gRPC / protobuf. Storage: [Relate by Neo4j](https://relatedb.ai) — the embedded,
in-process graph DB — so the same graph opens in Neo4j Browser, answers Cypher
and pushes to Neo4j Aura.

## How it uses Relate

**Mode: single file.** `--store graph.rl` keeps the graph in one durable
`.rl` file next to the repository (`blaster index`, `ui`, `serve`, `watch`,
`analyze`, `contracts`); `relate serve` and `relate push` open that same file.
Without `--store`, Blaster runs on its own in-memory store and nothing is
written to disk. Relate's in-memory mode (`:memory:`) is used only by the test
suite and the benchmark.

**Why a single file.** The graph belongs to one repository and has to survive
restarts: a `.rl` file next to the code reopens without re-indexing the whole
repository, can be committed or copied like any other file, and is the same
file that `relate serve` puts in Neo4j Browser and `relate push` copies to Aura.
There is no server or data directory to run or manage.

**Why embedded.** Re-indexing a call graph on every save needs millisecond writes, so Blaster
keeps the graph **in-process** in Relate and turns every save into a *minimal
diff* (typically 1–3 writes) — the graph is current when the agent asks.
Because Relate speaks Bolt and Cypher, nothing is locked in, and the
derived `:AFFECTS` relationships make the blast radius a single Cypher query
([docs/NEO4J.md](docs/NEO4J.md), [docs/CYPHER.md](docs/CYPHER.md)).

The saved graph of the bundled example is committed at
[`examples/shopfront.rl`](examples/shopfront.rl) (71 symbols, 144 edges, 28
cross-language bridges). Open it in Neo4j Browser as it is, or check it against
the source: `blaster analyze` re-parses the example (well under a second) and syncs the
file before it answers.

```
relate serve --bolt 7687 --database examples/shopfront.rl --read-only --auth none --ws-allow-origin https://browser.neo4j.io
blaster analyze examples/shopfront internal/model.Order.TotalCents --min 0.8 --store examples/shopfront.rl
```

## Architecture

```
 file saved ─► watcher ─► tree-sitter (incremental parse) ─► per-language extractor
                                                               │  FileFragment
                                                               ▼
                         ┌────────────── blaster-core (no deps) ──────────────┐
                         │ Universal CPG schema   stable FNV-1a node IDs     │
                         │ GraphStore::replace_file  (minimal diff, self-    │
                         │                            healing pending edges) │
                         │ contract linker  (Endpoint/Topic → MAPS_TO)       │
                         │ blast_radius     (max-confidence best-first)      │
                         └───────────────────────────────────────────────────┘
                                   │ GraphStore trait
                   ┌───────────────┴───────────────┐
              MemStore (reference)            RelateStore (Cypher + vector)
                                                   │
                              MCP server / CLI / web visualisation
```

### Universal CPG

| Nodes | Edges (A → B means *A depends on B* unless noted) |
|---|---|
| `Service` `File` `Function` `Method` `Type` `Field` | `CONTAINS` `CALLS` `REFERENCES` `USES_TYPE` `HAS_FIELD` |
| `Endpoint`, `Topic` (language-neutral contracts) | `EXPOSES`, `PUBLISHES` (producer → contract) · `REQUESTS`, `SUBSCRIBES` (consumer → contract) · `PAYLOAD` (contract → type) · `MAPS_TO` (field ↔ field, cross-language) |

How a change travels along each edge kind is defined in exactly one place,
`EdgeKind::propagation()`.

### Honest answers: confidence, not false certainty

Static analysis cannot be exact in the presence of reflection, dynamic
dispatch or string-built URLs. Every edge therefore carries evidence and a
confidence class, and every answer carries the **path** that justifies it.

| Class | Weight | Example |
|---|---|---|
| `exact` | 1.0 | resolved import / type |
| `contract` | 0.9 | json tag `total_cents` ↔ serde `rename = "total_cents"` |
| `heuristic` | 0.6 | `customer_id` ↔ `customerId` |
| `semantic` | 0.35 | embedding similarity only (vector search) |

Coarse hops ("a field changed, so the whole type is suspect") are additionally
multiplied by 0.5. Path confidence = product of hops; the engine returns, for
every reachable node, the single most credible path (Dijkstra on −ln conf),
deterministically ordered. **PRECISE** = confidence ≥ 0.8.

## Evidence

### Ground truth: `examples/shopfront`
A 5-service, 5-language monorepo — Go `orders-api`, TypeScript `web`, Python
`ml-pipeline`, Rust `fulfillment-worker`, Java/Spring `billing-service` —
connected by REST/JSON and the `orders.created` topic. Expected blast radii were written by hand from the
source and are enforced in `crates/blaster-core/tests/shopfront.rs`:

| Scenario | Must be PRECISE | Must be absent / coarse |
|---|---|---|
| S1: Go `Order.TotalCents` changes | `CreateOrder`, TS `createOrder` + `OrderSummary`, Py `basket_value_usd` → `handle` → `run`, Rust `decide` → `on_message` → `main`, Java `OrderPlaced.totalCents` (`@JsonProperty`) → `issue` → `onOrderPlaced` (`@KafkaListener`) + `forOrder` (`@GetMapping`) | `StatusBadge`, `formatMoney` (absent); `CustomerLink`, `customer_key` (coarse) |
| S2: Go `Order.CustomerID` changes | Py `customer_key` chain, Java `OrderPlaced.customerId` | TS `CustomerLink` at 0.6 (camelCase drift, heuristic) |
| S3: Go handler `GetOrder` changes | `GET /api/orders/{}`, TS `fetchOrder`, `OrderSummary`, Java `forOrder` (RestClient) → `GET /api/invoices/{}` | nothing in ML / worker |

Also tested: golden line spans match real source, serde renames are honoured,
breaking a contract removes the bridge, a one-line edit = **1 graph write**.

> While writing S1 the engine reported TS `createOrder()` as impacted, which the
> hand-written oracle had missed: it POSTs `total_cents`, and a changed Go tag
> leaves `TotalCents = 0` → HTTP 422. Verified by reading the code; oracle fixed.

### Through interfaces and dependency injection

Enterprise code calls interfaces, not classes: a Spring controller holds an
`OrderService`, a Go handler holds a `store.Store`. Blaster links every
interface or abstract method to the methods that implement it (Java
`implements` / `extends`, Go's structural interfaces, including calls through
struct fields), so a change to `OrderServiceImpl.place` reaches the
controller. With one implementation the link is certain; with several it is
marked heuristic (0.6), because which one runs is decided at run time.
`crates/blaster-extract/tests/dispatch.rs` covers both cases.

### Real parsing: tree-sitter pipeline reproduces the oracle exactly

`crates/blaster-extract/tests/conformance.rs` parses `examples/shopfront`
(Go, TypeScript/TSX, Python, Rust, Java) and requires the output to equal the
hand-written golden graph node-for-node and edge-for-edge (spans, wire names,
confidence, owner), and to give identical blast radii. `java_features.rs`
covers the Java patterns the demo does not use (Feign, RestTemplate with
concatenated URLs, JAX-RS, `@JsonNaming`, constants from other classes,
Rabbit), and `robustness.rs` feeds every extractor CRLF files, binary, huge
and minified files and 150 random mutations per file without a crash.

```
$ blaster analyze examples/shopfront internal/model.Order.TotalCents --min 0.8
parsed 21 files in 5 services (rust, java, python, go, typescript)
graph: 71 nodes, 144 edges, 28 cross-language bridges, 0 unresolved
```

### Relate is verified, not assumed

`crates/blaster-relate/tests/equivalence.rs` runs every operation against
both `RelateStore` (all reads via Cypher) and the reference `MemStore` and
requires identical graphs and blast radii: golden scenarios, incremental
edits, file delete/re-create, 150 randomised edits, close/re-open of a
durable single-file `.rl` store, Cypher `shortestPath` Go → TypeScript, the
vector index against brute force, and the one-statement Cypher blast radius
against the engine. A second connection in read-only mode refuses every write
before it runs (the agent's `cypher` tool uses it).

### Performance (release build, Windows laptop, 40k nodes / 78k edges)

| store | per-save re-index p50 | p95 | graph ops / save |
|---|---|---|---|
| `MemStore` (reference) | 0.05 ms | 0.08 ms | 2.0 |
| Relate in-memory | 0.77 ms | 1.19 ms | 2.0 |
| Relate durable single file (`.rl`) | 3.2 ms | 4.3 ms | 2.0 |

`cargo run -p blaster-relate --release --example relate_bench` reproduces these.

## At scale

`blaster bench-e2e` generates a 60-service, 5-language monorepo (1,872 files,
~121k lines, 1,836 cross-language bridges) whose ground truth is known, indexes
it end to end and checks every answer; any miss or leak fails the command and CI
([full report](docs/BENCHMARK.md)). Measured on a Windows laptop with the
release `blaster.exe`:

| | MemStore | Relate (durable `.rl`) |
|---|---|---|
| Recall of must-change symbols | 540/540 (100%) | 540/540 (100%) |
| Impacts leaking into unrelated services | 0 | 0 |
| Initial index (parse + store + link) | 0.9 s | 5.5 s |
| Save → fresh answer, body edit (p50 / p95) | 0.73 / 0.90 ms | 4.1 / 5.3 ms |
| Save → fresh answer, new field (p50) | 3.5 ms | 8.7 ms |
| Save → fresh answer, wire contract change (p50) | 0.81 ms | 11.8 ms |
| Blast-radius query (p50 / p95) | 0.05 / 0.21 ms | 4.8 / 17.7 ms |

At **one million lines** (500 services, 15,600 files; Linux VM with 2 vCPU)
every answer is still right (4,500/4,500, 0 leaks):

| 1M lines | MemStore | Relate (durable `.rl`) |
|---|---|---|
| First index: answering (`serve`, `ui`, `watch`) | 4.9 s | **7.1 s**, durable store written behind it (complete at 76 s) |
| First index: `blaster index` (waits for the durable store) | 4.9 s | 65 s |
| Reopen an existing store | – | 19 s |
| Peak memory | 416 MB | 1.36 GB (Relate's in-memory graph ~740 MB of it) |
| Save → fresh answer, body edit (p50) | 0.57 ms | 2.7 ms |
| Save → fresh answer, wire contract change (p50) | 0.92 ms | 10.6 ms |
| Save → fresh answer, new field (p50, re-extracts the service) | 8.0 ms | 13.8 ms |
| Blast-radius query (p50) | 0.13 ms | 11 ms |

What made that possible, measured on the same repository:

- **Incremental contract linking.** A save re-derives only the contracts it can
  affect and writes only the bridges that changed: a wire contract change went
  from 82 ms to 0.92 ms. A property test applies 400 random edits (fields
  removed, wire names swapped, payloads dropped, files deleted) and requires
  the incremental result to equal a full re-link after every one; it found a
  real bug on the way (payload edges a file owns between nodes it does not).
- **Parallel parsing** (`rayon`): files are independent once the symbol tables
  exist; the first index went from 8.3 s to 4.9 s on 2 cores and scales with
  the core count.
- **OS file events** (`notify`: inotify, ReadDirectoryChangesW, FSEvents)
  instead of re-walking the tree every tick; polling remains as a fallback
  (`BLASTER_POLL=1`, network drives) and bursts or overflows trigger one
  rescan.
- **Bounded transactions** for the first write of a large store (a single one
  exceeded Relate's 256 MiB WAL budget at this size).
- **Write-behind for the first index.** Writing 550,000 items into Relate takes
  about a minute, and most of it is Relate committing them (measured: not the
  fsync, not the indexes). The long-running commands therefore answer from the
  in-memory graph as soon as the repository is parsed and linked, and fill the
  durable store in bounded transactions between requests; edits made
  meanwhile queue behind it in order, Cypher says when it sees part of the
  graph, and a crash mid-fill is repaired on the next open. A test applies
  edits while the store is behind and checks every read before, during and
  after, and after a reopen.

## See it

`blaster ui <REPO> [--store graph.rl]` opens a live map on http://127.0.0.1:7878 —
services on two banks, their wire contracts as bridges in between. Pick or
search a symbol and the impact spreads hop by hop across languages. Save a
file and the map, the blast radius and a "no longer / newly affected" diff
update by themselves.

On large repositories (more than 600 symbols) picking a symbol redraws the map
with only its blast radius, so it stays readable: on the OpenTelemetry Demo that
is 133 of 3,089 symbols. "Show the whole map" switches back, and clicking a hit
in the side panel flies the map to it.

![Blast radius of a Go struct field reaching TypeScript, Python and Rust](docs/ui-precise.png)

The page is embedded in the binary (std-only HTTP + Server-Sent Events, no
network, no JS dependencies). `crates/blaster-cli/tests/ui_http.rs` drives its
API and waits for the live event after a file save.

## Use it from an AI agent (MCP)

`blaster serve <REPO> [--store graph.rl]` is a Model Context Protocol server
over stdio. A file watcher (OS events, polling fallback) re-indexes every saved file, so answers always
reflect the code on disk.

| Tool | What the agent gets |
|---|---|
| `blast_radius` | every affected symbol per service with file:line, PRECISE/coarse confidence and the dependency path that explains it |
| `impact_of_change` | same, for the innermost symbols overlapping a file + line range the agent is about to edit |
| `find_symbol` | fuzzy, convention-insensitive lookup across languages (Relate vector index) |
| `explain_path` | whether / how a change to A reaches B (impact path), else the structural connection (Cypher `shortestPath`) |
| `list_contracts` | the service map: endpoints and topics, producers, consumers, payload types per language |
| `cypher` | read-only Cypher over the live graph (`--store` only); writes are refused by Relate before they run |
| `graph_stats` | services, counts, unresolved refs, latency of the last incremental update |

Claude Code picks up `.mcp.json` in this repo automatically; for other clients:

```json
{ "mcpServers": { "blaster": { "command": "/path/to/blaster", "args": ["serve", "/path/to/repo", "--store", "/path/to/graph.rl"] } } }
```

`crates/blaster-cli/tests/mcp_live.rs` starts the real binary, speaks MCP,
edits TypeScript and Rust files on disk and asserts the answers change — for
the in-memory store and for a durable Relate store, including a restart that
reconciles the persisted graph with the working tree. Measured per save:
**0.3–0.8 ms** in memory, **~3–4 ms** with Relate (parse + diff + transaction
+ contract re-link).

`blaster watch <REPO> --symbol internal/model.Order.TotalCents` prints every
incremental update and the refreshed blast radius — handy for live demos.

## Use it on pull requests

`blaster diff <base>` compares the working tree with the merge base of `base`,
maps the changed lines to the innermost symbols they touch (and symbols the
change deleted), computes their blast radius in the graph they live in — the
base graph too, so a renamed JSON tag still reports the consumers on the other
side of the old link — and marks every hit the change itself does not touch.

```
$ blaster diff main --fail-on-untouched     # after renaming json:"total_cents" in Go only
**17 precise hit(s) are not touched by this change.** Other services affected: `billing-service`, `fulfillment-worker`, `ml-pipeline`, `web`.
| 0.90 | Field `src/types/order#Order.total_cents` | web | `services/web/src/types/order.ts:8` | **no** | ...
```

`action.yml` makes it a GitHub Action that keeps one PR comment up to date and
can fail the check; this repository runs it on itself
(`.github/workflows/blaster-pr.yml`). `crates/blaster-cli/tests/diff_git.rs`
drives it on a real git repository: rename, partial fix, deleted field,
Markdown output, error handling.

## Use it from Neo4j tools

```
blaster index path/to/repo --store graph.rl
relate serve --bolt 7687 --database graph.rl --read-only --auth none --ws-allow-origin https://browser.neo4j.io   # Neo4j Browser → bolt://localhost:7687
relate push --to aura.env --database graph.rl                          # copy to Neo4j Aura
```

[docs/NEO4J.md](docs/NEO4J.md) walks through it; [docs/CYPHER.md](docs/CYPHER.md)
has the queries (blast radius, drawn paths, service map, naming drift, riskiest
symbols, dead code). Every query in both files runs in CI against the real
store, and the Cypher blast radius must equal the engine's answer. Checked by
hand on 2026-12-02: Neo4j Browser on `relate serve` and a pushed Aura instance
return the same 20-row blast radius as the engine.

## Install

Download the archive for your system from the
[releases](https://github.com/dundaryusuf566-maker/blaster/releases) (Windows x64,
Linux x86_64, macOS Apple Silicon; each with a `.sha256`). On Windows:

```powershell
Invoke-WebRequest https://github.com/dundaryusuf566-maker/blaster/releases/download/v0.1.2/blaster-0.1.2-windows-x64.zip -OutFile blaster.zip
Expand-Archive blaster.zip -DestinationPath .
.\blaster-0.1.2-windows-x64\install.cmd    # copies blaster.exe to %LOCALAPPDATA%\Programs\Blaster and puts it on your PATH
```

Then, in a new terminal: `blaster --version`. No administrator rights are
needed; `install.cmd` is also what a double-click in Explorer runs, and
`powershell -ExecutionPolicy Bypass -File install.ps1 -Uninstall` removes it
again. Without installing, `.\blaster.exe` works from the unzipped folder.

On Linux / macOS: `tar xzf blaster-*.tar.gz && cd blaster-*/ && ./blaster --version`.
To build it yourself:

```
powershell -ExecutionPolicy Bypass -File tools\build-release.ps1   # Windows: static CRT, smoke-tested zip in dist\
bash tools/build-release.sh                                       # Linux / macOS: tar.gz in dist/
```

See [QUICKSTART.md](QUICKSTART.md) for the first five minutes.

## Run it

```bash
cargo test --release               # unit, ground truth, Relate equivalence, parser conformance (5 languages), robustness, Cypher docs, live MCP + UI, PR mode on git, synthetic ground truth
cargo run --release -p blaster-cli -- bench-e2e --domains 12                # ~95k-line polyglot benchmark
cargo run --release -p blaster-cli -- ui examples/shopfront                 # then open http://127.0.0.1:7878
cargo run --release -p blaster-cli -- analyze examples/shopfront internal/model.Order.TotalCents
cargo run --release -p blaster-cli -- analyze examples/shopfront com.shopfront.billing.OrderPlaced.totalCents
cargo run --release -p blaster-cli -- diff origin/main                       # PR impact report
cargo run --release -p blaster-cli -- index examples/shopfront --store shop.rl
cargo run --release -p blaster-cli -- contracts examples/shopfront            # every cross-service link, with evidence
cargo run --release -p blaster-cli -- analyze examples/shopfront crate::reserve::decide --store shop.rl
cargo run --release -p blaster-cli -- demo                                  # S1 on the golden graph
cargo run --release -p blaster-cli -- demo internal/http.GetOrder           # S3
cargo run --release -p blaster-cli -- demo crate::reserve::decide --min 0.3
cargo run --release -p blaster-cli -- bench --files 5000 --edits 2000
```

## On a real repository: OpenTelemetry Demo

The synthetic benchmark checks the engine against known answers; a real
repository checks the extractors. [open-telemetry/opentelemetry-demo](https://github.com/open-telemetry/opentelemetry-demo)
is a maintained polyglot microservice system whose services talk mostly gRPC
(`pb/demo.proto`), plus HTTP and Kafka. Shallow clone, 2026-12-02:

| | First version | After gRPC support | After the precision audit |
|---|---|---|---|
| Files indexed / skipped | 200 / 0 | 213 / 0 | 216 / 0 (Python inside a Node project no longer dropped) |
| Cross-service links (serve / call / publish / consume / payload) | 0 | 323 | 378 |
| Field bridges | 0 | 901 | 781 |
| Wrong claims found by the audit | – | 136 | **0** |
| Contracts with both sides found | 0 | 16 | 24 |

**Precision and recall were measured, not assumed**: every claim was checked
(protobuf ones by an independent script that applies protoc's naming rules,
the rest by reading the code), and the expected interactions were listed by
hand. All 16 gRPC call sites, 10 / 10 gRPC servers, 13 / 15 HTTP routes, the
Kafka topic (Go → C# and Kotlin) and 770 / 770 proto field bridges are found; the details, the 136 false claims the
audit removed (mostly Go protobuf bookkeeping fields) and how to reproduce it
are in [docs/AUDIT-OTEL.md](docs/AUDIT-OTEL.md). `blaster contracts <REPO>`
prints the same review for any repository.

Contracts now linked across services include gRPC `PlaceOrder` (TypeScript
frontend → Go checkout), `Charge` (Go → JavaScript payment), `GetAds` and
`ListRecommendations` (TypeScript → Java), `GetProduct` (Go and TypeScript →
Go), HTTP `POST /get-quote` and `/ship-order` (Go → Rust actix), and the
Next.js API routes that the Python Locust load generator calls. Changing
`CartItem.product_id` in the proto reaches the generated Go and ts-proto
fields, `checkout.prepOrderItems` → `PlaceOrder`, the `PlaceOrder` rpc and
the frontend gateway that calls it — every hop printed with its evidence.

What it does not see there, honestly: the services written in C++, Ruby,
Elixir and PHP (currency, email, flag UI, quote), so their contracts show
only one side; two routes generated by frameworks (FastMCP, Gradio); and two
calls whose URL comes entirely from configuration or a client library.

Covered by `crates/blaster-extract/tests/grpc_http_features.rs`: a
from-scratch repository with the same patterns (proto outside every service,
generated Go and ts-proto code, servers and clients in Go, TypeScript,
JavaScript, Python and Java, test doubles that must not count as servers,
Next.js routes behind a wrapper, Locust, a Go HTTP client, actix-web).

## Limits

Measured, not guessed:

- **A new field re-extracts its whole service** (its declarations changed, so resolution may change anywhere in it): ~8 ms at 1M lines, growing with the size of that one service.
- **The durable store's first write** takes about a minute per million lines (Relate's commit cost); the long-running commands answer after ~7 s and write it behind. Reopening an existing store takes ~19 s (9 s of it is Relate loading its graph, two thirds of that the symbol embeddings; halving their size cost too much lookup quality), after which every save is milliseconds.
- **Memory** is about 1.3 GB per million lines with the Relate store, about half of it Relate's in-memory graph; without `--store` it is ~420 MB. Beyond a few million lines, one store per service group is the way.
- **Contracts** are HTTP routes, message topics, JSON field names and gRPC / protobuf. OpenAPI, GraphQL and SQL schemas are not linked yet; topic names computed at run time (environment variables) are not resolved; calls through an interface reach its implementations (Java `implements` / `extends`, Spring beans injected by interface, Go structural interfaces), certain only when there is a single implementation; reflection, proxies generated at run time and Python / TypeScript / Rust interfaces are not followed.
- **Languages**: Go, TypeScript / JavaScript, Python, Rust, Java, Kotlin, C#. C++, Ruby, PHP and Elixir services are invisible (their contracts show one side only).
- The large-scale ground truth is synthetic (generated with known answers); on real repositories, confidence scores are the honest signal, not a recall number.

## Roadmap

- [x] **Core**: CPG schema, stable IDs, incremental store with self-healing edges, contract linker, blast-radius engine, ground-truth suite, benchmark
- [x] **RelateStore**: minimal-diff writes in one transaction, all reads via Cypher, durable `.rl`, verified equivalent to `MemStore`
- [x] **Extractors** (tree-sitter, two-pass with per-service symbol tables): Go, TypeScript/TSX, Python, Rust — reproduce `demo.rs` exactly
- [x] **Watcher**: OS file events with a polling fallback, per-file re-parse, service-wide re-resolve only when declarations change
- [x] **MCP server**: `blast_radius`, `impact_of_change`, `find_symbol` (vector index), `explain_path`, `list_contracts`, `graph_stats`
- [x] **Visualisation**: live web map with blast-wave animation and save-time diff (`blaster ui`)
- [x] Re-link only when a contract-touching file changes, from the write mirror (Relate body edit 268 ms → 2.3 ms on the cloud VM)
- [x] Large-scale end-to-end benchmark with ground truth (`bench-e2e`) and one-command release builds
- [x] **Java** (Spring MVC / WebFlux clients, Feign, JAX-RS, Jackson, Kafka / Rabbit / JMS listeners), in the demo and the benchmark
- [x] **PR mode** (`blaster diff`, GitHub Action with a self-updating comment) and CI on Windows and Linux (release builds for macOS too)
- [x] **Neo4j**: `:AFFECTS` relationships, documented and tested Cypher, read-only `cypher` MCP tool, Browser / Aura flow
- [x] **gRPC / protobuf** contracts and generated code; HTTP servers and clients in Go, TypeScript, Python and Java, actix / rocket servers in Rust; checked on the OpenTelemetry Demo
- [x] **Scale**: incremental contract linking, parallel parsing, OS file events, bounded initial transactions; checked at one million lines
- [x] **Precision audit** on OpenTelemetry Demo (docs/AUDIT-OTEL.md), `blaster contracts`, interface / DI dispatch, nested payloads
- [x] **C# and Kotlin** extractors, checked on the OTel Demo cart, accounting and fraud-detection services
- [x] **Write-behind first index** for very large repositories (answers after ~7 s at one million lines)
- [ ] Next: OpenAPI, GraphQL; a faster reopen of very large durable stores (cached declarations)

## Layout

```
crates/blaster-core     schema, store, linker, impact engine (no dependencies)
crates/blaster-relate   Relate backend + equivalence tests + benchmark
crates/blaster-extract  tree-sitter extractors (Go, TS/TSX, Python, Rust, Java, Kotlin, C#) + conformance / robustness tests
crates/blaster-cli      `blaster ui`, `serve` (MCP), `diff`, `index`, `watch`, `analyze`, `demo`, `bench`, `bench-e2e`
examples/shopfront      5-language demo monorepo + ground truth
docs/                   Neo4j guide, Cypher cookbook, benchmark report
action.yml, .github/    GitHub Action (PR comment) and CI / release workflows
```

License: Apache-2.0
