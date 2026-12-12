package kubernetes

import (
	"bytes"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
)

// The fixture sends actual driver mutations to the separately configured
// Rust webhook. The driver itself has no webhook client or guard credential.
func TestKubernetesIndependentAdmission(t *testing.T) {
	binary := os.Getenv("STRIX_KUBE_ADMISSION_BIN")
	if binary == "" {
		t.Skip("set STRIX_KUBE_ADMISSION_BIN to run the independent admission check")
	}
	f := newTestDriver(t, true)
	validate := startFixtureGuard(t, binary, f)
	f.api.mutate(func() { f.api.admit = validate })

	f.importModel()
	a := f.activateToReady("activate-a", "profile-a")
	altered := recordTemplate(f.driver.plans["profile-a"].Deployment, strings.Repeat("c", 32))
	unstructured.SetNestedField(altered.Object, true, "spec", "template", "spec", "hostNetwork")
	if validate("CREATE", deployments, altered, nil) {
		t.Fatal("independent admission accepted a modified pod template")
	}
	for _, kind := range []resourceKind{deployments, jobs} {
		approved := f.driver.plans["profile-a"]
		template := approved.Deployment
		if kind == jobs {
			template = approved.Verify
		}
		wrongNode := recordTemplate(template, strings.Repeat("c", 32))
		err := unstructured.SetNestedField(wrongNode.Object, "other-node", "spec", "template", "spec",
			"nodeSelector", "strix-halo.node-restriction.kubernetes.io/installation")
		if err != nil || validate("CREATE", kind, wrongNode, nil) {
			t.Fatalf("independent admission accepted modified node placement: %v", err)
		}
	}
	assertResult(t, f.stopCall("stop-a", a), inProgress, "")
	assertResult(t, f.stopCall("stop-a", a), success, "")
	if f.api.callsOf("POST/persistentvolumeclaims") != 1 || f.api.callsOf("POST/deployments") != 1 ||
		f.api.callsOf("POST/jobs") != 2 {
		t.Fatal("expected admitted claim, import, verification and inference writes")
	}
}

func TestKubernetesOperatorRuntimePlan(t *testing.T) {
	binary := os.Getenv("STRIX_KUBE_ADMISSION_BIN")
	if binary == "" {
		t.Skip("set STRIX_KUBE_ADMISSION_BIN to run the independent admission check")
	}
	f := newTestDriver(t, true)
	validate := startFixtureGuard(t, binary, f)
	var plan map[string]any
	if err := json.Unmarshal(f.driver.plans["profile-a"].Plan, &plan); err != nil {
		t.Fatal(err)
	}
	profile := plan["profile"].(map[string]any)
	profile["id"], profile["alias"] = "browser-profile", "browser-model"
	raw, err := json.Marshal(plan)
	if err != nil {
		t.Fatal(err)
	}
	request := &pb.RuntimePlanRequest{InstallationId: f.driver.workload.Installation, PlanJson: raw, PreviewOnly: true}
	if _, err := f.driver.RegisterRuntimePlan(t.Context(), request); err != nil || f.driver.plans["browser-profile"] != nil {
		t.Fatalf("runtime preview changed driver state: %v", err)
	}
	request.PreviewOnly = false
	for range 2 {
		if _, err := f.driver.RegisterRuntimePlan(t.Context(), request); err != nil {
			t.Fatal(err)
		}
	}
	saved := f.driver.plans["browser-profile"]
	if saved == nil || len(f.driver.state.RuntimePlans) != 1 {
		t.Fatal("expected one durable operator approval")
	}
	for kind, template := range map[resourceKind]*unstructured.Unstructured{deployments: saved.Deployment, jobs: saved.Import} {
		if !validate("CREATE", kind, template, nil) {
			t.Fatal("independent admission rejected an operator-approved template")
		}
		altered := template.DeepCopy()
		if err := unstructured.SetNestedField(altered.Object, true, "spec", "template", "spec", "hostNetwork"); err != nil ||
			validate("CREATE", kind, altered, nil) {
			t.Fatal("independent admission accepted a modified operator template")
		}
	}
}

func startFixtureGuard(t *testing.T, binary string, f *testDriver) func(string, resourceKind, *unstructured.Unstructured, map[string]any) bool {
	t.Helper()
	raw, err := os.ReadFile(f.configPath)
	if err != nil {
		t.Fatal(err)
	}
	var cfg config
	if err := json.Unmarshal(raw, &cfg); err != nil {
		t.Fatal(err)
	}
	guardInput, err := json.Marshal(map[string]any{
		"manager_service_account": "strix-kubernetes-driver",
		"workload":                cfg.Workload, "plans": cfg.Plans, "import": cfg.Import,
	})
	if err != nil {
		t.Fatal(err)
	}
	approval := filepath.Join(t.TempDir(), "guard.json")
	writeFixture(t, approval, guardInput)
	netListener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	endpoint := netListener.Addr().String()
	netListener.Close()
	cert, err := filepath.Abs("../../../fixtures/kubernetes-tls/server.pem")
	if err != nil {
		t.Fatal(err)
	}
	logFile, err := os.Create(filepath.Join(filepath.Dir(approval), "guard.log"))
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.CommandContext(t.Context(), binary)
	cmd.Env = append(os.Environ(), "STRIX_ADMISSION_LISTEN="+endpoint, "STRIX_ADMISSION_CONFIG="+approval,
		"STRIX_ADMISSION_TLS_CERT="+cert, "STRIX_ADMISSION_TLS_KEY="+f.rpcKey)
	cmd.Stderr = logFile
	if err := cmd.Start(); err != nil {
		logFile.Close()
		t.Fatal(err)
	}
	t.Cleanup(func() {
		_ = cmd.Process.Kill()
		_ = cmd.Wait()
		logFile.Close()
	})
	ca, err := os.ReadFile("../../../fixtures/kubernetes-tls/ca.pem")
	if err != nil {
		t.Fatal(err)
	}
	roots := x509.NewCertPool()
	if !roots.AppendCertsFromPEM(ca) {
		t.Fatal("invalid fixture CA")
	}
	client := &http.Client{Timeout: 2 * time.Second, Transport: &http.Transport{TLSClientConfig: &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS12}}}
	t.Cleanup(client.CloseIdleConnections)
	base := "https://" + endpoint
	deadline := time.Now().Add(5 * time.Second)
	for {
		response, err := client.Get(base + "/healthz")
		if err == nil {
			response.Body.Close()
			if response.StatusCode == http.StatusNoContent {
				break
			}
		}
		if time.Now().After(deadline) {
			log, _ := os.ReadFile(logFile.Name())
			t.Fatalf("independent admission fixture did not start: %s", log)
		}
		time.Sleep(20 * time.Millisecond)
	}
	return func(operation string, kind resourceKind, target *unstructured.Unstructured, options map[string]any) bool {
		request := map[string]any{
			"uid": "fixture-admission", "namespace": fixtureNamespace, "name": target.GetName(), "operation": operation,
			"resource": map[string]any{"group": kind.resource.Group, "version": kind.resource.Version, "resource": kind.resource.Resource},
			"userInfo": map[string]any{"username": "system:serviceaccount:" + fixtureNamespace + ":strix-kubernetes-driver"},
		}
		if operation == "CREATE" {
			request["object"] = target.Object
		} else {
			request["oldObject"], request["options"] = target.Object, options
		}
		raw, err := json.Marshal(map[string]any{"apiVersion": "admission.k8s.io/v1", "kind": "AdmissionReview", "request": request})
		if err != nil {
			t.Error(err)
			return false
		}
		res, err := client.Post(base+"/validate", "application/json", bytes.NewReader(raw))
		if err != nil {
			t.Error(err)
			return false
		}
		defer res.Body.Close()
		var reply struct {
			Response struct {
				Allowed bool `json:"allowed"`
			} `json:"response"`
		}
		if res.StatusCode != http.StatusOK || json.NewDecoder(io.LimitReader(res.Body, 65536)).Decode(&reply) != nil {
			t.Errorf("independent admission response status %d", res.StatusCode)
			return false
		}
		return reply.Response.Allowed
	}
}
