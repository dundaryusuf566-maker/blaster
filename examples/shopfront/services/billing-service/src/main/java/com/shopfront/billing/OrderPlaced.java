package com.shopfront.billing;

import com.fasterxml.jackson.annotation.JsonProperty;

/** Billing's view of the `orders.created` payload (produced by orders-api, Go). */
public record OrderPlaced(
        String id,
        @JsonProperty("customer_id") String customerId,
        @JsonProperty("total_cents") long totalCents,
        String currency) {
}
