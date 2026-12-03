//! C# and Kotlin services in a polyglot system: a C# gRPC server and
//! ASP.NET controller, a Kotlin Spring service with a gRPC stub and a
//! RestTemplate client, and a Kafka topic published from Go and consumed in C#
//! and Kotlin, whose name comes from an environment variable with a default.

use blaster_core::contract::link_contracts;
use blaster_core::impact::{blast_radius, ImpactPolicy, PRECISE};
use blaster_core::model::{Confidence, EdgeKind, NodeId};
use blaster_core::store::{GraphStore, MemStore};
use blaster_extract::Indexer;
use std::collections::BTreeSet;

const FILES: &[(&str, &str)] = &[
    (
        "pb/shop.proto",
        r#"syntax = "proto3";
package shop;
service CartService {
  rpc GetCart(GetCartRequest) returns (Cart) {}
}
message GetCartRequest { string user_id = 1; }
message Cart { string user_id = 1; repeated CartItem items = 2; }
message CartItem { string product_id = 1; int32 quantity = 2; }
message OrderResult { string order_id = 1; }
"#,
    ),
    // ---- C# cart: gRPC server, interface with one implementation, controller, Kafka consumer
    ("cart/src/cart.csproj", "<Project Sdk=\"Microsoft.NET.Sdk.Web\"/>\n"),
    (
        "cart/src/services/CartService.cs",
        r#"using System.Threading.Tasks;
using Grpc.Core;
using Shop;
using cart.cartstore;

namespace cart.services;

public class CartService : Shop.CartService.CartServiceBase
{
    private readonly ICartStore _store;

    public CartService(ICartStore store)
    {
        _store = store;
    }

    public override async Task<Cart> GetCart(GetCartRequest request, ServerCallContext context)
    {
        return await _store.GetCartAsync(request.UserId);
    }
}
"#,
    ),
    (
        "cart/src/cartstore/ICartStore.cs",
        r#"using System.Threading.Tasks;
using Shop;

namespace cart.cartstore;

public interface ICartStore
{
    Task<Cart> GetCartAsync(string userId);
}
"#,
    ),
    (
        "cart/src/cartstore/ValkeyCartStore.cs",
        r#"using System.Threading.Tasks;
using Shop;

namespace cart.cartstore;

public class ValkeyCartStore : ICartStore
{
    public async Task<Cart> GetCartAsync(string userId)
    {
        return new Cart();
    }
}
"#,
    ),
    (
        "cart/src/Controllers/InvoicesController.cs",
        r#"using System.Text.Json.Serialization;
using Microsoft.AspNetCore.Mvc;

namespace cart.Controllers;

public class Invoice
{
    [JsonPropertyName("invoice_id")]
    public string InvoiceId { get; set; }

    [JsonPropertyName("amount_cents")]
    public long AmountCents { get; set; }

    [JsonIgnore]
    public string Internal { get; set; }
}

[ApiController]
[Route("api/[controller]")]
public class InvoicesController : ControllerBase
{
    [HttpGet("{id}")]
    public Invoice Get(string id)
    {
        return new Invoice();
    }
}
"#,
    ),
    ("accounting/Accounting.csproj", "<Project Sdk=\"Microsoft.NET.Sdk\"/>\n"),
    (
        "accounting/Consumer.cs",
        r#"using System;
using Confluent.Kafka;
using Shop;

namespace Accounting;

internal class Consumer
{
    private static readonly string TopicName = Environment.GetEnvironmentVariable("KAFKA_TOPIC") ?? "orders";
    private IConsumer<string, byte[]> _consumer;

    public void Run()
    {
        _consumer.Subscribe(TopicName);
        var result = _consumer.Consume();
        var order = OrderResult.Parser.ParseFrom(result.Message.Value);
        Console.WriteLine(order.OrderId);
    }
}
"#,
    ),
    // ---- Kotlin: Spring client of the C# controller, gRPC stub, Kafka consumer
    ("fraud/build.gradle.kts", "plugins { kotlin(\"jvm\") }\n"),
    (
        "fraud/src/main/kotlin/fraud/Invoice.kt",
        r#"package fraud

import com.fasterxml.jackson.annotation.JsonProperty

data class Invoice(
    @JsonProperty("invoice_id") val invoiceId: String,
    @JsonProperty("amount_cents") val amountCents: Long,
)
"#,
    ),
    (
        "fraud/src/main/kotlin/fraud/Checks.kt",
        r#"package fraud

import org.springframework.web.client.RestTemplate
import shop.CartServiceGrpc.CartServiceBlockingStub

interface Rule {
    fun score(invoice: Invoice): Long
}

class AmountRule : Rule {
    override fun score(invoice: Invoice): Long = invoice.amountCents / 100
}

class Checks(private val rule: Rule, private val cart: CartServiceBlockingStub) {
    private val rest = RestTemplate()

    fun check(id: String): Long {
        val invoice = rest.getForObject("http://cart/api/invoices/$id", Invoice::class.java)
        val c = cart.getCart(null)
        return rule.score(invoice)
    }
}
"#,
    ),
    (
        "fraud/src/main/kotlin/fraud/main.kt",
        r#"package fraud

import shop.Demo.OrderResult

val topic: String = System.getenv("KAFKA_TOPIC") ?: "orders"

fun main() {
    val consumer = KafkaConsumer(props).apply { subscribe(listOf(topic)) }
    val order = OrderResult.parseFrom(consumer.poll().value())
    println(order.orderId)
}
"#,
    ),
    // ---- Go producer: topic from a getter with a default
    ("checkout/go.mod", "module example.com/checkout\n"),
    (
        "checkout/kafka/producer.go",
        r#"package kafka

import "os"

var Topic = getTopic()

func getTopic() string {
	if t := os.Getenv("KAFKA_TOPIC"); t != "" {
		return t
	}
	return "orders"
}
"#,
    ),
    (
        "checkout/main.go",
        r#"package main

import (
	"github.com/IBM/sarama"

	"example.com/checkout/kafka"
)

func publish(producer sarama.AsyncProducer, message []byte) {
	msg := sarama.ProducerMessage{
		Topic: kafka.Topic,
		Value: sarama.ByteEncoder(message),
	}
	producer.Input() <- &msg
}
"#,
    ),
];

fn store() -> MemStore {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!("blaster-cskt-{}-{n}", std::process::id()));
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
    link_contracts(&mut s);
    let _ = std::fs::remove_dir_all(&root);
    s
}

fn label(s: &MemStore, id: NodeId) -> String {
    s.node(id).map(|n| format!("{}:{}", n.service, n.qualified_name)).unwrap_or_default()
}

fn edges(s: &MemStore, kind: EdgeKind) -> BTreeSet<(String, String)> {
    s.all_edges().into_iter().filter(|e| e.kind == kind).map(|e| (label(s, e.src), label(s, e.dst))).collect()
}

fn id(s: &MemStore, svc: &str, qn: &str) -> NodeId {
    s.all_nodes().into_iter().find(|n| n.service == svc && n.qualified_name == qn).unwrap_or_else(|| panic!("no node {svc}:{qn}")).id
}

fn has(set: &BTreeSet<(String, String)>, a: &str, b: &str) -> bool {
    set.contains(&(a.to_string(), b.to_string()))
}

#[test]
fn services_and_languages_are_discovered() {
    let s = store();
    let svcs: BTreeSet<(String, String)> =
        s.all_nodes().into_iter().filter(|n| n.file.is_some()).map(|n| (n.service.clone(), n.lang.as_str().to_string())).collect();
    for (svc, lang) in [("cart", "csharp"), ("accounting", "csharp"), ("fraud", "kotlin")] {
        assert!(svcs.contains(&(svc.to_string(), lang.to_string())), "{svc} ({lang}): {svcs:?}");
    }
}

#[test]
fn csharp_serves_grpc_and_http_and_kotlin_calls_them() {
    let s = store();
    let exposes = edges(&s, EdgeKind::Exposes);
    let requests = edges(&s, EdgeKind::Requests);
    assert!(has(&exposes, "cart:cart.services.CartService.GetCart", ":GRPC /shop.CartService/GetCart"), "{exposes:#?}");
    assert!(has(&exposes, "cart:cart.Controllers.InvoicesController.Get", ":GET /api/invoices/{}"), "{exposes:#?}");
    assert!(has(&requests, "fraud:fraud.Checks.check", ":GRPC /shop.CartService/GetCart"), "{requests:#?}");
    assert!(has(&requests, "fraud:fraud.Checks.check", ":GET /api/invoices/{}"), "{requests:#?}");
}

#[test]
fn json_fields_bridge_csharp_and_kotlin() {
    let s = store();
    let bridges = edges(&s, EdgeKind::MapsTo);
    let pair = |a: &str, b: &str| bridges.contains(&(a.to_string(), b.to_string())) || bridges.contains(&(b.to_string(), a.to_string()));
    assert!(pair("cart:cart.Controllers.Invoice.AmountCents", "fraud:fraud.Invoice.amountCents"), "{bridges:#?}");
    assert!(!bridges.iter().any(|(a, b)| a.ends_with(".Internal") || b.ends_with(".Internal")), "[JsonIgnore]: {bridges:#?}");
    // A change to the C# field reaches the Kotlin rule through the bridge and the interface.
    let field = id(&s, "cart", "cart.Controllers.Invoice.AmountCents");
    let hits = blast_radius(&s, &[field], &ImpactPolicy::default()).hits;
    let check = id(&s, "fraud", "fraud.Checks.check");
    assert!(hits.iter().any(|h| h.node.id == check && h.confidence >= PRECISE), "{hits:#?}");
}

#[test]
fn kafka_topic_with_an_env_default_links_go_csharp_and_kotlin() {
    let s = store();
    let publishes = edges(&s, EdgeKind::Publishes);
    let subscribes = edges(&s, EdgeKind::Subscribes);
    assert!(has(&publishes, "checkout:publish", ":orders"), "{publishes:#?}");
    assert!(has(&subscribes, "accounting:Accounting.Consumer.Run", ":orders"), "{subscribes:#?}");
    assert!(has(&subscribes, "fraud:fraud.main", ":orders"), "{subscribes:#?}");
    // payload: the proto message decoded by the consumers
    let payload = edges(&s, EdgeKind::Payload);
    assert!(has(&payload, ":orders", "proto:shop.OrderResult"), "{payload:#?}");
    let refs = edges(&s, EdgeKind::References);
    assert!(has(&refs, "accounting:Accounting.Consumer.Run", "proto:shop.OrderResult.order_id"), "{refs:#?}");
    assert!(has(&refs, "fraud:fraud.main", "proto:shop.OrderResult.order_id"), "{refs:#?}");
}

#[test]
fn interfaces_dispatch_in_csharp_and_kotlin() {
    let s = store();
    let calls = |a: NodeId, b: NodeId| s.outgoing(a).into_iter().find(|e| e.kind == EdgeKind::Calls && e.dst == b).map(|e| e.confidence);
    let iface = id(&s, "cart", "cart.cartstore.ICartStore.GetCartAsync");
    let imp = id(&s, "cart", "cart.cartstore.ValkeyCartStore.GetCartAsync");
    assert_eq!(calls(iface, imp), Some(Confidence::Exact));
    let server = id(&s, "cart", "cart.services.CartService.GetCart");
    assert!(calls(server, iface).is_some(), "_store.GetCartAsync through the field type");
    let rule = id(&s, "fraud", "fraud.Rule.score");
    let amount = id(&s, "fraud", "fraud.AmountRule.score");
    assert_eq!(calls(rule, amount), Some(Confidence::Exact));
}

#[test]
fn mutated_csharp_and_kotlin_never_crash_the_pipeline() {
    let root = std::env::temp_dir().join(format!("blaster-cskt-fuzz-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (p, src) in FILES {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, src).unwrap();
    }
    let mut ix = Indexer::scan(&root).unwrap();
    let mut state: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n.max(1) as u64) as usize
    };
    const JUNK: &[&str] = &["{", "}", "(", "\"", "$\"{", "@", "::", "?:", "=>", "\n", "class ", "fun ", "[Http", "val "];
    let mut cases = 0;
    for (file, src) in FILES.iter().filter(|(f, _)| f.ends_with(".cs") || f.ends_with(".kt")) {
        let original: Vec<char> = src.chars().collect();
        for _ in 0..200 {
            let mut chars = original.clone();
            for _ in 0..1 + next(4) {
                match next(3) {
                    0 if !chars.is_empty() => {
                        let a = next(chars.len());
                        let b = (a + 1 + next(30)).min(chars.len());
                        chars.drain(a..b);
                    }
                    1 => {
                        let at = next(chars.len() + 1);
                        chars.splice(at..at, JUNK[next(JUNK.len())].chars());
                    }
                    _ if !chars.is_empty() => chars.truncate(next(chars.len())),
                    _ => {}
                }
            }
            let _ = ix.update(file, Some(chars.into_iter().collect()));
            cases += 1;
        }
        let _ = ix.update(file, Some(src.to_string()));
    }
    let _ = std::fs::remove_dir_all(&root);
    assert!(cases >= 1600);
}
