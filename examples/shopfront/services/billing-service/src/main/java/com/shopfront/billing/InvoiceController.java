package com.shopfront.billing;

import org.springframework.web.bind.annotation.GetMapping;
import org.springframework.web.bind.annotation.PathVariable;
import org.springframework.web.bind.annotation.RequestMapping;
import org.springframework.web.bind.annotation.RestController;
import org.springframework.web.client.RestClient;

@RestController
@RequestMapping("/api/invoices")
public class InvoiceController {
    private final RestClient orders;
    private final InvoiceService invoices;

    public InvoiceController(RestClient orders, InvoiceService invoices) {
        this.orders = orders;
        this.invoices = invoices;
    }

    @GetMapping("/{orderId}")
    public Invoice forOrder(@PathVariable String orderId) {
        OrderPlaced order = orders.get().uri("/api/orders/{id}", orderId).retrieve().body(OrderPlaced.class);
        return invoices.issue(order);
    }
}
