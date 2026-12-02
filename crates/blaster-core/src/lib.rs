//! # blaster-core
//!
//! Language-agnostic Code Property Graph (CPG), incremental per-file graph
//! store and blast-radius engine. No dependencies; parsers and persistent
//! backends plug in through [`store::GraphStore`] and [`store::FileFragment`].
//!
//! ```
//! use blaster_core::{demo, store::{GraphStore, MemStore}, contract, impact};
//! use blaster_core::model::{Lang, NodeId, NodeKind};
//!
//! let mut g = MemStore::new();
//! for frag in demo::shopfront_fragments() { g.replace_file(frag); }
//! contract::link_contracts(&mut g);
//!
//! let seed = NodeId::code(NodeKind::Field, Lang::Go, "orders-api", "internal/model.Order.TotalCents");
//! let report = impact::blast_radius(&g, &[seed], &impact::ImpactPolicy::default());
//! let hit = report.hit("crate::reserve::decide").expect("Rust worker is in the blast radius");
//! assert!(hit.confidence >= 0.8);
//! ```

pub mod contract;
pub mod demo;
pub mod embed;
pub mod id;
pub mod impact;
pub mod model;
pub mod store;

pub use model::{Confidence, Edge, EdgeKind, Lang, Node, NodeId, NodeKind};
pub use store::{FileFragment, GraphStore, MemStore, ReplaceStats};
