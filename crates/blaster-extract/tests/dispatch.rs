//! Calls through interfaces and dependency injection reach the
//! implementation: Spring beans injected by interface, abstract classes with
//! several implementations, and Go's structural interfaces held in struct
//! fields.

use blaster_core::impact::{blast_radius, ImpactPolicy, PRECISE};
use blaster_core::model::{Confidence, EdgeKind, NodeId};
use blaster_core::store::{GraphStore, MemStore};
use blaster_extract::Indexer;

const FILES: &[(&str, &str)] = &[
    ("orders/pom.xml", "<project/>\n"),
    (
        "orders/src/main/java/shop/orders/OrderService.java",
        r#"package shop.orders;

public interface OrderService {
  Receipt place(Order order);
}
"#,
    ),
    (
        "orders/src/main/java/shop/orders/OrderServiceImpl.java",
        r#"package shop.orders;

import org.springframework.stereotype.Service;

@Service
public class OrderServiceImpl implements OrderService {
  private final Pricing pricing;

  public OrderServiceImpl(Pricing pricing) {
    this.pricing = pricing;
  }

  @Override
  public Receipt place(Order order) {
    return new Receipt(pricing.total(order));
  }
}
"#,
    ),
    (
        "orders/src/main/java/shop/orders/Pricing.java",
        r#"package shop.orders;

public abstract class Pricing {
  public abstract long total(Order order);
}
"#,
    ),
    (
        "orders/src/main/java/shop/orders/RetailPricing.java",
        r#"package shop.orders;

public class RetailPricing extends Pricing {
  @Override
  public long total(Order order) {
    return order.cents;
  }
}
"#,
    ),
    (
        "orders/src/main/java/shop/orders/WholesalePricing.java",
        r#"package shop.orders;

public class WholesalePricing extends Pricing {
  @Override
  public long total(Order order) {
    return order.cents / 2;
  }
}
"#,
    ),
    (
        "orders/src/main/java/shop/orders/Order.java",
        r#"package shop.orders;

public class Order {
  public long cents;
}
"#,
    ),
    (
        "orders/src/main/java/shop/orders/Receipt.java",
        r#"package shop.orders;

public record Receipt(long total) {}
"#,
    ),
    (
        "orders/src/main/java/shop/orders/OrderController.java",
        r#"package shop.orders;

import org.springframework.beans.factory.annotation.Autowired;
import org.springframework.web.bind.annotation.*;

@RestController
public class OrderController {
  @Autowired
  private OrderService orders;

  @PostMapping("/orders")
  public Receipt create(@RequestBody Order order) {
    return orders.place(order);
  }
}
"#,
    ),
    // ---- Go: an interface held in a struct field, one implementation
    ("inventory/go.mod", "module example.com/inventory\n"),
    (
        "inventory/store/store.go",
        r#"package store

type Item struct {
	ID    string
	Stock int
}

type Store interface {
	Get(id string) (*Item, error)
}

type pgStore struct{}

func (p *pgStore) Get(id string) (*Item, error) {
	return &Item{ID: id}, nil
}

func New() Store {
	return &pgStore{}
}
"#,
    ),
    (
        "inventory/api/handler.go",
        r#"package api

import "example.com/inventory/store"

type Handler struct {
	store store.Store
}

func (h *Handler) Stock(id string) int {
	it, _ := h.store.Get(id)
	return it.Stock
}
"#,
    ),
];

fn store() -> MemStore {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!("blaster-dispatch-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (p, src) in FILES {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, src).unwrap();
    }
    let ix = Indexer::scan(&root).unwrap();
    let mut s = MemStore::new();
    for f in ix.extract_all() {
        s.replace_file(f);
    }
    let _ = std::fs::remove_dir_all(&root);
    s
}

fn id(s: &MemStore, svc: &str, qn: &str) -> NodeId {
    s.all_nodes().into_iter().find(|n| n.service == svc && n.qualified_name == qn).unwrap_or_else(|| panic!("no node {svc}:{qn}")).id
}

fn dispatch_edge(s: &MemStore, from: NodeId, to: NodeId) -> Option<Confidence> {
    s.outgoing(from).into_iter().find(|e| e.kind == EdgeKind::Calls && e.dst == to).map(|e| e.confidence)
}

#[test]
fn interface_calls_reach_the_only_implementation_with_certainty() {
    let s = store();
    let iface = id(&s, "orders", "shop.orders.OrderService.place");
    let imp = id(&s, "orders", "shop.orders.OrderServiceImpl.place");
    assert_eq!(dispatch_edge(&s, iface, imp), Some(Confidence::Exact));
    // the controller calls the interface (the injected field's type)
    let ctrl = id(&s, "orders", "shop.orders.OrderController.create");
    assert!(dispatch_edge(&s, ctrl, iface).is_some(), "controller -> OrderService.place");

    // Changing the implementation reaches the controller, PRECISE.
    let hits = blast_radius(&s, &[imp], &ImpactPolicy::default()).hits;
    let h = hits.iter().find(|h| h.node.id == ctrl).expect("controller impacted");
    assert!(h.confidence >= PRECISE, "{}", h.confidence);
}

#[test]
fn several_implementations_are_a_guess_not_a_certainty() {
    let s = store();
    let base = id(&s, "orders", "shop.orders.Pricing.total");
    for c in ["RetailPricing", "WholesalePricing"] {
        let imp = id(&s, "orders", &format!("shop.orders.{c}.total"));
        assert_eq!(dispatch_edge(&s, base, imp), Some(Confidence::Heuristic), "{c}");
    }
    // OrderServiceImpl.place calls pricing.total -> Pricing.total; a change to one
    // pricing strategy reaches it, but not as PRECISE.
    let retail = id(&s, "orders", "shop.orders.RetailPricing.total");
    let place = id(&s, "orders", "shop.orders.OrderServiceImpl.place");
    let hits = blast_radius(&s, &[retail], &ImpactPolicy::default()).hits;
    let h = hits.iter().find(|h| h.node.id == place).expect("place impacted");
    assert!(h.confidence < PRECISE, "{}", h.confidence);
}

#[test]
fn go_structural_interfaces_in_struct_fields_dispatch() {
    let s = store();
    let iface = id(&s, "inventory", "store.Store.Get");
    let imp = id(&s, "inventory", "store.pgStore.Get");
    assert_eq!(dispatch_edge(&s, iface, imp), Some(Confidence::Exact));
    let handler = id(&s, "inventory", "api.Handler.Stock");
    assert!(dispatch_edge(&s, handler, iface).is_some(), "h.store.Get resolves through the field type");
    let hits = blast_radius(&s, &[imp], &ImpactPolicy::default()).hits;
    assert!(hits.iter().any(|h| h.node.id == handler && h.confidence >= PRECISE), "{hits:#?}");
}
