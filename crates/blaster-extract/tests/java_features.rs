//! Java patterns beyond the shopfront demo: Feign, RestTemplate with
//! concatenated URLs, JAX-RS, `@RequestMapping(method = …)`, `@RequestBody`,
//! `@JsonNaming`, constants from other classes and static imports, Rabbit.

use blaster_core::model::{EdgeKind, NodeKind};
use blaster_core::store::FileFragment;
use blaster_extract::Indexer;
use std::collections::BTreeSet;

const FILES: &[(&str, &str)] = &[
    ("svc/pom.xml", "<project/>"),
    (
        "svc/src/main/java/com/acme/Topics.java",
        r#"package com.acme;
public final class Topics {
    public static final String PAYMENTS = "payments.settled";
    public static final String BASE = "/api/v2";
}
"#,
    ),
    (
        "svc/src/main/java/com/acme/dto/Payment.java",
        r#"package com.acme.dto;

import com.fasterxml.jackson.databind.annotation.JsonNaming;
import com.fasterxml.jackson.databind.PropertyNamingStrategies;

@JsonNaming(PropertyNamingStrategies.SnakeCaseStrategy.class)
public class Payment {
    private String paymentId;
    private long amountCents;
    public long getAmountCents() { return amountCents; }
}
"#,
    ),
    (
        "svc/src/main/java/com/acme/PaymentsApi.java",
        r#"package com.acme;

import com.acme.dto.Payment;
import java.util.List;
import org.springframework.http.ResponseEntity;
import org.springframework.web.bind.annotation.*;

@RestController
@RequestMapping(Topics.BASE + "/payments")
public class PaymentsApi {
    @RequestMapping(value = "/{id}", method = RequestMethod.GET)
    public ResponseEntity<Payment> one(@PathVariable String id) { return null; }

    @PostMapping
    public List<Payment> create(@RequestBody Payment p) { return List.of(p); }
}
"#,
    ),
    (
        "svc/src/main/java/com/acme/LedgerClient.java",
        r#"package com.acme;

import com.acme.dto.Payment;
import org.springframework.cloud.openfeign.FeignClient;
import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;

@FeignClient(name = "ledger")
public interface LedgerClient {
    @GetMapping("/ledger/entries/{id}")
    Payment entry(@PathVariable("id") String id);
}
"#,
    ),
    (
        "svc/src/main/java/com/acme/Settlement.java",
        r#"package com.acme;

import static com.acme.Topics.PAYMENTS;

import com.acme.dto.Payment;
import org.springframework.amqp.rabbit.annotation.RabbitListener;
import org.springframework.web.client.RestTemplate;

public class Settlement {
    private final RestTemplate http;
    private final String baseUrl;

    Settlement(RestTemplate http, String baseUrl) { this.http = http; this.baseUrl = baseUrl; }

    @RabbitListener(queues = PAYMENTS)
    public void settle(Payment p) {
        long cents = p.getAmountCents();
        Payment fresh = http.getForObject(baseUrl + "/api/v2/payments/" + p.hashCode(), Payment.class);
    }
}
"#,
    ),
    (
        "svc/src/main/java/com/acme/Health.java",
        r#"package com.acme;

import javax.ws.rs.GET;
import javax.ws.rs.Path;

@Path("/health")
public class Health {
    @GET
    @Path("/live")
    public String live() { return "ok"; }
}
"#,
    ),
];

fn graph() -> Vec<FileFragment> {
    let root = std::env::temp_dir().join(format!("blaster-java-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for (p, src) in FILES {
        let path = root.join(p);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, src).unwrap();
    }
    let ix = Indexer::scan(&root).unwrap();
    let frags = ix.extract_all();
    let _ = std::fs::remove_dir_all(&root);
    frags
}

fn label(frags: &[FileFragment], id: blaster_core::model::NodeId) -> String {
    frags.iter().flat_map(|f| f.nodes.iter()).find(|n| n.id == id).map(|n| n.qualified_name.clone()).unwrap_or_else(|| format!("{id:?}"))
}

fn edges(frags: &[FileFragment], kind: EdgeKind) -> BTreeSet<(String, String)> {
    frags.iter().flat_map(|f| f.edges.iter()).filter(|e| e.kind == kind).map(|e| (label(frags, e.src), label(frags, e.dst))).collect()
}

fn has(set: &BTreeSet<(String, String)>, a: &str, b: &str) -> bool {
    set.contains(&(a.to_string(), b.to_string()))
}

#[test]
fn spring_feign_rest_template_jaxrs_rabbit_and_naming() {
    let g = graph();
    let nodes: Vec<_> = g.iter().flat_map(|f| f.nodes.iter()).collect();

    // @JsonNaming(SnakeCase) gives wire names without per-field annotations.
    let wire = |q: &str| nodes.iter().find(|n| n.qualified_name == q).and_then(|n| n.props.get("wire").cloned());
    assert_eq!(wire("com.acme.dto.Payment.amountCents").as_deref(), Some("amount_cents"));
    assert_eq!(wire("com.acme.dto.Payment.paymentId").as_deref(), Some("payment_id"));
    // Constants are not fields of the wire shape.
    assert!(!nodes.iter().any(|n| n.kind == NodeKind::Field && n.qualified_name.ends_with("PAYMENTS")));

    let exposes = edges(&g, EdgeKind::Exposes);
    let requests = edges(&g, EdgeKind::Requests);
    let subscribes = edges(&g, EdgeKind::Subscribes);
    let payload = edges(&g, EdgeKind::Payload);
    let refs = edges(&g, EdgeKind::References);

    // Class-level path built from a constant of another class + a literal.
    assert!(has(&exposes, "com.acme.PaymentsApi.one", "GET /api/v2/payments/{}"), "{exposes:?}");
    assert!(has(&exposes, "com.acme.PaymentsApi.create", "POST /api/v2/payments"), "{exposes:?}");
    assert!(has(&payload, "GET /api/v2/payments/{}", "com.acme.dto.Payment"), "ResponseEntity<Payment> unwrapped: {payload:?}");
    assert!(has(&payload, "POST /api/v2/payments", "com.acme.dto.Payment"), "@RequestBody / List<Payment>");
    // JAX-RS.
    assert!(has(&exposes, "com.acme.Health.live", "GET /health/live"), "{exposes:?}");
    // Feign interfaces are clients, not servers.
    assert!(has(&requests, "com.acme.LedgerClient.entry", "GET /ledger/entries/{}"), "{requests:?}");
    assert!(!exposes.iter().any(|(a, _)| a.starts_with("com.acme.LedgerClient")));
    assert!(has(&payload, "GET /ledger/entries/{}", "com.acme.dto.Payment"));
    // RestTemplate with a base-URL variable and a concatenated id.
    assert!(has(&requests, "com.acme.Settlement.settle", "GET /api/v2/payments/{}"), "{requests:?}");
    // Rabbit queue from a static import.
    assert!(has(&subscribes, "com.acme.Settlement.settle", "payments.settled"), "{subscribes:?}");
    assert!(has(&payload, "payments.settled", "com.acme.dto.Payment"));
    // A declared getter is a call (and the getter reads the field).
    assert!(has(&edges(&g, EdgeKind::Calls), "com.acme.Settlement.settle", "com.acme.dto.Payment.getAmountCents"));
    assert!(has(&refs, "com.acme.dto.Payment.getAmountCents", "com.acme.dto.Payment.amountCents"), "{refs:?}");
    // Constructor assigns its fields through `this.`.
    assert!(has(&refs, "com.acme.Settlement.Settlement", "com.acme.Settlement.baseUrl"), "{refs:?}");
}
