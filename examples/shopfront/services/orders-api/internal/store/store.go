package store

import (
	"errors"
	"sync"

	"shopfront/orders-api/internal/model"
)

var ErrNotFound = errors.New("order not found")

var (
	mu     sync.RWMutex
	orders = map[string]model.Order{}
)

func Find(id string) (model.Order, error) {
	mu.RLock()
	defer mu.RUnlock()
	o, ok := orders[id]
	if !ok {
		return model.Order{}, ErrNotFound
	}
	return o, nil
}

func Save(o model.Order) {
	mu.Lock()
	defer mu.Unlock()
	orders[o.ID] = o
}
