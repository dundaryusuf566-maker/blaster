package com.shopfront.billing;

import com.fasterxml.jackson.annotation.JsonProperty;

public class Invoice {
    @JsonProperty("invoice_id")
    private String invoiceId;
    @JsonProperty("order_id")
    private String orderId;
    @JsonProperty("amount_cents")
    private long amountCents;

    public Invoice(String invoiceId, String orderId, long amountCents) {
        this.invoiceId = invoiceId;
        this.orderId = orderId;
        this.amountCents = amountCents;
    }

    public String getInvoiceId() {
        return invoiceId;
    }

    public long getAmountCents() {
        return amountCents;
    }
}
