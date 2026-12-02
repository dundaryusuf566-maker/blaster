//! Deterministic generator of a large polyglot monorepo for end-to-end
//! benchmarks, with known ground truth.
//!
//! Per *domain* `d` it writes five services that talk to each other the way
//! `examples/shopfront` does, scaled up:
//!
//! | service      | language   | role                                                     |
//! |--------------|------------|----------------------------------------------------------|
//! | `api-d{d}`   | Go         | entity structs (json tags), HTTP routes, topic publishers |
//! | `web-d{d}`   | TypeScript | interfaces, fetch clients, React components              |
//! | `ml-d{d}`    | Python     | dataclasses, topic consumers, feature functions           |
//! | `worker-d{d}`| Rust       | serde structs (one renamed field), consumers, logic       |
//! | `billing-d{d}`| Java      | Spring `@KafkaListener`s, records with `@JsonProperty`    |
//!
//! plus `filler` modules of plain call chains in every service, to reach a
//! realistic code size. Contracts (routes, topics) are namespaced per domain,
//! entity names repeat across domains, so a correct engine must never let an
//! impact leak into another domain. [`GroundTruth`] lists, per Go field, the
//! functions in other languages that read it and must be reported PRECISE.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct SynthConfig {
    pub domains: usize,
    pub entities: usize,
    pub fields: usize,
    pub filler_files: usize,
    pub filler_funcs: usize,
}

impl Default for SynthConfig {
    fn default() -> Self {
        Self { domains: 12, entities: 3, fields: 8, filler_files: 24, filler_funcs: 12 }
    }
}

const ENTITIES: &[&str] = &["Order", "Invoice", "Shipment", "Payment", "Refund", "Ticket", "Booking", "Subscription"];
const FIELDS: &[&str] =
    &["id", "customer_id", "total_cents", "currency", "status", "created_at", "region", "channel", "priority", "note", "tax_cents", "discount_cents"];

fn pascal(snake: &str) -> String {
    snake
        .split('_')
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
        })
        .collect()
}

fn camel(snake: &str) -> String {
    let p = pascal(snake);
    let mut c = p.chars();
    c.next().map(|f| f.to_ascii_lowercase().to_string() + c.as_str()).unwrap_or_default()
}

/// One expectation: changing `go_field` must report every `precise` symbol
/// with confidence >= 0.8, and `heuristic` ones below it.
#[derive(Debug, Clone)]
pub struct Expectation {
    pub domain: usize,
    pub go_service: String,
    pub go_field: String,
    pub precise: Vec<(String, String)>,
    pub heuristic: Vec<(String, String)>,
}

#[derive(Debug, Default)]
pub struct GroundTruth {
    pub expectations: Vec<Expectation>,
}

#[derive(Debug, Default)]
pub struct SynthStats {
    pub files: usize,
    pub lines: usize,
    pub services: usize,
}

pub struct Repo {
    pub files: BTreeMap<String, String>,
    pub truth: GroundTruth,
}

impl Repo {
    pub fn stats(&self, cfg: &SynthConfig) -> SynthStats {
        SynthStats {
            files: self.files.keys().filter(|f| [".go", ".ts", ".tsx", ".py", ".rs", ".java"].iter().any(|x| f.ends_with(x))).count(),
            lines: self.files.values().map(|s| s.lines().count()).sum(),
            services: cfg.domains * 5,
        }
    }

    pub fn write(&self, root: &Path) -> std::io::Result<()> {
        for (rel, content) in &self.files {
            let p = root.join(rel);
            if let Some(dir) = p.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(p, content)?;
        }
        Ok(())
    }
}

pub fn generate(cfg: &SynthConfig) -> Repo {
    let mut files = BTreeMap::new();
    let mut truth = GroundTruth::default();
    let ents: Vec<&str> = ENTITIES.iter().copied().cycle().take(cfg.entities.max(1)).collect();
    let fields: Vec<&str> = FIELDS.iter().copied().take(cfg.fields.clamp(5, FIELDS.len())).collect();
    for d in 0..cfg.domains {
        go_service(cfg, d, &ents, &fields, &mut files);
        ts_service(cfg, d, &ents, &fields, &mut files);
        py_service(cfg, d, &ents, &fields, &mut files);
        rs_service(cfg, d, &ents, &mut files);
        java_service(cfg, d, &ents, &mut files);
        for e in &ents {
            let el = e.to_ascii_lowercase();
            let go = format!("api-d{d}");
            let web = format!("web-d{d}");
            let ml = format!("ml-d{d}");
            let wk = format!("worker-d{d}");
            let bl = format!("billing-d{d}");
            let jq = |m: &str| format!("com.synth.d{d}.billing.{e}Billing.{m}{e}");
            let mk = |svc: &str, q: String| (svc.to_string(), q);
            let mut push = |field: &str, precise: Vec<(String, String)>, heuristic: Vec<(String, String)>| {
                truth.expectations.push(Expectation {
                    domain: d,
                    go_service: go.clone(),
                    go_field: format!("internal/model.{e}.{}", pascal(field)),
                    precise,
                    heuristic,
                });
            };
            push("id", vec![mk(&web, format!("src/components/{e}Summary#{e}Summary")), mk(&wk, format!("crate::on_{el}"))], vec![]);
            push(
                "customer_id",
                vec![mk(&ml, format!("pipeline.features.{el}_key")), mk(&bl, jq("charge"))],
                vec![mk(&web, format!("src/components/{e}Link#{e}Link"))],
            );
            push(
                "total_cents",
                vec![
                    mk(&go, format!("internal/http.Create{e}")),
                    mk(&web, format!("src/components/{e}Summary#{e}Summary")),
                    mk(&ml, format!("pipeline.features.{el}_value")),
                    mk(&wk, format!("crate::logic::decide_{el}")),
                    mk(&bl, jq("charge")),
                    mk(&bl, jq("on")),
                ],
                vec![],
            );
            push("currency", vec![mk(&web, format!("src/components/{e}Summary#{e}Summary")), mk(&ml, format!("pipeline.features.{el}_value"))], vec![]);
            push(
                "status",
                vec![mk(&web, format!("src/components/{e}Badge#{e}Badge")), mk(&wk, format!("crate::logic::route_{el}")), mk(&bl, jq("risk"))],
                vec![],
            );
        }
    }
    Repo { files, truth }
}

// ---------------------------------------------------------------- Go

fn go_service(cfg: &SynthConfig, d: usize, ents: &[&str], fields: &[&str], files: &mut BTreeMap<String, String>) {
    let root = format!("services/api-d{d}");
    let module = format!("bench/api-d{d}");
    files.insert(format!("{root}/go.mod"), format!("module {module}\n\ngo 1.23\n\nrequire github.com/go-chi/chi/v5 v5.1.0\n"));
    for e in ents {
        let mut s = format!("package model\n\n// {e} is part of the public wire contract of api-d{d}.\ntype {e} struct {{\n");
        for f in fields {
            let ty = if f.ends_with("_cents") { "int64" } else { "string" };
            let _ = writeln!(s, "\t{} {ty} `json:\"{f}\"`", pascal(f));
        }
        s.push_str("}\n");
        files.insert(format!("{root}/internal/model/{}.go", e.to_ascii_lowercase()), s);
    }
    files.insert(
        format!("{root}/internal/events/producer.go"),
        "package events\n\n// Producer is satisfied by any message broker client.\ntype Producer interface {\n\tSend(topic string, payload []byte) error\n}\n\nvar producer Producer\n".to_string(),
    );
    for e in ents {
        let el = e.to_ascii_lowercase();
        files.insert(
            format!("{root}/internal/events/{el}.go"),
            format!(
                "package events\n\nimport (\n\t\"encoding/json\"\n\n\t\"{module}/internal/model\"\n)\n\nconst Topic{e}Created = \"d{d}.{el}.created\"\n\nfunc Publish{e}Created(o model.{e}) error {{\n\tpayload, err := json.Marshal(o)\n\tif err != nil {{\n\t\treturn err\n\t}}\n\treturn producer.Send(Topic{e}Created, payload)\n}}\n"
            ),
        );
    }
    let mut h = format!(
        "package http\n\nimport (\n\t\"encoding/json\"\n\t\"net/http\"\n\n\t\"github.com/go-chi/chi/v5\"\n\n\t\"{module}/internal/events\"\n\t\"{module}/internal/model\"\n)\n\nfunc Routes(r chi.Router) {{\n"
    );
    for e in ents {
        let el = e.to_ascii_lowercase();
        let _ = writeln!(h, "\tr.Get(\"/api/d{d}/{el}/{{id}}\", Get{e})");
        let _ = writeln!(h, "\tr.Post(\"/api/d{d}/{el}\", Create{e})");
    }
    h.push_str("}\n");
    for e in ents {
        let _ = write!(
            h,
            "\nfunc Get{e}(w http.ResponseWriter, r *http.Request) {{\n\tvar o model.{e}\n\tjson.NewEncoder(w).Encode(o)\n}}\n\nfunc Create{e}(w http.ResponseWriter, r *http.Request) {{\n\tvar o model.{e}\n\tif err := json.NewDecoder(r.Body).Decode(&o); err != nil {{\n\t\treturn\n\t}}\n\tif o.TotalCents <= 0 {{\n\t\treturn\n\t}}\n\t_ = events.Publish{e}Created(o)\n\tjson.NewEncoder(w).Encode(o)\n}}\n"
        );
    }
    files.insert(format!("{root}/internal/http/handlers.go"), h);
    for k in 0..cfg.filler_files {
        let mut s = "package core\n\n// Filler code: realistic call chains for benchmarking.\n".to_string();
        for j in 0..cfg.filler_funcs {
            let next = if j + 1 < cfg.filler_funcs {
                format!("Core{k}F{}(x)", j + 1)
            } else if k + 1 < cfg.filler_files {
                format!("Core{}F0(x)", k + 1)
            } else {
                "x".to_string()
            };
            let _ = write!(s, "\nfunc Core{k}F{j}(x int) int {{\n\tif x < 0 {{\n\t\treturn -x\n\t}}\n\treturn {next} + 1\n}}\n");
        }
        files.insert(format!("{root}/internal/core/core{k}.go"), s);
    }
}

// ---------------------------------------------------------------- TypeScript

fn ts_field(f: &str) -> String {
    if *f == *"customer_id" {
        camel(f)
    } else {
        f.to_string()
    }
}

fn ts_service(cfg: &SynthConfig, d: usize, ents: &[&str], fields: &[&str], files: &mut BTreeMap<String, String>) {
    let root = format!("services/web-d{d}");
    files.insert(
        format!("{root}/package.json"),
        format!("{{\n  \"name\": \"web-d{d}\",\n  \"private\": true,\n  \"dependencies\": {{ \"react\": \"^19.0.0\" }}\n}}\n"),
    );
    for e in ents {
        let el = e.to_ascii_lowercase();
        let mut t = format!("export interface {e} {{\n");
        for f in fields {
            let ty = if f.ends_with("_cents") { "number" } else { "string" };
            let _ = writeln!(t, "  {}: {ty};", ts_field(f));
        }
        t.push_str("}\n");
        files.insert(format!("{root}/src/types/{el}.ts"), t);
        files.insert(
            format!("{root}/src/api/{el}.ts"),
            format!(
                "import type {{ {e} }} from \"../types/{el}\";\n\nexport async function fetch{e}(id: string): Promise<{e}> {{\n  const res = await fetch(`/api/d{d}/{el}/${{id}}`);\n  return (await res.json()) as {e};\n}}\n\nexport async function create{e}(draft: {e}): Promise<{e}> {{\n  const res = await fetch(\"/api/d{d}/{el}\", {{ method: \"POST\", body: JSON.stringify(draft) }});\n  return (await res.json()) as {e};\n}}\n"
            ),
        );
        files.insert(
            format!("{root}/src/components/{e}Summary.tsx"),
            format!(
                "import {{ useEffect, useState }} from \"react\";\nimport {{ fetch{e} }} from \"../api/{el}\";\nimport type {{ {e} }} from \"../types/{el}\";\n\nexport function {e}Summary({{ id }}: {{ id: string }}) {{\n  const [item, setItem] = useState<{e} | null>(null);\n  useEffect(() => {{\n    fetch{e}(id).then(setItem);\n  }}, [id]);\n  if (!item) return <p>Loading</p>;\n  return (\n    <section>\n      <h2>{{item.id}}</h2>\n      <p>{{item.total_cents}} {{item.currency}}</p>\n    </section>\n  );\n}}\n"
            ),
        );
        files.insert(
            format!("{root}/src/components/{e}Badge.tsx"),
            format!("import type {{ {e} }} from \"../types/{el}\";\n\nexport function {e}Badge({{ item }}: {{ item: {e} }}) {{\n  return <span>{{item.status}}</span>;\n}}\n"),
        );
        files.insert(
            format!("{root}/src/components/{e}Link.tsx"),
            format!("import type {{ {e} }} from \"../types/{el}\";\n\nexport function {e}Link({{ item }}: {{ item: {e} }}) {{\n  return <a href={{`/customers/${{item.customerId}}`}}>customer</a>;\n}}\n"),
        );
    }
    for k in 0..cfg.filler_files {
        let mut s = String::new();
        if k + 1 < cfg.filler_files {
            let _ = writeln!(s, "import {{ util{}F0 }} from \"./util{}\";\n", k + 1, k + 1);
        }
        for j in 0..cfg.filler_funcs {
            let next = if j + 1 < cfg.filler_funcs {
                format!("util{k}F{}(x)", j + 1)
            } else if k + 1 < cfg.filler_files {
                format!("util{}F0(x)", k + 1)
            } else {
                "x".to_string()
            };
            let _ = write!(s, "export function util{k}F{j}(x: number): number {{\n  if (x < 0) return -x;\n  return {next} + 1;\n}}\n\n");
        }
        files.insert(format!("{root}/src/lib/util{k}.ts"), s);
    }
}

// ---------------------------------------------------------------- Python

fn py_service(cfg: &SynthConfig, d: usize, ents: &[&str], fields: &[&str], files: &mut BTreeMap<String, String>) {
    let root = format!("services/ml-d{d}");
    files.insert(format!("{root}/pyproject.toml"), format!("[project]\nname = \"ml-d{d}\"\nversion = \"0.1.0\"\n"));
    files.insert(format!("{root}/pipeline/__init__.py"), String::new());
    let mut sch = String::from("from dataclasses import dataclass\n");
    for e in ents {
        let _ = write!(sch, "\n\n@dataclass(frozen=True)\nclass {e}Event:\n");
        for f in fields {
            let ty = if f.ends_with("_cents") { "int" } else { "str" };
            let _ = writeln!(sch, "    {f}: {ty}");
        }
    }
    files.insert(format!("{root}/pipeline/schemas.py"), sch);
    let mut feat = format!("from .schemas import {}\n", ents.iter().map(|e| format!("{e}Event")).collect::<Vec<_>>().join(", "));
    let mut cons = String::from("import json\n\n");
    let _ = writeln!(
        cons,
        "from .features import {}",
        ents.iter()
            .flat_map(|e| {
                let el = e.to_ascii_lowercase();
                [format!("{el}_key"), format!("{el}_value")]
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _ = writeln!(cons, "from .schemas import {}", ents.iter().map(|e| format!("{e}Event")).collect::<Vec<_>>().join(", "));
    for e in ents {
        let el = e.to_ascii_lowercase();
        let _ = write!(feat, "\n\ndef {el}_value(evt: {e}Event) -> float:\n    return evt.total_cents / 100 + len(evt.currency)\n\n\ndef {el}_key(evt: {e}Event) -> str:\n    return f\"cust:{{evt.customer_id}}\"\n");
        let _ = write!(cons, "\nTOPIC_{} = \"d{d}.{el}.created\"\n", el.to_ascii_uppercase());
    }
    for e in ents {
        let el = e.to_ascii_lowercase();
        let _ = write!(
            cons,
            "\n\ndef handle_{el}(raw: bytes, sink) -> None:\n    evt = {e}Event(**json.loads(raw))\n    sink.write({el}_key(evt), {el}_value(evt))\n\n\ndef run_{el}(consumer, sink) -> None:\n    consumer.subscribe([TOPIC_{}])\n    for msg in consumer:\n        handle_{el}(msg.value, sink)\n",
            el.to_ascii_uppercase()
        );
    }
    files.insert(format!("{root}/pipeline/features.py"), feat);
    files.insert(format!("{root}/pipeline/consumer.py"), cons);
    for k in 0..cfg.filler_files {
        let mut s = String::new();
        if k + 1 < cfg.filler_files {
            let _ = writeln!(s, "from .util{} import util{}_f0\n", k + 1, k + 1);
        }
        for j in 0..cfg.filler_funcs {
            let next = if j + 1 < cfg.filler_funcs {
                format!("util{k}_f{}(x)", j + 1)
            } else if k + 1 < cfg.filler_files {
                format!("util{}_f0(x)", k + 1)
            } else {
                "x".to_string()
            };
            let _ = write!(s, "\ndef util{k}_f{j}(x: int) -> int:\n    if x < 0:\n        return -x\n    return {next} + 1\n\n");
        }
        files.insert(format!("{root}/pipeline/util{k}.py"), s);
    }
}

// ---------------------------------------------------------------- Rust

fn rs_service(cfg: &SynthConfig, d: usize, ents: &[&str], files: &mut BTreeMap<String, String>) {
    let root = format!("services/worker-d{d}");
    files.insert(format!("{root}/Cargo.toml"), format!("[package]\nname = \"worker-d{d}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"));
    let mut ev = String::from("use serde::Deserialize;\n");
    let mut logic = format!("use crate::events::{{{}}};\n", ents.iter().map(|e| format!("{e}Created")).collect::<Vec<_>>().join(", "));
    for e in ents {
        let el = e.to_ascii_lowercase();
        let _ = write!(
            ev,
            "\npub const {}_CREATED: &str = \"d{d}.{el}.created\";\n\n#[derive(Debug, Deserialize)]\npub struct {e}Created {{\n    pub id: String,\n    #[serde(rename = \"total_cents\")]\n    pub amount_cents: i64,\n    pub status: String,\n}}\n",
            el.to_ascii_uppercase()
        );
        let _ = write!(logic, "\npub fn decide_{el}(evt: &{e}Created) -> bool {{\n    evt.amount_cents > 100_000\n}}\n\npub fn route_{el}(evt: &{e}Created) -> String {{\n    evt.status.clone()\n}}\n");
    }
    files.insert(format!("{root}/src/events.rs"), ev);
    files.insert(format!("{root}/src/logic.rs"), logic);
    let mut m = String::from("mod events;\nmod logic;\n");
    for k in 0..cfg.filler_files {
        let _ = writeln!(m, "mod util{k};");
    }
    let imports: Vec<String> = ents.iter().flat_map(|e| [format!("{e}Created"), format!("{}_CREATED", e.to_ascii_uppercase())]).collect();
    let _ = writeln!(m, "\nuse events::{{{}}};", imports.join(", "));
    for e in ents {
        let el = e.to_ascii_lowercase();
        let _ = write!(
            m,
            "\nfn on_{el}(payload: &[u8]) -> anyhow::Result<()> {{\n    let evt: {e}Created = serde_json::from_slice(payload)?;\n    if logic::decide_{el}(&evt) {{\n        println!(\"hold {{}}\", evt.id);\n    }}\n    Ok(())\n}}\n"
        );
    }
    m.push_str("\nfn main() -> anyhow::Result<()> {\n    let consumer = queue::Consumer::connect(\"broker\")?;\n");
    for e in ents {
        let el = e.to_ascii_lowercase();
        let _ = writeln!(m, "    consumer.subscribe({}_CREATED, on_{el})?;", el.to_ascii_uppercase());
    }
    m.push_str("    Ok(())\n}\n");
    files.insert(format!("{root}/src/main.rs"), m);
    for k in 0..cfg.filler_files {
        let mut s = String::new();
        for j in 0..cfg.filler_funcs {
            let next = if j + 1 < cfg.filler_funcs {
                format!("util{k}_f{}(x)", j + 1)
            } else if k + 1 < cfg.filler_files {
                format!("crate::util{}::util{}_f0(x)", k + 1, k + 1)
            } else {
                "x".to_string()
            };
            let _ = write!(s, "pub fn util{k}_f{j}(x: i64) -> i64 {{\n    if x < 0 {{\n        return -x;\n    }}\n    {next} + 1\n}}\n\n");
        }
        files.insert(format!("{root}/src/util{k}.rs"), s);
    }
}

// ---------------------------------------------------------------- Java

fn java_service(cfg: &SynthConfig, d: usize, ents: &[&str], files: &mut BTreeMap<String, String>) {
    let root = format!("services/billing-d{d}");
    let pkg = format!("com.synth.d{d}.billing");
    let dir = format!("{root}/src/main/java/com/synth/d{d}/billing");
    files.insert(format!("{root}/pom.xml"), format!("<project><artifactId>billing-d{d}</artifactId></project>\n"));
    for e in ents {
        let el = e.to_ascii_lowercase();
        files.insert(
            format!("{dir}/{e}Placed.java"),
            format!(
                "package {pkg};\n\nimport com.fasterxml.jackson.annotation.JsonProperty;\n\npublic record {e}Placed(\n        String id,\n        @JsonProperty(\"customer_id\") String customerId,\n        @JsonProperty(\"total_cents\") long totalCents,\n        String status) {{\n}}\n"
            ),
        );
        files.insert(
            format!("{dir}/{e}Billing.java"),
            format!(
                "package {pkg};\n\nimport org.springframework.kafka.annotation.KafkaListener;\n\npublic class {e}Billing {{\n    public static final String TOPIC = \"d{d}.{el}.created\";\n\n    @KafkaListener(topics = TOPIC)\n    public void on{e}({e}Placed evt) {{\n        if (charge{e}(evt) > 0 && risk{e}(evt).isEmpty()) {{\n            Util0.util0F0(1);\n        }}\n    }}\n\n    long charge{e}({e}Placed evt) {{\n        return evt.totalCents() + evt.customerId().length();\n    }}\n\n    String risk{e}({e}Placed evt) {{\n        return evt.status();\n    }}\n}}\n"
            ),
        );
    }
    for k in 0..cfg.filler_files {
        let mut s = format!("package {pkg};\n\npublic final class Util{k} {{\n");
        for j in 0..cfg.filler_funcs {
            let next = if j + 1 < cfg.filler_funcs {
                format!("util{k}F{}(x)", j + 1)
            } else if k + 1 < cfg.filler_files {
                format!("Util{}.util{}F0(x)", k + 1, k + 1)
            } else {
                "x".to_string()
            };
            let _ = write!(
                s,
                "    static int util{k}F{j}(int x) {{\n        if (x < 0) {{\n            return -x;\n        }}\n        return {next} + 1;\n    }}\n\n"
            );
        }
        s.push_str("}\n");
        files.insert(format!("{dir}/Util{k}.java"), s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(pascal("total_cents"), "TotalCents");
        assert_eq!(camel("customer_id"), "customerId");
    }

    #[test]
    fn deterministic_and_sized() {
        let cfg = SynthConfig { domains: 2, entities: 2, fields: 6, filler_files: 3, filler_funcs: 4 };
        let a = generate(&cfg);
        let b = generate(&cfg);
        assert_eq!(a.files, b.files);
        assert_eq!(a.truth.expectations.len(), 2 * 2 * 5);
        assert!(a.files.contains_key("services/worker-d1/src/events.rs"));
        assert!(a.files.contains_key("services/billing-d1/src/main/java/com/synth/d1/billing/OrderBilling.java"));
    }
}
