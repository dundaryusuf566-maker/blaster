//! Probe: time `Database::open` of a store, optionally run one statement and
//! checkpoint first. `cargo run --release -p blaster-relate --example open_probe -- <path> [cypher]`
use std::time::Instant;
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = &args[1];
    let t = Instant::now();
    let db = relate::Database::open(path).unwrap();
    eprintln!("open {:?}", t.elapsed());
    if let Some(q) = args.get(2) {
        let t = Instant::now();
        let mut c = db.connect().unwrap();
        let r = c.query(q).unwrap();
        eprintln!("{r:?}");
        db.checkpoint().unwrap();
        eprintln!("ran + checkpoint {:?}", t.elapsed());
    }
}
