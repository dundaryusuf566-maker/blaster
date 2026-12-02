# Querying the Blaster graph with Cypher

Blaster stores its graph in [Relate](https://relatedb.ai), so every answer the
engine gives is also one Cypher query away — in the Relate CLI, in Neo4j
Browser over Bolt, from any Neo4j driver, or in Neo4j Aura after a push.
Every query on this page is executed against `examples/shopfront` by
`crates/blaster-relate/tests/cypher_docs.rs`; the blast-radius query is also
checked to return exactly what the Rust engine returns.

## Graph model

| Element | What it is |
|---|---|
| `(:Symbol)` | every code symbol and contract; unique `id`; `kind`, `lang`, `service`, `name`, `qname`, `file`, `start_line`, `end_line` |
| `:Function` `:Method` `:Type` `:Field` | code symbols, one extra label per kind |
| `:Endpoint` `:Topic` | language-neutral wire contracts (`service` is empty) |
| `CALLS` `REFERENCES` `USES_TYPE` `HAS_FIELD` | code dependencies, A depends on B |
| `EXPOSES` `REQUESTS` `PUBLISHES` `SUBSCRIBES` `PAYLOAD` | how code meets contracts |
| `MAPS_TO` | the same wire field in two languages; `confidence` is `contract` or `heuristic` |
| `AFFECTS` | derived: the direction a change travels, `weight` = how sure (0–1), `via` = the source relationship |

Parameters below use Neo4j Browser syntax, e.g. `:param qname => 'internal/model.Order.TotalCents'`
and `:param min => 0.5`.

The path queries use Cypher 25 graph pattern matching: `ACYCLIC` paths and a
quantified pattern whose `allReduce` floor stops a path as soon as its
confidence drops below `$min`. That pruning matters: the same field in five
languages forms a clique of `MAPS_TO` links, and a plain `[:AFFECTS*1..12]`
would enumerate every ordering through it. Relate runs them natively; on Neo4j
they need a Cypher 25 database (2026.03 or later for `ACYCLIC`). With
`$min >= 0.5` they answer in milliseconds on the demo; for the full radius
down to 0.2, ask the engine (`blaster analyze`, MCP `blast_radius`).

## What is in the graph

```cypher
MATCH (n:Symbol)
RETURN n.kind AS kind, count(*) AS symbols
ORDER BY symbols DESC
```

```cypher
MATCH (n:Symbol)
WHERE n.service <> ''
RETURN n.service AS service, n.lang AS language, count(*) AS symbols
ORDER BY service
```

## Blast radius: what breaks if this symbol changes

The confidence of a path is the product of its `weight`s; for every affected
symbol the most credible path wins. `>= 0.8` means *must change*.

```cypher
MATCH p = ACYCLIC (seed:Symbol {qname: $qname})(()-[rs:AFFECTS]->()){1,12}(hit:Symbol)
WHERE allReduce(c = 1.0, r IN rs | c * r.weight, c >= $min)
WITH hit, reduce(c = 1.0, r IN relationships(p) | c * r.weight) AS conf, length(p) AS hops
ORDER BY conf DESC, hops ASC
WITH hit, collect([conf, hops])[0] AS best
RETURN hit.service AS service, hit.qname AS symbol, hit.file AS file, hit.start_line AS line,
       best[0] AS confidence, best[1] AS hops
ORDER BY confidence DESC, hops ASC, symbol
```

The same, drawn: in Neo4j Browser this returns the must-change paths as a graph.

```cypher
MATCH p = ACYCLIC (seed:Symbol {qname: $qname})(()-[rs:AFFECTS]->()){1,12}(:Symbol)
WHERE allReduce(c = 1.0, r IN rs | c * r.weight, c >= 0.8)
RETURN p
```

## Why: the most credible path between two symbols

```cypher
MATCH p = ACYCLIC (a:Symbol {qname: $from})(()-[rs:AFFECTS]->()){1,12}(b:Symbol {qname: $to})
WHERE allReduce(c = 1.0, r IN rs | c * r.weight, c >= $min)
WITH p, reduce(c = 1.0, r IN relationships(p) | c * r.weight) AS conf
RETURN [n IN nodes(p) | n.service + ':' + n.name] AS path,
       [r IN relationships(p) | r.via] AS via, conf AS confidence
ORDER BY confidence DESC, length(p) ASC
LIMIT 1
```

## Service map: who serves, calls, publishes and consumes what

```cypher
MATCH (c:Symbol)
WHERE c.kind IN ['Endpoint', 'Topic']
OPTIONAL MATCH (p:Symbol)-[:EXPOSES|PUBLISHES]->(c)
OPTIONAL MATCH (q:Symbol)-[:REQUESTS|SUBSCRIBES]->(c)
RETURN c.kind AS kind, c.qname AS contract,
       collect(DISTINCT p.service) AS producers, collect(DISTINCT q.service) AS consumers
ORDER BY kind, contract
```

## Naming drift: fields that only match by convention

`customer_id` in Go and `customerId` in TypeScript still line up, but nothing
enforces it. These are the bridges worth turning into a real contract.

```cypher
MATCH (a:Symbol)-[m:MAPS_TO]->(b:Symbol)
WHERE m.confidence = 'heuristic'
RETURN a.service AS service_a, a.qname AS field_a, b.service AS service_b, b.qname AS field_b, m.evidence AS evidence
ORDER BY service_a, field_a
```

## Riskiest symbols: changes that break the most other services

```cypher
MATCH p = ACYCLIC (s:Symbol)(()-[rs:AFFECTS]->()){1,12}(hit:Symbol)
WHERE s.kind IN ['Field', 'Type']
  AND allReduce(c = 1.0, r IN rs | c * r.weight, c >= 0.8)
  AND hit.service <> '' AND hit.service <> s.service
RETURN s.service AS service, s.qname AS symbol,
       count(DISTINCT hit.service) AS services_broken, count(DISTINCT hit) AS symbols_broken
ORDER BY services_broken DESC, symbols_broken DESC, symbol
LIMIT 10
```

## Functions nothing calls

Entry points (handlers, subscribers) are excluded.

```cypher
MATCH (f:Symbol)
WHERE f.kind IN ['Function', 'Method']
  AND NOT EXISTS { MATCH ()-[:CALLS|REFERENCES]->(f) }
  AND NOT EXISTS { MATCH (f)-[:EXPOSES|SUBSCRIBES]->() }
RETURN f.service AS service, f.qname AS function, f.file AS file
ORDER BY service, function
```
