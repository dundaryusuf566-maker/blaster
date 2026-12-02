package events

import (
	"encoding/json"

	"shopfront/orders-api/internal/model"
)

const TopicOrderCreated = "orders.created"

// Producer is satisfied by any Kafka / NATS client.
type Producer interface {
	Send(topic string, payload []byte) error
}

var producer Producer

func PublishOrderCreated(o model.Order) error {
	payload, err := json.Marshal(o)
	if err != nil {
		return err
	}
	return producer.Send(TopicOrderCreated, payload)
}
