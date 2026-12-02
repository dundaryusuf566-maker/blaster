//! Deterministic, model-free symbol embeddings for fuzzy symbol lookup.
//!
//! Agents rarely know the exact qualified name (`internal/model.Order.TotalCents`);
//! they ask for "order total" or `totalCents`. We embed every symbol from its
//! identifier tokens (camelCase / snake_case / path segments split, lower-cased)
//! and their character trigrams, hashed into a fixed-size vector (feature
//! hashing). This is lexical, not semantic: it is honest about what it can
//! find, needs no model download, is identical on every machine, and lets the
//! storage backend use a real vector index (Relate `CREATE VECTOR INDEX`).

use crate::id::fnv1a;
use crate::model::Node;

pub const DIM: usize = 128;

/// Split identifiers into lower-case word tokens:
/// `fetchOrder` -> fetch, order; `total_cents` -> total, cents; `src/api#X` -> src, api, x.
pub fn tokens(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in s.split(|c: char| !c.is_alphanumeric()) {
        let chars: Vec<char> = part.chars().collect();
        let mut cur = String::new();
        for (i, &c) in chars.iter().enumerate() {
            let boundary =
                i > 0 && c.is_uppercase() && (chars[i - 1].is_lowercase() || chars.get(i + 1).is_some_and(|n| n.is_lowercase()) && chars[i - 1].is_uppercase());
            if boundary && !cur.is_empty() {
                out.push(cur.to_lowercase());
                cur.clear();
            }
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push(cur.to_lowercase());
        }
    }
    out
}

fn add(v: &mut [f32], feature: &str, w: f32) {
    let h = fnv1a(&[feature]);
    let idx = (h % DIM as u64) as usize;
    let sign = if (h >> 63) & 1 == 1 { -1.0 } else { 1.0 };
    v[idx] += sign * w;
}

/// Embed free text (a query or a symbol description). L2-normalised.
pub fn embed(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; DIM];
    for t in tokens(text) {
        add(&mut v, &format!("w:{t}"), 2.0);
        let padded: Vec<char> = format!("^{t}$").chars().collect();
        for g in padded.windows(3) {
            add(&mut v, &format!("g:{}", g.iter().collect::<String>()), 1.0);
        }
    }
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
    v
}

/// Text that represents a symbol: its short name twice (dominant), the
/// qualified name and its wire name.
pub fn symbol_text(n: &Node) -> String {
    let wire = n.props.get("wire").map(String::as_str).unwrap_or("");
    format!("{} {} {} {}", n.name, n.name, n.qualified_name, wire)
}

pub fn embed_node(n: &Node) -> Vec<f32> {
    embed(&symbol_text(n))
}

/// Cosine similarity mapped to [0, 1] – the same scale Relate's vector index uses.
pub fn similarity(a: &[f32], b: &[f32]) -> f64 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    ((1.0 + dot as f64) / 2.0).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_handles_conventions() {
        assert_eq!(tokens("fetchOrder"), ["fetch", "order"]);
        assert_eq!(tokens("total_cents"), ["total", "cents"]);
        assert_eq!(tokens("HTTPServer"), ["http", "server"]);
        assert_eq!(tokens("internal/model.Order.TotalCents"), ["internal", "model", "order", "total", "cents"]);
    }

    #[test]
    fn conventions_embed_close_together() {
        let a = embed("totalCents");
        assert!(similarity(&a, &embed("total_cents")) > 0.99);
        assert!(similarity(&a, &embed("TotalCents")) > 0.99);
        assert!(similarity(&a, &embed("customer_id")) < similarity(&a, &embed("order total")));
    }

    #[test]
    fn deterministic_and_normalised() {
        let v = embed("OrderSummary");
        assert_eq!(v, embed("OrderSummary"));
        assert!((v.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() < 1e-5);
        assert!(embed("").iter().all(|x| *x == 0.0));
    }
}
