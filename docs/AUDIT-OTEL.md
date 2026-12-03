# Precision and recall on a real repository: OpenTelemetry Demo

The synthetic benchmark checks the engine against answers that are known by
construction. It cannot tell whether the extractors are right about code
written by other people. This audit does: every cross-service claim Blaster
makes on [open-telemetry/opentelemetry-demo](https://github.com/open-telemetry/opentelemetry-demo)
(shallow clone, 2026-12-02) was checked, and the interactions it should have
found were listed by hand and compared.

## Method

`blaster contracts <repo> --format tsv` lists every claim with the source
location of both sides and its evidence:

- **links**: code that serves or calls an endpoint / rpc, and the payload
  types a contract carries;
- **bridges**: field ↔ field matches across services (`MAPS_TO`).

Each claim was checked one of two ways:

| Claims | How they were checked |
|---|---|
| Protobuf payload links and field bridges | `tools/audit/otel_check.py` re-derives, from `pb/demo.proto` and the naming rules of protoc-gen-go and ts-proto (not from Blaster's code), which generated field is which proto field, and checks every claim. It also counts the bridges that *should* exist: every proto field between every pair of generated copies. |
| Servers, clients, JSON payloads and JSON bridges | Read one by one in the source (file and line are in the report). |

Recall was measured against a hand-made list of the interactions in the
services written in supported languages (grep for every gRPC stub, HTTP
client and route registration, then reading the code).

## Precision

| | Before the audit | After |
|---|---|---|
| Claims | 1,224 (323 links, 901 bridges) | 1,159 (378 links, 781 bridges) |
| Wrong | **136** | **0 found** |
| Precision | 88.9 % | 100 % of what was checked (all of it) |

What was wrong, and the fix:

| Claims | Cause | Fix |
|---|---|---|
| 133 bridges | Go protobuf structs have unexported bookkeeping fields (`state`, `sizeCache`, `unknownFields`); the two generated copies (checkout, product-catalog) were bridged on them. | Go unexported fields and `json:"-"` never reach the wire; neither do serde `skip` and Java `transient` / `@JsonIgnore` fields. |
| 1 bridge | `Address.State` (the proto field) matched `Address.state` (the bookkeeping field) by folded name. | Same fix. |
| 2 links | Tests calling `(&productCatalog{}).GetProduct(…)` in-process were reported as gRPC clients. | Calls on a composite-literal receiver resolve to the local method. |
| (5 links, noise) | gRPC health checks (`grpc.health.v1`) linked every service that implements them to every caller. True, but useless for impact. | gRPC's own protocols (`grpc.*` packages) are not contracts. |

124 correct bridges between generated Go and TypeScript code were also
labelled *heuristic* (naming convention). Both sides are generated from the
same proto field by deterministic rules, so they are now *contract* grade.

## Recall

Services in supported languages (Go, TypeScript / JavaScript, Python, Rust,
Java, Kotlin, C#): checkout, product-catalog, frontend, react-native-app,
payment, ad, recommendation, shipping, load-generator, agent, chatbot, mcp,
cart (C#), accounting (C#), fraud-detection (Kotlin), plus test suites and
shared code. Still outside: currency (C++), email (Ruby), quote (PHP), flag
UI (Elixir).

| Interactions | Before | After | Still missed, and why |
|---|---|---|---|
| gRPC servers | 7 / 7 | 10 / 10 | – (the 3 new ones are the C# cart service) |
| gRPC call sites | 15 / 16 | 16 / 16 (+ 6 in the C# cart tests) | – (the miss was a Java stub called through `withDeadlineAfter(…)`, injected as an imported `…BlockingStub`) |
| HTTP routes | 12 / 15 | 13 / 15 | `/mcp` (served by the FastMCP library) and Gradio's generated `/gradio_api/*` routes: framework-generated, no route in the code |
| HTTP client call sites | 25 | 64 | chatbot → agent (the whole URL comes from a config object) and agent → MCP (made inside an MCP client library) |
| Proto field bridges (every field × every pair of generated copies) | 767 / 770 | 770 / 770 | – |
| JSON-over-HTTP field bridges | 0 | 11 (checkout → shipping, two levels deep) | – |
| Kafka topic (checkout → accounting, fraud-detection) | 0 / 1 | 1 / 1 | – (Go → C# and Kotlin; the name is an environment variable with the default `orders` in all three, which is what is linked) |

What was missing, and the fix:

- **Python**: routes registered by calling the decorator
  (`self.app.post("/prompt")(self.handle_prompt)`), `add_api_route` /
  `add_url_rule`; URLs built in a local variable before the call.
- **Mixed-language directories**: a Python file inside a Node project
  (`src/shared/tools.py`, used by the agent and MCP services) was silently not
  indexed. Files in another language than their service's manifest now get an
  implicit service at the same root, so nothing is dropped.
- **TypeScript**: `fetch(\`${SHIPPING_ADDR}/get-quote\`, { method: 'POST' })`
  (a base URL in a template), `request({ url: \`${basePath}/cart\`, method })`
  with `basePath` a constant, and `cy.request('POST', url)`.
- **Java**: gRPC stubs through `withDeadlineAfter(…)` and the other
  configured-copy methods; stub types imported by their nested name.
- **Rust**: HTTP clients (reqwest, awc, surf) with `format!` URLs; `use x::*`
  imports; `Vec<T>` and other collections carry `T`.
- **Go**: payloads written as map literals
  (`json.Marshal(map[string]any{"address": a, "items": items})`), and client
  payloads attached to the endpoint they are sent to.
- **Nested payloads**: when two payload fields match, the types they carry are
  matched too (up to three levels), so `checkout`'s `*pb.Address` reaches
  `shipping`'s Rust `Address` through `POST /get-quote`. The incremental linker
  re-derives a contract when a nested type changes (covered by the property
  test).

Every fix has a from-scratch regression test in
`crates/blaster-extract/tests/audit_regressions.rs`.

- **C# and Kotlin**: new extractors (ASP.NET controllers and minimal APIs,
  gRPC servers and clients, HttpClient, Confluent.Kafka; Spring, Ktor, gRPC
  stubs, RestTemplate / WebClient, Kafka), checked on the cart, accounting
  and fraud-detection services.
- **Topics with a default**: `os.Getenv("KAFKA_TOPIC")` falling back to
  `"orders"` in a Go getter, `?? "orders"` in C#, `?: "orders"` in Kotlin.

## Reproduce

```bash
git clone --depth 1 https://github.com/open-telemetry/opentelemetry-demo
blaster contracts opentelemetry-demo --format tsv > otel.tsv
python3 tools/audit/otel_check.py opentelemetry-demo otel.tsv
blaster contracts opentelemetry-demo > otel.md        # the readable report
```

`otel_check.py` prints `not confirmed: 0` and `proto field bridges: 770 of 770
expected` on the clone used here; a newer upstream commit can change the
counts.

## What this does not show

One repository is evidence, not proof. OTel Demo leans on gRPC with generated
code, which is the easiest case for exact matching; hand-written JSON APIs
depend more on naming, and the heuristic tier exists for that. Services in
C++, Ruby, Elixir and PHP are outside this audit.
