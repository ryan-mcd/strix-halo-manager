package podman

import (
	"context"
	"encoding/json"
	"encoding/pem"
	"io"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ryan-mcd/strix-halo-manager/driver/internal/drivertransport"
	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/metadata"
	"google.golang.org/protobuf/proto"
)

type loseReply struct {
	next   http.RoundTripper
	match  func(*http.Request) bool
	once   atomic.Bool
	before atomic.Bool
}

func (r *loseReply) RoundTrip(req *http.Request) (*http.Response, error) {
	if r.before.Load() && r.match(req) && r.once.CompareAndSwap(false, true) {
		return nil, io.ErrUnexpectedEOF
	}
	reply, err := r.next.RoundTrip(req)
	if err == nil && reply.StatusCode >= 200 && reply.StatusCode < 300 &&
		r.match(req) && r.once.CompareAndSwap(false, true) {
		_, _ = io.Copy(io.Discard, reply.Body)
		_ = reply.Body.Close()
		return nil, io.ErrUnexpectedEOF
	}
	return reply, err
}

func writePrivate(t *testing.T, path string, contents []byte) {
	t.Helper()
	if err := os.WriteFile(path, contents, 0o600); err != nil {
		t.Fatal(err)
	}
}

func testConfig(t *testing.T, root, socket, image, provider string) string {
	t.Helper()
	artifacts := filepath.Join(root, "models")
	journal := filepath.Join(root, "journal")
	data := []byte("synthetic approved model")
	model := reference{"fixture-model", hash(data)}
	runtime := reference{"fixture-runtime", strings.Repeat("b", 64)}
	artifactDir := filepath.Join(artifacts, "models", model.ID, model.Revision)
	for _, name := range []string{journal, artifactDir} {
		if err := os.MkdirAll(name, 0o700); err != nil {
			t.Fatal(err)
		}
	}
	writePrivate(t, filepath.Join(artifactDir, "model.gguf"), data)
	providerKey := filepath.Join(root, "provider-key")
	writePrivate(t, providerKey, []byte(strings.Repeat("a", 64)))
	c := config{Socket: socket, Installation: "go-fixture", Journal: journal,
		Artifacts: artifacts, ServingCredential: providerKey, ArtifactOwner: uint32(os.Geteuid()),
		Reserve: 2 * gib, APIMode: "rootless", Network: "pasta", Relabel: true,
		GPU: gpuConfig{Kind: "direct", Render: "/dev/dri/renderD128"}}
	if err := c.Provider.UnmarshalText([]byte(provider)); err != nil {
		t.Fatal(err)
	}
	for _, item := range []struct {
		id     string
		memory int
	}{{"fixture-a", 1}, {"fixture-b", 6}} {
		raw, err := json.Marshal(map[string]any{
			"profile": map[string]any{"schema": 1, "id": item.id, "alias": item.id, "model": model,
				"runtime": runtime, "settings": map[string]int{"context": 1024, "memory_gib": item.memory}},
			"model": map[string]any{"schema": 1, "reference": model, "format": "gguf",
				"source": map[string]string{"kind": "offline"}, "estimated_kv_bytes_per_token": 1024,
				"files": []artifact{{Path: "model.gguf", Digest: hash(data), Bytes: uint64(len(data)), Role: "weights"}}},
			"runtime": map[string]any{"schema": 1, "reference": runtime, "image": image, "adapter": "ai_box_gguf_v1",
				"formats": []string{"gguf"}, "parameters": map[string]parameter{
					"context": {Min: 512, Max: 4096, Default: 1024}, "memory_gib": {Min: 1, Max: 32, Default: 1}}},
		})
		if err != nil {
			t.Fatal(err)
		}
		c.Plans = append(c.Plans, raw)
	}
	raw, err := json.Marshal(c)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(root, "config.json")
	writePrivate(t, path, raw)
	return path
}

func TestRealRootlessLifecycle(t *testing.T) {
	socket, image := os.Getenv("STRIX_GO_PODMAN_SOCKET"), os.Getenv("STRIX_GO_PODMAN_IMAGE")
	if socket == "" || image == "" {
		t.Skip("run scripts/check-go-podman-driver.sh for a disposable rootless service")
	}
	root := t.TempDir()
	if err := os.Chmod(root, 0o700); err != nil {
		t.Fatal(err)
	}
	provider, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	providerAddr := provider.Addr().String()
	provider.Close()
	config := testConfig(t, root, socket, image, providerAddr)
	tlsDir := "../../../fixtures/kubernetes-tls"
	der, err := os.ReadFile(filepath.Join(tlsDir, "server-key.der"))
	if err != nil {
		t.Fatal(err)
	}
	key := filepath.Join(root, "server-key.pem")
	writePrivate(t, key, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der}))
	creds, err := credentials.NewClientTLSFromFile(filepath.Join(tlsDir, "ca.pem"), "")
	if err != nil {
		t.Fatal(err)
	}
	token := strings.Repeat("e", 64)
	var total, free atomic.Uint64
	total.Store(4 * gib)
	free.Store(4 * gib)
	var d *Driver
	var c pb.PlatformDriverClient
	var closeDriver func()
	t.Cleanup(func() {
		if closeDriver != nil {
			closeDriver()
		}
	})
	open := func(drop func(*http.Request) bool) *loseReply {
		var err error
		d, err = Open(config, token)
		if err != nil {
			t.Fatal(err)
		}
		d.meminfo = func() ([]byte, error) {
			return []byte("MemTotal: " + strconv.FormatUint(total.Load()/1024, 10) + " kB\nMemAvailable: " + strconv.FormatUint(free.Load()/1024, 10) + " kB\n"), nil
		}
		var loss *loseReply
		if drop != nil {
			loss = &loseReply{next: d.engine.http.Transport, match: drop}
			d.engine.http.Transport = loss
		}
		listener, option, err := drivertransport.ListenTLS("127.0.0.1:0", filepath.Join(tlsDir, "server.pem"), key)
		if err != nil {
			t.Fatal(err)
		}
		server := drivertransport.NewServer(token, option)
		pb.RegisterPlatformDriverServer(server, d)
		go func() { _ = server.Serve(listener) }()
		conn, err := grpc.NewClient("passthrough:///"+listener.Addr().String(), grpc.WithTransportCredentials(creds))
		if err != nil {
			t.Fatal(err)
		}
		c = pb.NewPlatformDriverClient(conn)
		closeDriver = func() {
			conn.Close()
			server.Stop()
			if err := d.Close(); err != nil {
				t.Fatal(err)
			}
			closeDriver = nil
		}
		return loss
	}
	lostCreate := open(func(req *http.Request) bool {
		return req.Method == http.MethodPost && req.URL.Path == api+"/containers/create"
	})
	// Both command scope and the exact full approved plan digest are mandatory.
	a := &pb.ProfileRef{Id: "fixture-a", PlanSha256: d.plans["fixture-a"].digest}
	b := &pb.ProfileRef{Id: "fixture-b", PlanSha256: d.plans["fixture-b"].digest}
	rpcContext := func() (context.Context, context.CancelFunc) {
		ctx, cancel := context.WithTimeout(context.Background(), 40*time.Second)
		return metadata.AppendToOutgoingContext(ctx, "authorization", "Bearer "+token), cancel
	}
	op := func(ctx context.Context, id string) *pb.Operation {
		deadline, _ := ctx.Deadline()
		return &pb.Operation{InstallationId: "go-fixture", Id: id, DeadlineUnixMillis: deadline.UnixMilli()}
	}
	profileCall := func(method func(context.Context, *pb.ProfileRequest, ...grpc.CallOption) (*pb.OperationResult, error),
		id string, p *pb.ProfileRef) *pb.OperationResult {
		t.Helper()
		ctx, cancel := rpcContext()
		defer cancel()
		out, err := method(ctx, &pb.ProfileRequest{Operation: op(ctx, id), Profile: p})
		if err != nil {
			t.Fatal(err)
		}
		return out
	}
	stopCall := func(id string, target *pb.WorkloadIdentity) *pb.OperationResult {
		t.Helper()
		ctx, cancel := rpcContext()
		defer cancel()
		out, err := c.Stop(ctx, &pb.StopRequest{Operation: op(ctx, id), ExpectedWorkload: target})
		if err != nil {
			t.Fatal(err)
		}
		return out
	}
	expect := func(out *pb.OperationResult, want pb.OperationOutcome, reason string) {
		t.Helper()
		if out.Outcome != want || out.ReasonCode != reason {
			t.Fatalf("got %v, want %v %s", out, want, reason)
		}
	}
	assertOne := func(id string) {
		t.Helper()
		items, err := d.engine.inventory(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		got, unique := candidate(items, "go-fixture")
		if !unique || got != id || len(items) != 1 {
			t.Fatalf("expected only owned runtime %s, got %v", id, items)
		}
	}
	waitReady := func(op string, p *pb.ProfileRef) *pb.WorkloadIdentity {
		t.Helper()
		deadline := time.Now().Add(20 * time.Second)
		for time.Now().Before(deadline) {
			out := profileCall(c.Activate, op, p)
			if out.Outcome == success && out.GetObserved().GetState() == ready {
				return out.Observed.Workload
			}
			if out.Outcome != inProgress {
				t.Fatalf("activation failed: %v", out)
			}
			time.Sleep(100 * time.Millisecond)
		}
		t.Fatal("provider did not reach verified readiness")
		return nil
	}
	expect(profileCall(c.CheckProfile, "job:1:check", a), success, "")
	expect(profileCall(c.Activate, "job:1:check", a), rejected, "operation_conflict")
	expect(profileCall(c.Activate, "job:bad:start", &pb.ProfileRef{Id: b.Id, PlanSha256: a.PlanSha256}), rejected, "profile_unapproved")
	expect(profileCall(c.Activate, "job:1:start", a), uncertain, "podman_create_outcome_uncertain")
	if !lostCreate.once.Load() {
		t.Fatal("fixture did not drop the Libpod create response")
	}
	items, err := d.engine.inventory(t.Context())
	if err != nil || len(items) != 1 {
		t.Fatalf("pre-restart inventory %v %v", items, err)
	}
	createdID := items[0].ID
	closeDriver()
	lostStart := open(func(req *http.Request) bool {
		return req.Method == http.MethodPost && strings.HasSuffix(req.URL.Path, "/start")
	})
	expect(profileCall(c.Activate, "job:1:start", a), uncertain, "podman_start_outcome_uncertain")
	if !lostStart.once.Load() {
		t.Fatal("fixture did not drop the Libpod start response")
	}
	owned := waitReady("job:1:start", a)
	if owned.Id != createdID {
		t.Fatalf("recovery duplicated or replaced runtime: %v", owned)
	}
	assertOne(owned.Id)
	t.Log("lost create and start replies resolved after driver restart with exactly one owned runtime")
	expect(profileCall(c.Activate, "job:1:start", b), rejected, "operation_conflict")
	wrong := proto.CloneOf(owned)
	wrong.Id = strings.Repeat("3", 64)
	expect(stopCall("job:bad:stop", wrong), rejected, "podman_workload_identity_mismatch")
	expect(profileCall(c.CheckProfile, "job:2:check", b), rejected, "insufficient_memory_capacity")
	assertOne(owned.Id)
	total.Store(16 * gib)
	free.Store(2 * gib)
	expect(profileCall(c.CheckProfile, "job:2:check", b), success, "")
	assertOne(owned.Id)
	closeDriver()
	lostRemove := open(func(req *http.Request) bool {
		return req.Method == http.MethodDelete && strings.HasPrefix(req.URL.Path, api+"/containers/")
	})
	expect(stopCall("job:2:stop", owned), uncertain, "podman_remove_outcome_uncertain")
	if !lostRemove.once.Load() {
		t.Fatal("fixture did not drop the Libpod remove response")
	}
	closeDriver()
	open(nil)
	expect(stopCall("job:2:stop", owned), success, "")
	expect(profileCall(c.Activate, "job:2:start", b), rejected, "insufficient_memory_headroom")
	items, err = d.engine.inventory(t.Context())
	if err != nil || len(items) != 0 {
		t.Fatalf("headroom rejection touched runtime: %v %v", items, err)
	}
	free.Store(12 * gib)
	replacement := waitReady("job:2:start", b)
	assertOne(replacement.Id)
	expect(stopCall("job:3:stop", replacement), success, "")
	expect(profileCall(c.Activate, "job:1:start", a), success, "")
	items, err = d.engine.inventory(t.Context())
	if err != nil || len(items) != 0 {
		t.Fatalf("replaying completed activation created a new runtime: %v %v", items, err)
	}
	t.Log("capacity check preserved A, post-unload check prevented launch, lost remove reconciled, and Stop left zero runtimes")
	external := waitReady("job:4:start", a)
	if !d.engine.stop(t.Context(), external.Id) || !d.engine.remove(t.Context(), external.Id) {
		t.Fatal("fixture could not remove its container through the disposable Libpod service")
	}
	replayed := profileCall(c.Activate, "job:4:start", a)
	expect(replayed, success, "")
	if replayed.GetObserved().GetState() != inactive || replayed.Observed.ReasonCode != "podman_workload_disappeared" {
		t.Fatalf("verified absence did not retire the recorded container: %v", replayed)
	}
	closeDriver()
	missing := open(func(req *http.Request) bool {
		return req.Method == http.MethodPost && req.URL.Path == api+"/containers/create"
	})
	missing.before.Store(true)
	expect(profileCall(c.Activate, "job:5:start", a), uncertain, "podman_create_outcome_uncertain")
	if !missing.once.Load() {
		t.Fatal("fixture did not suppress the Libpod create request")
	}
	closeDriver()
	open(nil)
	expect(profileCall(c.Activate, "job:5:start", a), uncertain, "podman_recorded_workload_missing")
	expect(profileCall(c.Activate, "job:6:start", b), uncertain, "podman_recorded_workload_missing")
	items, err = d.engine.inventory(t.Context())
	if err != nil || len(items) != 0 {
		t.Fatalf("unresolved create should fence subsequent launches: %v %v", items, err)
	}
	t.Log("an unresolved create with no verified candidate fenced both same-step and new launches")
}
