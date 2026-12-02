package com.shopfront.billing;

import org.springframework.kafka.annotation.KafkaListener;
import org.springframework.kafka.core.KafkaTemplate;
import org.springframework.stereotype.Service;

@Service
public class InvoiceService {
    public static final String ORDERS_CREATED = "orders.created";
    public static final String INVOICES_ISSUED = "invoices.issued";

    private final KafkaTemplate<String, Invoice> kafka;

    public InvoiceService(KafkaTemplate<String, Invoice> kafka) {
        this.kafka = kafka;
    }

    @KafkaListener(topics = ORDERS_CREATED, groupId = "billing")
    public void onOrderPlaced(OrderPlaced event) {
        Invoice invoice = issue(event);
        kafka.send(INVOICES_ISSUED, invoice);
    }

    Invoice issue(OrderPlaced event) {
        long amount = event.totalCents();
        return new Invoice("inv-" + event.id(), event.id(), amount);
    }
}
