package podman

import (
	"net"
	"net/http"
	"path/filepath"
	"strings"
	"testing"
)

func TestPullUsesOnlyPinnedImageAndVerifiesTLS(t *testing.T) {
	socket := filepath.Join(t.TempDir(), "libpod.sock")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	pinned := "ghcr.io/example/runtime@sha256:" + strings.Repeat("a", 64)
	server := &http.Server{Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		query := r.URL.Query()
		if r.Method != "POST" || r.URL.Path != api+"/images/pull" || query.Get("reference") != pinned ||
			query.Get("policy") != "missing" || query.Get("quiet") != "true" || query.Get("tlsVerify") != "true" {
			t.Errorf("unexpected image pull request: %s %s", r.Method, r.URL)
			w.WriteHeader(http.StatusBadRequest)
			return
		}
		w.WriteHeader(http.StatusOK)
	})}
	go server.Serve(listener)
	t.Cleanup(func() { _ = server.Close() })
	engine := newEngine(socket)
	if engine.pullImage(t.Context(), "ghcr.io/example/runtime:test") {
		t.Fatal("an unpinned image was pulled")
	}
	if !engine.pullImage(t.Context(), pinned) {
		t.Fatal("the approved digest was not pulled")
	}
}
