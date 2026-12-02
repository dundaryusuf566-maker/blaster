# Blaster with Neo4j tools

Blaster's graph lives in Relate, Neo4j's embedded graph database. That means
tools that speak Bolt and Cypher work on it: Neo4j Browser, the official
drivers, and (through `relate push`) Neo4j Aura.

There are three ways in, from lightest to heaviest.

| Goal | Command | Notes |
|---|---|---|
| Ask the graph from an AI agent | `blaster serve <repo> --store graph.rl` | MCP tool `cypher` (read-only) |
| Look at it in Neo4j Browser | `relate serve --bolt 7687 --database graph.rl --read-only --auth none --ws-allow-origin https://browser.neo4j.io` | Local, nothing leaves the machine |
| Share it with a team | `relate push --to aura.env --database graph.rl` | Copies the graph into Neo4j Aura |

## 1. Build the store

```powershell
blaster index path\to\repo --store graph.rl
```

This indexes once, prints a report (services, symbols, edges, cross-language
bridges, skipped files and why) and exits. Run `blaster watch` or `blaster ui`
with the same `--store` to keep it current while you edit.

## 2. Open it in Neo4j Browser

Install the Relate CLI once:

```powershell
irm https://relatedb.ai/install.ps1 | iex
```

Serve the store read-only over Bolt:

```powershell
relate serve --bolt 7687 --database graph.rl --read-only --auth none --ws-allow-origin https://browser.neo4j.io
```

Then open https://browser.neo4j.io and connect to `bolt://localhost:7687`
with no authentication. With `--auth none`, Relate accepts Bolt-over-WebSocket
only from loopback origins; `--ws-allow-origin https://browser.neo4j.io` lets
the hosted Browser in. The server binds to 127.0.0.1 only, so nothing else on
the network can reach it.

A `.rl` file can have one writer. Stop `blaster watch` / `blaster ui` before
serving it read-only, or index into a second file for browsing.

Good first queries (the full set is in [CYPHER.md](CYPHER.md), where every
query runs in CI against the real store). They use Cypher 25 path patterns
(`ACYCLIC`, `allReduce`); the reason is explained there.

```cypher
// What does changing Order.TotalCents break, across services?
MATCH p = ACYCLIC (:Symbol {qname: 'internal/model.Order.TotalCents'})(()-[rs:AFFECTS]->()){1,12}(hit:Symbol)
WHERE allReduce(c = 1.0, r IN rs | c * r.weight, c >= 0.8)
RETURN hit.service, hit.qname, max(reduce(c = 1.0, r IN relationships(p) | c * r.weight)) AS confidence
ORDER BY confidence DESC
```

```cypher
// Draw the precise paths (graph view)
MATCH p = ACYCLIC (:Symbol {qname: 'internal/model.Order.TotalCents'})(()-[rs:AFFECTS]->()){1,12}(:Symbol)
WHERE allReduce(c = 1.0, r IN rs | c * r.weight, c >= 0.8)
RETURN p
```

```cypher
// Service map: which services touch which, and how
MATCH (a:Symbol)-[r:REQUESTS|PUBLISHES|SUBSCRIBES|MAPS_TO]->(b:Symbol)
WHERE a.service <> b.service
RETURN a.service AS from, type(r) AS how, b.service AS to, count(*) AS links
ORDER BY links DESC
```

## 3. Push to Neo4j Aura

Create a credentials file (the one Aura gives you when you create an instance
works as is). Keep it out of git:

```
NEO4J_URI=neo4j+s://<id>.databases.neo4j.io
NEO4J_USERNAME=neo4j
NEO4J_PASSWORD=<password>
NEO4J_DATABASE=neo4j
```

Then:

```powershell
relate push --to aura.env --database graph.rl
```

`relate push` merges on Blaster's uniqueness constraint (`Symbol.id`), so
pushing again after more edits updates the Aura copy instead of duplicating
it. It needs the store to itself: a running `blaster watch` / `blaster ui` or even a
read-only `relate serve` on the same file makes it fail with `storage locked`.
Stop them, or push a copy (`Copy-Item graph.rl graph-push.rl`).

Measured on the shopfront example (Windows laptop → Neo4j Aura):

```
entity                            total  created  updated  skipped  merge key
Field:Symbol                         27       27        0        0  id
Function:Symbol                      19       19        0        0  id
...
(Symbol)-[:AFFECTS]->(Symbol)       172      172        0        0
(Symbol)-[:MAPS_TO]->(Symbol)        28       28        0        0
pushed 386 rows in 17 statements (262327 bytes) in 10543 ms
```

All 70 symbols, 144 code relationships and 172 `:AFFECTS` arrive (Aura shows
70 nodes and 316 relationships). The pruned Cypher 25 blast-radius query from
[CYPHER.md](CYPHER.md) returns the same 20 rows in three places: the Rust
engine, Neo4j Browser on `relate serve` (17 ms), and the Aura console's Query
tool (410 ms, including the round trip).

Embeddings are stored in `n.emb` as Relate `VECTOR` values. Indexes are not
part of the push; to use vector search in Aura, create the index there:

```cypher
CREATE VECTOR INDEX symbol_emb IF NOT EXISTS
FOR (n:Symbol) ON (n.emb)
OPTIONS {indexConfig: {`vector.dimensions`: 128, `vector.similarity_function`: 'cosine'}}
```

## 4. The `cypher` MCP tool

When `blaster serve` runs with `--store`, agents get a `cypher` tool next to
`blast_radius`. It runs on a second Relate connection opened in read-only
mode, so Relate's planner refuses `CREATE`, `MERGE`, `SET`, `DELETE` and the
rest before anything executes (covered by `read_only_cypher_refuses_writes_and_returns_json`
and the live MCP test). Results come back as JSON, capped at `limit` rows
(default 100), with nodes as `{labels, properties}` and embeddings left out.

Example agent call:

```json
{"name": "cypher", "arguments": {
  "query": "MATCH (f:Field)-[m:MAPS_TO]->(g:Field) WHERE m.confidence < 0.8 RETURN f.qname, g.qname, m.confidence",
  "params": {}
}}
```

## Graph model

See the table at the top of [CYPHER.md](CYPHER.md). In short: every symbol is a
`:Symbol` node with a second label for its kind, code relationships are typed
(`CALLS`, `MAPS_TO`, …), and `:AFFECTS {weight, via}` relationships are the
precomputed "a change here reaches there" edges that make blast radius a plain
Cypher query. Blaster keeps `:AFFECTS` in sync in the same transaction as every
incremental update.
