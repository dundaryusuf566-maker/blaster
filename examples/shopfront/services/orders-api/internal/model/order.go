package model

// Order is the canonical order record. Its JSON shape is the public wire
// contract for GET /api/orders/{id} and for the `orders.created` topic.
type Order struct {
	ID         string `json:"id"`
	CustomerID string `json:"customer_id"`
	TotalCents int64  `json:"total_cents"`
	Currency   string `json:"currency"`
	Status     string `json:"status"`
}
