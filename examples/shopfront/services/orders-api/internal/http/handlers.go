package http

import (
	"encoding/json"
	"net/http"

	"github.com/go-chi/chi/v5"

	"shopfront/orders-api/internal/events"
	"shopfront/orders-api/internal/model"
	"shopfront/orders-api/internal/store"
)

func Routes(r chi.Router) {
	r.Get("/api/orders/{id}", GetOrder)
	r.Post("/api/orders", CreateOrder)
}

func GetOrder(w http.ResponseWriter, r *http.Request) {
	o, err := store.Find(chi.URLParam(r, "id"))
	if err != nil {
		http.Error(w, err.Error(), http.StatusNotFound)
		return
	}
	json.NewEncoder(w).Encode(o)
}

func CreateOrder(w http.ResponseWriter, r *http.Request) {
	var o model.Order
	if err := json.NewDecoder(r.Body).Decode(&o); err != nil {
		http.Error(w, err.Error(), http.StatusBadRequest)
		return
	}
	if o.TotalCents <= 0 {
		http.Error(w, "total must be positive", http.StatusUnprocessableEntity)
		return
	}
	store.Save(o)
	_ = events.PublishOrderCreated(o)
	w.WriteHeader(http.StatusCreated)
	json.NewEncoder(w).Encode(o)
}
