use relate::{Database, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

fn main() {
    let db = Database::open(":memory:").unwrap();
    let mut c = db.connect().unwrap();
    let qs = [
        "CREATE VECTOR INDEX sym_emb IF NOT EXISTS FOR (n:Symbol) ON (n.emb) OPTIONS {indexConfig: {`vector.dimensions`: 4, `vector.similarity_function`: 'cosine'}}",
    ];
    for q in qs {
        println!("{q}\n -> {:?}", c.query(q).map(|r| r.rows));
    }
    let rows: Vec<Value> = [("a", [1.0, 0.0, 0.0, 0.0]), ("b", [0.9, 0.1, 0.0, 0.0]), ("c", [0.0, 0.0, 1.0, 0.0])]
        .iter()
        .map(|(n, v)| {
            let mut m = BTreeMap::new();
            m.insert("id".to_string(), Value::String((*n).into()));
            m.insert("emb".to_string(), Value::List(Arc::new(v.iter().map(|x| Value::Float(*x)).collect())));
            Value::Map(Arc::new(m))
        })
        .collect();
    let p = BTreeMap::from([("rows".to_string(), Value::List(Arc::new(rows)))]);
    println!("{:?}", c.query_with_params("UNWIND $rows AS r MERGE (n:Symbol {id: r.id}) SET n.emb = vector(r.emb, 4, FLOAT32)", p).map(|r| r.stats));
    let q = Value::List(Arc::new(vec![Value::Float(1.0), Value::Float(0.05), Value::Float(0.0), Value::Float(0.0)]));
    let r = c.query_with_params(
        "MATCH (n:Symbol) SEARCH n IN (VECTOR INDEX sym_emb FOR $q LIMIT 2) SCORE AS score RETURN n.id, score ORDER BY score DESC",
        BTreeMap::from([("q".to_string(), q.clone())]),
    );
    println!("search: {:?}", r.map(|r| r.rows));
    let r = c.query_with_params(
        "MATCH (n:Symbol) SEARCH n IN (VECTOR INDEX sym_emb FOR vector($q, 4, FLOAT32) LIMIT 2) SCORE AS score RETURN n.id, score ORDER BY score DESC",
        BTreeMap::from([("q".to_string(), q)]),
    );
    println!("search typed: {:?}", r.map(|r| r.rows));
    println!(
        "shortest: {:?}",
        c.query("CREATE (a:X {i:1})-[:R]->(b:X {i:2})-[:R]->(c:X {i:3}) WITH a MATCH p = shortestPath((s:X {i:1})-[*..5]-(t:X {i:3})) RETURN length(p)")
            .map(|r| r.rows)
    );
}
