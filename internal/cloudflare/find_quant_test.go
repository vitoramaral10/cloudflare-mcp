package cloudflare

import (
	"math"
	"math/rand/v2"
	"testing"
)

// The int8 index must keep the float32 products: same ranking order for the closest
// vectors and an absolute error far below the gap between neighbors.
func TestQuantizedDot(t *testing.T) {
	const n, dim = 500, 1024
	r := rand.New(rand.NewPCG(1, 2))
	randVec := func() []float32 {
		v := make([]float32, dim)
		for i := range v {
			v[i] = float32(r.NormFloat64())
		}
		return normalize(v)
	}
	vecs := make([][]float32, n)
	for i := range vecs {
		vecs[i] = randVec()
	}
	q := quantize(vecs)
	if q.len() != n || len(q.v) != n*dim {
		t.Fatalf("quantize: %d vectors, %d values", q.len(), len(q.v))
	}
	for range 20 {
		query := randVec()
		best, bestQ := -1, -1
		var bestS, bestQS float64 = math.Inf(-1), math.Inf(-1)
		for j, v := range vecs {
			var exact float64
			for i := range v {
				exact += float64(query[i]) * float64(v[i])
			}
			got := q.dot(query, j)
			if d := math.Abs(got - exact); d > 0.01 {
				t.Fatalf("vector %d: dot %.4f, float32 %.4f (error %.4f)", j, got, exact, d)
			}
			if exact > bestS {
				best, bestS = j, exact
			}
			if got > bestQS {
				bestQ, bestQS = j, got
			}
		}
		if best != bestQ && bestS-bestQS > 0.01 {
			t.Errorf("best vector %d (%.4f), int8 picked %d", best, bestS, bestQ)
		}
	}
}
