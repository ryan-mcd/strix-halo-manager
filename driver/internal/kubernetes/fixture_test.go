package kubernetes

import (
	"context"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"maps"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/ryan-mcd/strix-halo-manager/driver/internal/drivertransport"
	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/metadata"
	meta "k8s.io/apimachinery/pkg/apis/meta/v1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
	kjson "k8s.io/apimachinery/pkg/util/json"
)

const (
	fixtureNamespace  = "strix"
	fixtureInstall    = "fixture"
	fixtureDeployment = "strix-fixture"
	fixtureJob        = "strix-fixture-import"
)

type fixtureAPI struct {
	t                   *testing.T
	mu                  sync.Mutex
	objects             map[string]*unstructured.Unstructured
	calls               map[string]int
	drop                map[string]bool
	dropBefore          map[string]bool
	stuckPod            bool
	foregroundPending   bool
	replicasUnavailable bool
	admit               func(string, resourceKind, *unstructured.Unstructured, map[string]any) bool
	token               string
	seq                 int
}

func asObject(raw map[string]any) *unstructured.Unstructured {
	return &unstructured.Unstructured{Object: raw}
}

func (f *fixtureAPI) seeds(plans map[string]*templates, provision bool) {
	f.mu.Lock()
	defer f.mu.Unlock()
	for _, t := range plans {
		service := t.Service.DeepCopy()
		service.SetUID("service-1")
		service.SetResourceVersion("1")
		f.objects["services/"+fixtureDeployment] = service
		break
	}
	if !provision {
		f.objects["persistentvolumeclaims/models"] = asObject(map[string]any{
			"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": f.meta("models", "claim-1"),
			"status": map[string]any{"phase": "Bound"},
		})
	}
}

func (f *fixtureAPI) meta(name, uid string) map[string]any {
	return map[string]any{"name": name, "namespace": fixtureNamespace, "uid": uid, "resourceVersion": strconv.Itoa(f.seq + 1)}
}

func controller(k resourceKind, name, uid string) []any {
	return []any{map[string]any{"apiVersion": k.api, "kind": k.kind, "name": name, "uid": uid, "controller": true}}
}

func (f *fixtureAPI) mutate(fn func()) {
	f.mu.Lock()
	defer f.mu.Unlock()
	fn()
}

func (f *fixtureAPI) callsOf(key string) int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.calls[key]
}

func (f *fixtureAPI) completeJob() {
	f.mutate(func() {
		job := f.objects["jobs/"+fixtureJob]
		job.Object["status"] = map[string]any{"succeeded": int64(1), "conditions": []any{map[string]any{"type": "Complete", "status": "True"}}}
	})
}

func (f *fixtureAPI) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	f.mu.Lock()
	defer f.mu.Unlock()
	w.Header().Set("Content-Type", "application/json")
	if r.Header.Get("Authorization") != "Bearer "+f.token {
		sendStatus(w, 401, "Unauthorized")
		return
	}
	_, suffix, ok := strings.Cut(r.URL.Path, "/namespaces/"+fixtureNamespace+"/")
	if !ok || suffix == "" {
		sendStatus(w, 404, "NotFound")
		return
	}
	resource, name, named := strings.Cut(suffix, "/")
	key := r.Method + "/" + resource
	f.calls[key]++
	switch {
	case r.Method == "GET" && named:
		if obj := f.objects[resource+"/"+name]; obj != nil {
			_ = json.NewEncoder(w).Encode(obj)
		} else {
			sendStatus(w, 404, "NotFound")
		}
	case r.Method == "GET":
		if resource == "replicasets" && f.replicasUnavailable {
			sendStatus(w, http.StatusServiceUnavailable, "ServiceUnavailable")
			return
		}
		var list []any
		for path, obj := range f.objects {
			if strings.HasPrefix(path, resource+"/") {
				list = append(list, obj)
			}
		}
		if list == nil {
			list = []any{}
		}
		kind := map[string]resourceKind{"endpointslices": endpointSlices, "pods": pods, "replicasets": replicasets}[resource]
		_ = json.NewEncoder(w).Encode(map[string]any{"apiVersion": kind.api, "kind": kind.kind + "List", "metadata": map[string]any{}, "items": list})
	case r.Method == "POST" && !named:
		if f.dropBefore[key] {
			delete(f.dropBefore, key)
			f.drop[key] = true
			if f.dropReply(w, key) {
				return
			}
		}
		var fields map[string]any
		body, _ := io.ReadAll(r.Body)
		if err := kjson.Unmarshal(body, &fields); err != nil {
			sendStatus(w, 400, "BadRequest")
			return
		}
		obj := asObject(fields)
		name := obj.GetName()
		if !dnsName(name) || obj.GetNamespace() != fixtureNamespace {
			sendStatus(w, 400, "BadRequest")
			return
		}
		if f.objects[resource+"/"+name] != nil {
			sendStatus(w, 409, "AlreadyExists")
			return
		}
		f.seq++
		uid := fmt.Sprintf("%s-%d", resource, f.seq)
		unstructured.SetNestedField(fields, uid, "metadata", "uid")
		obj.SetResourceVersion(strconv.Itoa(f.seq + 1))
		kind := fixtureKind(resource)
		if f.admit != nil && !f.admit("CREATE", kind, obj, nil) {
			sendStatus(w, http.StatusForbidden, "Forbidden")
			return
		}
		f.objects[resource+"/"+name] = obj
		switch resource {
		case "deployments":
			f.addDeployment(obj, uid)
		case "persistentvolumeclaims":
			// Exercise API defaults and storage controller metadata.
			obj.SetFinalizers([]string{"kubernetes.io/pvc-protection"})
			obj.SetAnnotations(map[string]string{"pv.kubernetes.io/bind-completed": "yes"})
			unstructured.SetNestedField(fields, "Filesystem", "spec", "volumeMode")
			unstructured.SetNestedField(fields, "pvc-volume-a", "spec", "volumeName")
			fields["status"] = map[string]any{"phase": "Bound"}
		case "jobs":
			f.addJob(obj, uid)
		case "configmaps":
		default:
			f.t.Errorf("unexpected create: %s", suffix)
			sendStatus(w, 403, "Forbidden")
			return
		}
		if f.dropReply(w, key) {
			return
		}
		w.WriteHeader(http.StatusCreated)
		_ = json.NewEncoder(w).Encode(obj)
	case r.Method == "DELETE" && named:
		deleted := f.objects[resource+"/"+name]
		if deleted == nil {
			sendStatus(w, 404, "NotFound")
			return
		}
		var opts map[string]any
		_ = json.NewDecoder(r.Body).Decode(&opts)
		if field(opts, "preconditions", "uid") != string(deleted.GetUID()) ||
			field(opts, "preconditions", "resourceVersion") != deleted.GetResourceVersion() ||
			field(opts, "propagationPolicy") != "Foreground" {
			f.t.Errorf("unfenced deletion for %s", suffix)
			sendStatus(w, 409, "Conflict")
			return
		}
		if f.admit != nil && !f.admit("DELETE", fixtureKind(resource), deleted, opts) {
			sendStatus(w, http.StatusForbidden, "Forbidden")
			return
		}
		if resource == "deployments" && f.foregroundPending {
			timestamp := meta.Now()
			deleted.SetDeletionTimestamp(&timestamp)
			deleted.SetGeneration(deleted.GetGeneration() + 1)
			deleted.SetFinalizers([]string{"foregroundDeletion"})
			if !f.dropReply(w, key) {
				w.WriteHeader(http.StatusAccepted)
				_ = json.NewEncoder(w).Encode(deleted)
			}
			return
		}
		delete(f.objects, resource+"/"+name)
		switch resource {
		case "deployments":
			delete(f.objects, "replicasets/"+fixtureDeployment+"-rs")
			delete(f.objects, "endpointslices/"+fixtureDeployment+"-slice")
			if !f.stuckPod {
				delete(f.objects, "pods/"+fixtureDeployment+"-pod")
			}
		case "jobs":
			if !f.stuckPod {
				delete(f.objects, "pods/"+fixtureJob+"-pod")
			}
		case "configmaps":
		default:
			f.t.Errorf("unexpected delete: %s", suffix)
		}
		if f.dropReply(w, key) {
			return
		}
		sendStatus(w, 200, "Success")
	default:
		f.t.Errorf("unexpected request: %s %s", r.Method, suffix)
		sendStatus(w, 400, "BadRequest")
	}
}

func fixtureKind(name string) resourceKind {
	return map[string]resourceKind{"deployments": deployments, "jobs": jobs,
		"persistentvolumeclaims": claims, "configmaps": configMaps}[name]
}

func (f *fixtureAPI) dropReply(w http.ResponseWriter, key string) bool {
	if !f.drop[key] {
		return false
	}
	delete(f.drop, key)
	conn, _, err := w.(http.Hijacker).Hijack()
	if err != nil {
		f.t.Errorf("could not drop HTTP reply: %v", err)
		return false
	}
	_ = conn.Close()
	return true
}

func (f *fixtureAPI) addDeployment(obj *unstructured.Unstructured, uid string) {
	obj.SetGeneration(1)
	obj.SetAnnotations(map[string]string{"deployment.kubernetes.io/revision": "1"})
	obj.Object["status"] = map[string]any{"observedGeneration": int64(1), "replicas": int64(1),
		"updatedReplicas": int64(1), "readyReplicas": int64(1), "availableReplicas": int64(1)}
	unstructured.SetNestedField(obj.Object, int64(10), "spec", "revisionHistoryLimit")
	rsName, rsUID := fixtureDeployment+"-rs", "rs-"+uid
	podName, podUID := fixtureDeployment+"-pod", "pod-"+uid
	sliceName := fixtureDeployment + "-slice"
	pod := f.meta(podName, podUID)
	pod["ownerReferences"] = controller(replicasets, rsName, rsUID)
	// No instance labels are required here. The claim and owner identities
	// still fence a leftover Pod.
	f.objects["pods/"+podName] = asObject(map[string]any{"apiVersion": "v1", "kind": "Pod", "metadata": pod,
		"status": map[string]any{"phase": "Running", "podIP": "10.100.0.2"},
		"spec":   map[string]any{"volumes": []any{map[string]any{"persistentVolumeClaim": map[string]any{"claimName": "models"}}}},
	})
	rs := f.meta(rsName, rsUID)
	rs["ownerReferences"] = controller(deployments, fixtureDeployment, uid)
	f.objects["replicasets/"+rsName] = asObject(map[string]any{"apiVersion": "apps/v1", "kind": "ReplicaSet", "metadata": rs})
	slice := f.meta(sliceName, "slice-"+uid)
	slice["ownerReferences"] = controller(services, fixtureDeployment, "service-1")
	slice["labels"] = map[string]any{"kubernetes.io/service-name": fixtureDeployment}
	f.objects["endpointslices/"+sliceName] = asObject(map[string]any{"apiVersion": "discovery.k8s.io/v1", "kind": "EndpointSlice", "metadata": slice,
		"addressType": "IPv4", "ports": []any{map[string]any{"name": "inference", "protocol": "TCP", "port": int64(8080)}},
		"endpoints": []any{map[string]any{"conditions": map[string]any{"ready": true}, "addresses": []any{"10.100.0.2"},
			"targetRef": map[string]any{"kind": "Pod", "namespace": fixtureNamespace, "name": podName, "uid": podUID}}},
	})
}

func (f *fixtureAPI) addJob(obj *unstructured.Unstructured, uid string) {
	unstructured.SetNestedMap(obj.Object, map[string]any{"matchLabels": map[string]any{"batch.kubernetes.io/controller-uid": uid}}, "spec", "selector")
	labels, _, _ := unstructured.NestedStringMap(obj.Object, "spec", "template", "metadata", "labels")
	labels["batch.kubernetes.io/controller-uid"], labels["batch.kubernetes.io/job-name"] = uid, fixtureJob
	unstructured.SetNestedStringMap(obj.Object, labels, "spec", "template", "metadata", "labels")
	unstructured.SetNestedField(obj.Object, "NonIndexed", "spec", "completionMode")
	pod := f.meta(fixtureJob+"-pod", "pod-"+uid)
	pod["ownerReferences"] = controller(jobs, fixtureJob, uid)
	f.objects["pods/"+fixtureJob+"-pod"] = asObject(map[string]any{"apiVersion": "v1", "kind": "Pod", "metadata": pod,
		"spec": map[string]any{"volumes": []any{map[string]any{"persistentVolumeClaim": map[string]any{"claimName": "models"}}}},
	})
}

func sendStatus(w http.ResponseWriter, code int, reason string) {
	w.WriteHeader(code)
	_ = json.NewEncoder(w).Encode(map[string]any{"apiVersion": "v1", "kind": "Status", "code": code, "status": "Failure", "reason": reason, "message": reason})
}

type testDriver struct {
	t                            *testing.T
	api                          *fixtureAPI
	driver                       *Driver
	client                       pb.PlatformDriverClient
	renderer, configPath, rpcKey string
	journalPath, rpcToken        string
	grpc                         *grpc.Server
	conn                         *grpc.ClientConn
}

func newTestDriver(t *testing.T, provision bool) *testDriver {
	t.Helper()
	renderer := os.Getenv("STRIX_KUBE_TEMPLATE_BIN")
	if renderer == "" {
		t.Skip("set STRIX_KUBE_TEMPLATE_BIN to run the Kubernetes lifecycle fixture")
	}
	dir := t.TempDir()
	journal := filepath.Join(dir, "journal")
	if err := os.Mkdir(journal, 0o700); err != nil {
		t.Fatal(err)
	}
	api := &fixtureAPI{t: t, objects: make(map[string]*unstructured.Unstructured),
		calls: make(map[string]int), drop: make(map[string]bool), dropBefore: make(map[string]bool), token: "fixture.token"}
	server := httptest.NewTLSServer(api)
	t.Cleanup(server.Close)
	apiEndpoint := netip.MustParseAddrPort(server.Listener.Addr().String())
	ca := filepath.Join(dir, "ca.pem")
	token := filepath.Join(dir, "api-token")
	credential := filepath.Join(dir, "provider-token")
	rpcKey := filepath.Join(dir, "rpc-key.pem")
	der, err := os.ReadFile("../../../fixtures/kubernetes-tls/server-key.der")
	if err != nil {
		t.Fatal(err)
	}
	writeFixture(t, ca, pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: server.Certificate().Raw}))
	writeFixture(t, token, []byte(api.token))
	writeFixture(t, credential, []byte(strings.Repeat("p", 64)))
	writeFixture(t, rpcKey, pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: der}))

	file := filepath.Join(dir, "driver.json")
	cfg := configuration(t, apiEndpoint, ca, token, credential, journal, provision)
	writeFixture(t, file, cfg)
	f := &testDriver{t: t, api: api, renderer: renderer, configPath: file, rpcKey: rpcKey, journalPath: journal, rpcToken: strings.Repeat("a", 64)}
	f.restart()
	api.seeds(f.driver.plans, provision)
	t.Cleanup(f.stop)
	return f
}

func configuration(t *testing.T, endpoint netip.AddrPort, ca, token, credential, journal string, provision bool) []byte {
	t.Helper()
	raw, err := os.ReadFile("../../../fixtures/catalog.json")
	if err != nil {
		t.Fatal(err)
	}
	var catalog struct {
		Models   []map[string]any `json:"models"`
		Runtimes []map[string]any `json:"runtimes"`
	}
	if err := kjson.Unmarshal(raw, &catalog); err != nil {
		t.Fatal(err)
	}
	if len(catalog.Models) == 0 || len(catalog.Runtimes) == 0 {
		t.Fatal("missing fixture model or runtime")
	}
	model, runtime := catalog.Models[0], catalog.Runtimes[0]
	model["format"] = "gguf"
	object(model["files"].([]any)[0])["path"] = "model.gguf"
	runtime["adapter"], runtime["formats"] = "ai_box_gguf_v1", []string{"gguf"}
	storage := map[string]any{"mode": "existing", "claim": "models"}
	var claimUID any = "claim-1"
	if provision {
		storage["mode"], storage["size_gib"], storage["storage_class"] = "provision", 16, "fixture-class"
		claimUID = nil
	}
	var plans []any
	for _, id := range []string{"profile-a", "profile-b"} {
		p := map[string]any{"schema": 1, "id": id, "alias": id, "model": model["reference"], "runtime": runtime["reference"],
			"settings": map[string]any{"context": 1024}}
		plans = append(plans, map[string]any{"profile": p, "model": model, "runtime": runtime})
	}
	strataModel := maps.Clone(model)
	strataModel["reference"] = map[string]any{"id": "fixture-pack", "revision": strings.Repeat("d", 64)}
	strataModel["format"] = "strata_pack"
	strataModel["compatibility"] = []any{}
	strataRuntime := maps.Clone(runtime)
	strataRuntime["reference"] = map[string]any{"id": "fixture-strata", "revision": strings.Repeat("e", 64)}
	strataRuntime["adapter"], strataRuntime["formats"] = "strata_hip_v1", []string{"strata_pack"}
	parameters := maps.Clone(object(runtime["parameters"]))
	parameters["parallel"] = map[string]any{"label": "Parallel", "min": 1, "default": 1, "max": 8}
	strataRuntime["parameters"] = parameters
	strataProfile := map[string]any{"schema": 1, "id": "profile-strata", "alias": "profile-strata",
		"model": strataModel["reference"], "runtime": strataRuntime["reference"],
		"settings": map[string]any{"context": 1024, "parallel": 1}}
	plans = append(plans, map[string]any{"profile": strataProfile, "model": strataModel, "runtime": strataRuntime})
	cfg := map[string]any{"api_host": endpoint.Addr().String(), "api_port": endpoint.Port(), "ca_path": ca, "token_path": token, "journal": journal,
		"provider_credential": credential, "service_uid": "service-1", "existing_claim_uid": claimUID, "plans": plans,
		"workload": map[string]any{"namespace": fixtureNamespace, "installation": fixtureInstall, "storage": storage, "gpu_resource": "amd.com/gpu",
			"credential_secret": "provider", "run_as_uid": 1000, "run_as_gid": 1000, "service_port": 8080,
			"service_cluster_ip": "10.0.0.20", "node_placement": "fixture-node"},
		"import": map[string]any{"image": "example.invalid/worker@sha256:" + strings.Repeat("c", 64), "approval_config_map": "fixture-approval", "offline_source_claim": "fixture-source"},
	}
	out, err := json.Marshal(cfg)
	if err != nil {
		t.Fatal(err)
	}
	return out
}

func writeFixture(t *testing.T, file string, content []byte) {
	t.Helper()
	if err := os.WriteFile(file, content, 0o600); err != nil {
		t.Fatal(err)
	}
}

func (f *testDriver) stop() {
	if f.conn != nil {
		f.conn.Close()
		f.grpc.Stop()
		if err := f.driver.Close(); err != nil {
			f.t.Error(err)
		}
		f.conn = nil
	}
}

func (f *testDriver) restart() {
	f.t.Helper()
	f.stop()
	d, err := Open(f.configPath, f.renderer, f.rpcToken)
	if err != nil {
		f.t.Fatal(err)
	}
	f.driver = d
	d.provider = f.provider
	const fixtureTLS = "../../../fixtures/kubernetes-tls/"
	listener, opts, err := drivertransport.ListenTLS("127.0.0.1:0", fixtureTLS+"server.pem", f.rpcKey)
	if err != nil {
		f.t.Fatal(err)
	}
	server := drivertransport.NewServer(f.rpcToken, opts)
	f.grpc = server
	pb.RegisterPlatformDriverServer(server, d)
	go func() { _ = server.Serve(listener) }()
	ca, err := credentials.NewClientTLSFromFile(fixtureTLS+"ca.pem", "")
	if err != nil {
		f.t.Fatal(err)
	}
	conn, err := grpc.NewClient("passthrough:///"+listener.Addr().String(), grpc.WithTransportCredentials(ca))
	if err != nil {
		f.t.Fatal(err)
	}
	f.conn = conn
	f.client = pb.NewPlatformDriverClient(conn)
}

func (f *testDriver) provider(_ context.Context, path string, _ int64) ([]byte, error) {
	f.api.mu.Lock()
	defer f.api.mu.Unlock()
	switch path {
	case "/health":
		return []byte(`{"status":"ok"}`), nil
	case "/v1/models":
		obj := f.api.objects["deployments/"+fixtureDeployment]
		if obj == nil {
			return nil, errors.New("no running provider")
		}
		containers := array(obj.Object, "spec", "template", "spec", "containers")
		args := array(object(containers[0]), "args")
		for i, arg := range args[:len(args)-1] {
			if arg == "--alias" {
				return json.Marshal(map[string]any{"data": []any{map[string]any{"id": args[i+1]}}})
			}
		}
		if runtime := f.api.objects["configmaps/"+fixtureDeployment+"-runtime"]; runtime != nil {
			var settings struct {
				ModelName string `json:"model_name"`
			}
			if json.Unmarshal([]byte(field(runtime.Object, "data", "strata.json")), &settings) == nil {
				return json.Marshal(map[string]any{"data": []any{map[string]any{"id": settings.ModelName}}})
			}
		}
	case "/metrics":
		return []byte("llamacpp:requests_processing 1\nllamacpp:prompt_tokens_total 123\nllamacpp:tokens_predicted_total 12\n"), nil
	case "/metrics/prometheus":
		return []byte("strata:model_loaded 1\nllamacpp:prompt_tokens_total 123\n"), nil
	}
	return nil, errors.New("unsupported provider path")
}

func (f *testDriver) ctx() (context.Context, context.CancelFunc) {
	ctx, cancel := context.WithTimeout(f.t.Context(), 12*time.Second)
	return metadata.AppendToOutgoingContext(ctx, "authorization", "Bearer "+f.rpcToken), cancel
}

func operationFor(ctx context.Context, id string) *pb.Operation {
	deadline, _ := ctx.Deadline()
	return &pb.Operation{InstallationId: fixtureInstall, Id: id, DeadlineUnixMillis: deadline.UnixMilli()}
}

func (f *testDriver) profileCall(method func(context.Context, *pb.ProfileRequest, ...grpc.CallOption) (*pb.OperationResult, error),
	id, profile string) *pb.OperationResult {
	f.t.Helper()
	ctx, cancel := f.ctx()
	defer cancel()
	t := f.driver.plans[profile]
	out, err := method(ctx, &pb.ProfileRequest{Operation: operationFor(ctx, id),
		Profile: &pb.ProfileRef{Id: profile, PlanSha256: t.profile.PlanSha256}})
	if err != nil {
		f.t.Fatal(err)
	}
	return out
}

func (f *testDriver) observe() *pb.Observation {
	f.t.Helper()
	ctx, cancel := f.ctx()
	defer cancel()
	view, err := f.client.Observe(ctx, &pb.ObserveRequest{InstallationId: fixtureInstall})
	if err != nil {
		f.t.Fatal(err)
	}
	return view
}

func (f *testDriver) artifactCall(method func(context.Context, *pb.ArtifactRequest, ...grpc.CallOption) (*pb.OperationResult, error),
	id string) *pb.OperationResult {
	f.t.Helper()
	ctx, cancel := f.ctx()
	defer cancel()
	t := f.driver.plans["profile-a"]
	out, err := method(ctx, &pb.ArtifactRequest{Operation: operationFor(ctx, id), Model: &pb.RevisionRef{Id: t.model.Id, Revision: t.model.Revision},
		ModelSha256: t.modelDigest})
	if err != nil {
		f.t.Fatal(err)
	}
	return out
}

func (f *testDriver) stopCall(id string, workload *pb.WorkloadIdentity) *pb.OperationResult {
	f.t.Helper()
	ctx, cancel := f.ctx()
	defer cancel()
	out, err := f.client.Stop(ctx, &pb.StopRequest{Operation: operationFor(ctx, id), ExpectedWorkload: workload})
	if err != nil {
		f.t.Fatal(err)
	}
	return out
}
