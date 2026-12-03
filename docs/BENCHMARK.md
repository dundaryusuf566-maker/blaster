# Benchmarks

Reproduce: `cargo run --release -p blaster-cli -- bench-e2e --domains 12 --edits 300 --stores mem,relate-file`

The Windows numbers below are the reference; the newest run comes first. The earlier runs on two machines, without the Java services, are kept for comparison.

## Windows laptop after the scale work, 2026-12-02

`bench-e2e --domains 12 --edits 100 --stores mem,relate,relate-file`, release build, same repository as the next section (60 services, 1,872 files, ~121k lines, 180 ground-truth expectations). Compared with the run below: first parse 1.7 s → 0.85 s (parallel), new field 19 ms → 3.5 ms (MemStore) and 23 ms → 8.7 ms (Relate), wire contract change 7.3 ms → 0.81 ms and 17 ms → 11.8 ms (incremental linking).

#### Initial index and correctness

| Store | Parse + extract | Store writes | Contract link | Nodes | Edges | Bridges | Unresolved | Recall (PRECISE) | Heuristic tier | Cross-domain leaks |
|---|---|---|---|---|---|---|---|---|---|---|
| MemStore (in-memory) | 824 ms | 50 ms | 9 ms | 19692 | 22404 | 1836 | 0 | 540/540 (100.0%) | 36/36 | 0 |
| Relate (in-memory) | 853 ms | 4274 ms | 259 ms | 19692 | 22404 | 1836 | 0 | 540/540 (100.0%) | 36/36 | 0 |
| Relate (durable .rl file) | 829 ms | 4305 ms | 337 ms | 19692 | 22404 | 1836 | 0 | 540/540 (100.0%) | 36/36 | 0 |

#### Save → fresh answer (parse + diff + store + re-link)

| Store | Edit | Count | p50 | p95 | Graph writes / save | Files re-extracted / save |
|---|---|---|---|---|---|---|
| MemStore (in-memory) | body edit | 80 | 0.73 ms | 0.90 ms | 1.0 | 1.0 |
| MemStore (in-memory) | new field (declaration) | 15 | 3.54 ms | 3.92 ms | 3.0 | 39.0 |
| MemStore (in-memory) | wire contract change | 5 | 0.81 ms | 0.87 ms | 20.0 | 1.0 |
| Relate (in-memory) | body edit | 80 | 1.50 ms | 2.03 ms | 1.0 | 1.0 |
| Relate (in-memory) | new field (declaration) | 15 | 5.76 ms | 6.52 ms | 3.0 | 39.0 |
| Relate (in-memory) | wire contract change | 5 | 5.33 ms | 6.44 ms | 20.0 | 1.0 |
| Relate (durable .rl file) | body edit | 80 | 4.13 ms | 5.32 ms | 1.0 | 1.0 |
| Relate (durable .rl file) | new field (declaration) | 15 | 8.73 ms | 9.57 ms | 3.0 | 39.0 |
| Relate (durable .rl file) | wire contract change | 5 | 11.79 ms | 12.29 ms | 20.0 | 1.0 |

#### Blast-radius query

| Store | p50 | p95 |
|---|---|---|
| MemStore (in-memory) | 0.05 ms | 0.21 ms |
| Relate (in-memory) | 4.55 ms | 17.44 ms |
| Relate (durable .rl file) | 4.81 ms | 17.72 ms |

## Windows laptop, 5 languages, before the scale work (release `blaster.exe` from `tools\build-release.ps1`), 2026-12-02

Synthetic polyglot monorepo: 60 services (Go, TypeScript, Python, Rust, Java), 1,872 source files, ~121k lines; 180 ground-truth expectations.

#### Initial index and correctness

| Store | Parse + extract | Store writes | Contract link | Nodes | Edges | Bridges | Unresolved | Recall (PRECISE) | Heuristic tier | Cross-domain leaks |
|---|---|---|---|---|---|---|---|---|---|---|
| MemStore (in-memory) | 1681 ms | 47 ms | 9 ms | 19692 | 22404 | 1836 | 0 | 540/540 (100.0%) | 36/36 | 0 |
| Relate (durable .rl file) | 1633 ms | 4235 ms | 333 ms | 19692 | 22404 | 1836 | 0 | 540/540 (100.0%) | 36/36 | 0 |

#### Save → fresh answer (parse + diff + store + re-link)

| Store | Edit | Count | p50 | p95 | Graph writes / save | Files re-extracted / save |
|---|---|---|---|---|---|---|
| MemStore (in-memory) | body edit | 253 | 0.70 ms | 0.77 ms | 1.0 | 1.0 |
| MemStore (in-memory) | new field (declaration) | 38 | 19.17 ms | 20.25 ms | 3.0 | 39.0 |
| MemStore (in-memory) | wire contract change | 9 | 7.29 ms | 8.29 ms | 18.7 | 1.0 |
| Relate (durable .rl file) | body edit | 253 | 3.65 ms | 4.36 ms | 1.0 | 1.0 |
| Relate (durable .rl file) | new field (declaration) | 38 | 23.36 ms | 24.57 ms | 3.0 | 39.0 |
| Relate (durable .rl file) | wire contract change | 9 | 17.07 ms | 18.48 ms | 18.7 | 1.0 |

#### Blast-radius query

| Store | p50 | p95 |
|---|---|---|
| MemStore (in-memory) | 0.04 ms | 0.21 ms |
| Relate (durable .rl file) | 4.48 ms | 16.25 ms |

## One million lines: first index, reopen and memory (Linux cloud VM, 2 vCPU), 2026-12-03

Same repository as below (500 services, 15,600 files, 164,200 nodes, 186,700 edges, 15,300 bridges), with the write-behind first index.

| | Result |
|---|---|
| `blaster watch --store new.rl`: first answer | 7.1 s (parse + link; the durable store is written behind) |
| Durable store complete | 76 s after start (63.5 s of background writes) |
| `blaster index --store new.rl` (waits for the store) | parse 6.6 s, store 52.9 s, link 4.3 s |
| Reopen (`blaster index --store existing.rl`) | parse 6.7 s, store 13.1 s (Relate open 9.6 s, hydrate 2.9 s), link 0.1 s |
| Peak memory, Relate store | 1.36 GB (Relate alone, opening the store: ~740 MB) |
| Peak memory, in-memory only | 416 MB |
| Store file | 194 MB |

Where the first write goes (`BLASTER_TRACE=1`): node statements 12.0 s, edge statements 5.1 s, `:AFFECTS` statements 4.5 s, commits 28.0 s. Commit time was unchanged with `RELATE_DURABILITY_MODE=everysecond` or `snapshot`, without the vector index, and without the property indexes, so it is Relate applying the writes, about 50 µs per item; hence writing it behind instead of making it faster.

Where reopening goes: Relate loading the store 9.4 s, of which the symbol embeddings are about 6 s (3.2 s without them). 64-dimension embeddings opened in 7.0 s but no longer found `TotalCents` for the misspelled query "totl cents", so they stay at 128.

## One million lines after the scale work (Linux cloud VM, 2 vCPU), 2026-12-02

Same command and repository as the next section, after incremental contract linking, parallel parsing and bounded initial transactions. A wire contract change dropped from 82 ms to 0.92 ms (MemStore) and from 90 ms to 10.6 ms (Relate); the first in-memory index from 8.3 s to 4.9 s.

#### Initial index and correctness

| Store | Parse + extract | Store writes | Contract link | Nodes | Edges | Bridges | Unresolved | Recall (PRECISE) | Heuristic tier | Cross-domain leaks |
|---|---|---|---|---|---|---|---|---|---|---|
| MemStore (in-memory) | 4369 ms | 433 ms | 85 ms | 164100 | 186700 | 15300 | 0 | 4500/4500 (100.0%) | 300/300 | 0 |
| Relate (durable .rl file) | 4376 ms | 53699 ms | 5191 ms | 164100 | 186700 | 15300 | 0 | 4500/4500 (100.0%) | 300/300 | 0 |

#### Save → fresh answer (parse + diff + store + re-link)

| Store | Edit | Count | p50 | p95 | Graph writes / save | Files re-extracted / save |
|---|---|---|---|---|---|---|
| MemStore (in-memory) | body edit | 80 | 0.57 ms | 0.67 ms | 1.0 | 1.0 |
| MemStore (in-memory) | new field (declaration) | 15 | 8.03 ms | 12.63 ms | 3.0 | 39.0 |
| MemStore (in-memory) | wire contract change | 5 | 0.92 ms | 1.01 ms | 20.0 | 1.0 |
| Relate (durable .rl file) | body edit | 80 | 2.66 ms | 3.39 ms | 1.0 | 1.0 |
| Relate (durable .rl file) | new field (declaration) | 15 | 13.81 ms | 15.81 ms | 3.0 | 39.0 |
| Relate (durable .rl file) | wire contract change | 5 | 10.61 ms | 12.54 ms | 20.0 | 1.0 |

#### Blast-radius query

| Store | p50 | p95 |
|---|---|---|
| MemStore (in-memory) | 0.13 ms | 0.39 ms |
| Relate (durable .rl file) | 11.01 ms | 17.78 ms |

## One million lines (Linux cloud VM, 2 vCPU), 2026-12-02 — before the scale work

`bench-e2e --domains 100 --edits 100 --stores mem,relate-file`: 500 services in 5 languages, 15,600 files, 1,012,400 lines, 1,500 ground-truth expectations. Peak memory of the whole run 1.3 GB; the durable store is 194 MB.

This run found a real limit: a single initial-load transaction exceeded Relate's 256 MiB WAL budget. The initial load is now committed in bounded chunks (`RelateStore::replace_files`, tested equal to a one-shot load in `large_initial_load_is_committed_in_chunks_and_equals_memstore`).

#### Initial index and correctness

| Store | Parse + extract | Store writes | Contract link | Nodes | Edges | Bridges | Unresolved | Recall (PRECISE) | Heuristic tier | Cross-domain leaks |
|---|---|---|---|---|---|---|---|---|---|---|
| MemStore (in-memory) | 7521 ms | 632 ms | 119 ms | 164100 | 186700 | 15300 | 0 | 4500/4500 (100.0%) | 300/300 | 0 |
| Relate (durable .rl file) | 8865 ms | 58651 ms | 6135 ms | 164100 | 186700 | 15300 | 0 | 4500/4500 (100.0%) | 300/300 | 0 |

#### Save → fresh answer (parse + diff + store + re-link)

| Store | Edit | Count | p50 | p95 | Graph writes / save | Files re-extracted / save |
|---|---|---|---|---|---|---|
| MemStore (in-memory) | body edit | 80 | 0.65 ms | 0.93 ms | 1.0 | 1.0 |
| MemStore (in-memory) | new field (declaration) | 15 | 90.33 ms | 114.50 ms | 3.0 | 39.0 |
| MemStore (in-memory) | wire contract change | 5 | 81.79 ms | 101.53 ms | 20.0 | 1.0 |
| Relate (durable .rl file) | body edit | 80 | 2.57 ms | 4.24 ms | 1.0 | 1.0 |
| Relate (durable .rl file) | new field (declaration) | 15 | 96.14 ms | 106.51 ms | 3.0 | 39.0 |
| Relate (durable .rl file) | wire contract change | 5 | 90.32 ms | 114.51 ms | 20.0 | 1.0 |

#### Blast-radius query

| Store | p50 | p95 |
|---|---|---|
| MemStore (in-memory) | 0.16 ms | 0.61 ms |
| Relate (durable .rl file) | 10.63 ms | 15.10 ms |

## Earlier runs: 4 languages, 48 services (before Java)

### Windows laptop, 2026-12-02

#### Initial index and correctness

| Store | Parse + extract | Store writes | Contract link | Nodes | Edges | Bridges | Unresolved | Recall (PRECISE) | Heuristic tier | Cross-domain leaks |
|---|---|---|---|---|---|---|---|---|---|---|
| MemStore (in-memory) | 1124 ms | 35 ms | 6 ms | 15624 | 17808 | 1224 | 0 | 396/396 (100.0%) | 36/36 | 0 |
| Relate (durable .rl file) | 1185 ms | 2791 ms | 85 ms | 15624 | 17808 | 1224 | 0 | 396/396 (100.0%) | 36/36 | 0 |

#### Save → fresh answer (parse + diff + store + re-link)

| Store | Edit | Count | p50 | p95 | Graph writes / save | Files re-extracted / save |
|---|---|---|---|---|---|---|
| MemStore (in-memory) | body edit | 253 | 0.70 ms | 0.78 ms | 1.0 | 1.0 |
| MemStore (in-memory) | new field (declaration) | 38 | 17.37 ms | 18.05 ms | 3.0 | 39.0 |
| MemStore (in-memory) | wire contract change | 9 | 5.84 ms | 6.48 ms | 15.7 | 1.0 |
| Relate (durable .rl file) | body edit | 253 | 4.00 ms | 4.95 ms | 1.0 | 1.0 |
| Relate (durable .rl file) | new field (declaration) | 38 | 21.18 ms | 23.30 ms | 3.0 | 39.0 |
| Relate (durable .rl file) | wire contract change | 9 | 14.54 ms | 16.46 ms | 15.7 | 1.0 |

#### Blast-radius query

| Store | p50 | p95 |
|---|---|---|
| MemStore (in-memory) | 0.03 ms | 0.22 ms |
| Relate (durable .rl file) | 3.49 ms | 12.53 ms |

### Linux cloud VM, 2026-12-02

Measured on a Linux cloud VM (2 vCPU, Intel(R) Xeon(R) Processor @ 2.10GHz), release build, single-threaded.

Synthetic polyglot monorepo: 48 services (Go, TypeScript, Python, Rust), 1512 source files, 94980 lines; 180 ground-truth expectations. 

### Initial index and correctness

| Store | Parse + extract | Store writes | Contract link | Nodes | Edges | Bridges | Unresolved | Recall (PRECISE) | Heuristic tier | Cross-domain leaks |
|---|---|---|---|---|---|---|---|---|---|---|
| MemStore (in-memory) | 690 ms | 31 ms | 4 ms | 15624 | 17808 | 1224 | 0 | 396/396 (100.0%) | 36/36 | 0 |
| Relate (durable .rl file) | 686 ms | 3056 ms | 130 ms | 15624 | 17808 | 1224 | 0 | 396/396 (100.0%) | 36/36 | 0 |

### Save → fresh answer (parse + diff + store + re-link)

| Store | Edit | Count | p50 | p95 | Graph writes / save | Files re-extracted / save |
|---|---|---|---|---|---|---|
| MemStore (in-memory) | body edit | 253 | 0.59 ms | 1.01 ms | 1.0 | 1.0 |
| MemStore (in-memory) | new field (declaration) | 38 | 13.97 ms | 16.37 ms | 3.0 | 39.0 |
| MemStore (in-memory) | wire contract change | 9 | 3.90 ms | 6.37 ms | 15.7 | 1.0 |
| Relate (durable .rl file) | body edit | 253 | 2.32 ms | 2.95 ms | 1.0 | 1.0 |
| Relate (durable .rl file) | new field (declaration) | 38 | 18.15 ms | 21.67 ms | 3.0 | 39.0 |
| Relate (durable .rl file) | wire contract change | 9 | 11.21 ms | 16.32 ms | 15.7 | 1.0 |

### Blast-radius query

| Store | p50 | p95 |
|---|---|---|
| MemStore (in-memory) | 0.03 ms | 0.12 ms |
| Relate (durable .rl file) | 3.05 ms | 13.35 ms |

## What the numbers mean

- **Recall (PRECISE)**: for every Go struct field the generator knows which TypeScript components, Python features and Rust functions read it over the wire; all of them must be reported with confidence >= 0.8.
- **Heuristic tier**: fields matched only by naming convention (`customer_id` vs `customerId`) must be reported, but below 0.8.
- **Cross-domain leaks**: entity names repeat in all 12 domains; an impact that crosses into another domain's services would be a false positive. There are none.
- **Body edit**: a function body changes; 1 file re-parsed, 1 graph write, no contract re-link.
- **New field**: a TypeScript interface gains a field; the whole service (39 files) is re-resolved, the store diff keeps it to ~3 writes.
- **Wire contract change**: a serde `rename` is added/removed; cross-language bridges are re-derived and ~16 graph writes applied.

## Optimisation found by this benchmark

Before: every save re-derived all 1,224 bridges, through Cypher reads on Relate: 268 ms p50 per body edit (Relate) and 5.2 ms (memory). After: bridges are re-derived only when a contract-relevant fragment changes, and from the store's write mirror: 2.3 ms and 0.59 ms.
