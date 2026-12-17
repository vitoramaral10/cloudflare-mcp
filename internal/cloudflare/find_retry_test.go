package cloudflare

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"
	"time"
)

// embedServer answers the first `fail` requests with `status`, then embeds.
func embedServer(t *testing.T, fail int32, status int) (*httptest.Server, *atomic.Int32) {
	t.Helper()
	var calls atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if calls.Add(1) <= fail {
			w.WriteHeader(status)
			return
		}
		var req struct{ Input []string }
		_ = json.NewDecoder(r.Body).Decode(&req)
		type item struct {
			Index     int       `json:"index"`
			Embedding []float32 `json:"embedding"`
		}
		data := make([]item, len(req.Input))
		for i := range data {
			data[i] = item{i, []float32{1, 0}}
		}
		_ = json.NewEncoder(w).Encode(map[string]any{"data": data})
	}))
	t.Cleanup(srv.Close)
	return srv, &calls
}

func noWait(t *testing.T) {
	old := retryWait
	retryWait = func(int) time.Duration { return time.Millisecond }
	t.Cleanup(func() { retryWait = old })
}

func TestEmbedAllRetriesARateLimitedBatch(t *testing.T) {
	noWait(t)
	srv, calls := embedServer(t, 2, http.StatusTooManyRequests)
	ix := &Index{embedURL: srv.URL, model: "m", http: srv.Client(), texts: []string{"a", "b", "c"}}
	vecs, err := ix.embedAll(context.Background())
	if err != nil {
		t.Fatalf("embedAll: %v", err)
	}
	if len(vecs) != 3 || calls.Load() != 3 {
		t.Fatalf("got %d vectors in %d calls, want 3 vectors in 3 calls", len(vecs), calls.Load())
	}
}

func TestEmbedAllGivesUpAfterBatchTries(t *testing.T) {
	noWait(t)
	srv, calls := embedServer(t, 1000, http.StatusServiceUnavailable)
	ix := &Index{embedURL: srv.URL, model: "m", http: srv.Client(), texts: []string{"a"}}
	if _, err := ix.embedAll(context.Background()); err == nil {
		t.Fatal("want an error")
	}
	if calls.Load() != batchTries {
		t.Fatalf("%d calls, want %d", calls.Load(), batchTries)
	}
}

func TestEmbedAllDoesNotRetryABadRequest(t *testing.T) {
	noWait(t)
	srv, calls := embedServer(t, 1000, http.StatusBadRequest)
	ix := &Index{embedURL: srv.URL, model: "m", http: srv.Client(), texts: []string{"a"}}
	if _, err := ix.embedAll(context.Background()); err == nil || calls.Load() != 1 {
		t.Fatalf("err=%v after %d calls, want an error after 1", err, calls.Load())
	}
}
