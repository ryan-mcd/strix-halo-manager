package kubernetes

import (
	"strings"
	"testing"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
)

func assertResult(t *testing.T, response *pb.OperationResult, outcome pb.OperationOutcome, reason string) {
	t.Helper()
	if response.GetOutcome() != outcome || reason != "" && response.GetReasonCode() != reason {
		t.Fatalf("expected %v (%s), got %v", outcome, reason, response)
	}
}

func (f *testDriver) importModel() {
	f.t.Helper()
	assertResult(f.t, f.artifactCall(f.client.Import, "import-model"), inProgress, "")
	f.api.completeJob()
	assertResult(f.t, f.artifactCall(f.client.Import, "import-model"), inProgress, "")
	assertResult(f.t, f.artifactCall(f.client.Import, "import-model"), success, "")
}

func (f *testDriver) activateToReady(id, profile string) *pb.WorkloadIdentity {
	f.t.Helper()
	assertResult(f.t, f.profileCall(f.client.Activate, id, profile), inProgress, "")
	f.api.completeJob()
	assertResult(f.t, f.profileCall(f.client.Activate, id, profile), inProgress, "")
	activated := f.profileCall(f.client.Activate, id, profile)
	assertResult(f.t, activated, success, "")
	view := activated.GetObserved()
	if view.GetState() != ready || view.GetWorkload().GetProfile().GetId() != profile ||
		view.GetWorkload().GetActivationOperationId() != id || view.GetPromptTokens() != 123 {
		f.t.Fatalf("unexpected ready observation: %v", view)
	}
	return view.GetWorkload()
}

func TestDeleteModelRequiresIdleClaimAndRecoversWorker(t *testing.T) {
	f := newTestDriver(t, true)
	assertResult(t, f.artifactCall(f.client.DeleteModel, "delete-missing"), success, "")
	if f.api.callsOf("POST/jobs") != 0 || f.api.callsOf("POST/persistentvolumeclaims") != 0 {
		t.Fatal("deletion provisioned storage for a missing revision")
	}
	f.importModel()
	active := f.activateToReady("serve-model", "profile-a")
	previous := f.api.callsOf("POST/jobs")
	assertResult(t, f.artifactCall(f.client.DeleteModel, "delete-active"), rejected, "kubernetes_workload_exists")
	if f.api.callsOf("POST/jobs") != previous {
		t.Fatal("deletion started a worker while the claim was in use")
	}
	assertResult(t, f.stopCall("stop-for-delete", active), inProgress, "")
	assertResult(t, f.stopCall("stop-for-delete", active), success, "")

	f.api.mutate(func() { f.api.drop["POST/jobs"] = true })
	assertResult(t, f.artifactCall(f.client.DeleteModel, "delete-model"), uncertain, "kubernetes_create_outcome_uncertain")
	f.restart()
	assertResult(t, f.artifactCall(f.client.DeleteModel, "delete-model"), inProgress, "")
	f.api.completeJob()
	assertResult(t, f.artifactCall(f.client.DeleteModel, "delete-model"), inProgress, "")
	assertResult(t, f.artifactCall(f.client.DeleteModel, "delete-model"), success, "")
	assertResult(t, f.artifactCall(f.client.DeleteModel, "delete-model"), success, "")
	if f.api.callsOf("POST/jobs") != previous+1 || f.api.callsOf("DELETE/persistentvolumeclaims") != 0 {
		t.Fatal("deletion duplicated the worker or removed a claim")
	}
}

func TestKubernetesLifecycle(t *testing.T) {
	f := newTestDriver(t, false)
	ctx, cancel := f.ctx()
	defer cancel()

	if view := f.observe(); view.GetState() != inactive {
		t.Fatalf("expected idle installation, got %v", view)
	}
	unauthorized := metadata.NewOutgoingContext(ctx, metadata.Pairs("authorization", "Bearer "+strings.Repeat("b", 64)))
	if _, err := f.client.Observe(unauthorized, &pb.ObserveRequest{InstallationId: fixtureInstall}); status.Code(err) != codes.Unauthenticated {
		t.Fatalf("wrong bearer accepted: %v", err)
	}
	if _, err := f.client.Observe(ctx, &pb.ObserveRequest{InstallationId: "different"}); status.Code(err) != codes.NotFound {
		t.Fatalf("different installation accepted: %v", err)
	}

	assertResult(t, f.profileCall(f.client.CheckProfile, "check-a", "profile-a"), success, "")
	if f.api.callsOf("POST/deployments") != 0 || f.api.callsOf("POST/jobs") != 0 {
		t.Fatal("preflight changed the installation")
	}
	wrong, err := f.client.Activate(ctx, &pb.ProfileRequest{Operation: operationFor(ctx, "wrong"),
		Profile: &pb.ProfileRef{Id: "profile-a", PlanSha256: strings.Repeat("c", 64)}})
	if err != nil {
		t.Fatal(err)
	}
	assertResult(t, wrong, rejected, "profile_unapproved")
	assertResult(t, f.profileCall(f.client.Activate, "check-a", "profile-a"), rejected, "operation_conflict")

	f.importModel()
	assertResult(t, f.artifactCall(f.client.Verify, "verify-model"), inProgress, "")
	f.api.completeJob()
	assertResult(t, f.artifactCall(f.client.Verify, "verify-model"), inProgress, "")
	assertResult(t, f.artifactCall(f.client.Verify, "verify-model"), success, "")

	assertResult(t, f.profileCall(f.client.Activate, "activate-a", "profile-a"), inProgress, "")
	f.api.completeJob()
	assertResult(t, f.profileCall(f.client.Activate, "activate-a", "profile-a"), inProgress, "")
	f.api.mutate(func() { f.api.drop["POST/deployments"] = true })
	assertResult(t, f.profileCall(f.client.Activate, "activate-a", "profile-a"), uncertain, "kubernetes_create_outcome_uncertain")
	f.restart()
	adopted := f.profileCall(f.client.Activate, "activate-a", "profile-a")
	assertResult(t, adopted, success, "")
	a := adopted.GetObserved().GetWorkload()
	if a.GetActivationOperationId() != "activate-a" || a.GetProfile().GetId() != "profile-a" || a.GetId() == "" ||
		f.api.callsOf("POST/deployments") != 1 {
		t.Fatalf("lost create did not reconcile one workload: %v", adopted)
	}
	bad := &pb.WorkloadIdentity{Id: "replaced", Profile: a.Profile, ActivationOperationId: a.ActivationOperationId}
	assertResult(t, f.stopCall("wrong-stop", bad), rejected, "kubernetes_workload_identity_mismatch")
	f.api.mutate(func() { f.api.replicasUnavailable = true })
	assertResult(t, f.stopCall("stop-a", a), uncertain, "kubernetes_api_unavailable")
	f.restart()
	if f.observe().GetState() != stopping || f.api.callsOf("DELETE/deployments") != 0 {
		t.Fatal("a durable stop intent was reported as ready before deletion")
	}
	f.api.mutate(func() { f.api.replicasUnavailable = false })

	// Lose the reply after Kubernetes sets the foreground deletion fields.
	f.api.mutate(func() { f.api.drop["DELETE/deployments"] = true; f.api.foregroundPending = true })
	assertResult(t, f.stopCall("stop-a", a), uncertain, "kubernetes_delete_outcome_uncertain")
	f.restart()
	if f.observe().GetState() != stopping {
		t.Fatal("lost delete reply released the deployment fence")
	}
	assertResult(t, f.stopCall("stop-a", a), inProgress, "kubernetes_deletion_pending")
	// Even after its controller is gone, a Pod mounting the claim fences launch.
	f.api.mutate(func() {
		delete(f.api.objects, "deployments/"+fixtureDeployment)
		delete(f.api.objects, "replicasets/"+fixtureDeployment+"-rs")
		delete(f.api.objects, "endpointslices/"+fixtureDeployment+"-slice")
		f.api.foregroundPending = false
	})
	assertResult(t, f.stopCall("stop-a", a), inProgress, "kubernetes_deletion_pending")
	assertResult(t, f.profileCall(f.client.Activate, "activate-b", "profile-b"), rejected, "kubernetes_workload_exists")
	f.api.mutate(func() {
		delete(f.api.objects, "pods/"+fixtureDeployment+"-pod")
	})
	assertResult(t, f.stopCall("stop-a", a), success, "")
	if f.api.callsOf("DELETE/deployments") != 1 {
		t.Fatal("lost delete was repeated after the original UID disappeared")
	}

	b := f.activateToReady("activate-b", "profile-b")
	if b.Id == a.Id || f.api.callsOf("POST/deployments") != 2 {
		t.Fatalf("switch did not replace the old workload exactly once: A=%v B=%v", a, b)
	}
	assertResult(t, f.stopCall("stop-b", b), inProgress, "")
	assertResult(t, f.stopCall("stop-b", b), success, "")
	assertResult(t, f.stopCall("stop-b", b), success, "")
	assertResult(t, f.profileCall(f.client.Activate, "activate-b", "profile-b"), success, "")
	if f.api.callsOf("POST/deployments") != 2 || f.api.callsOf("DELETE/deployments") != 2 || f.observe().GetState() != inactive {
		t.Fatal("retry recreated a retired workload")
	}
}

func TestKubernetesReplacementIsFenced(t *testing.T) {
	f := newTestDriver(t, false)
	a := f.activateToReady("activate-a", "profile-a")
	f.api.mutate(func() {
		f.api.objects["deployments/"+fixtureDeployment].SetAnnotations(
			map[string]string{"deployment.kubernetes.io/revision": "2"},
		)
	})
	if view := f.observe(); view.GetState() != ownershipLost || view.GetWorkload() != nil {
		t.Fatalf("unapproved Deployment revision accepted: %v", view)
	}
	f.api.mutate(func() {
		f.api.objects["deployments/"+fixtureDeployment].SetAnnotations(
			map[string]string{"deployment.kubernetes.io/revision": "1"},
		)
	})
	f.api.mutate(func() { f.api.objects["services/"+fixtureDeployment].SetUID("different-service") })
	if view := f.observe(); view.GetState() != ownershipLost || view.GetWorkload() != nil {
		t.Fatalf("replaced Service accepted: %v", view)
	}
	f.api.mutate(func() {
		f.api.objects["services/"+fixtureDeployment].SetUID("service-1")
		slice := f.api.objects["endpointslices/"+fixtureDeployment+"-slice"]
		endpoint := slice.Object["endpoints"].([]any)[0].(map[string]any)
		unstructured.SetNestedField(endpoint, "replaced-pod", "targetRef", "uid")
	})
	if view := f.observe(); view.GetState() != ownershipLost || view.GetWorkload() != nil {
		t.Fatalf("replaced endpoint accepted: %v", view)
	}
	f.api.mutate(func() {
		obj := f.api.objects["deployments/"+fixtureDeployment]
		obj.SetUID("replacement-with-same-spec-and-marker")
	})
	f.restart()
	if view := f.observe(); view.GetState() != ownershipLost || view.GetWorkload() != nil {
		t.Fatalf("replaced Deployment adopted: %v", view)
	}
	assertResult(t, f.stopCall("stop-a", a), uncertain, "kubernetes_ownership_changed")
	if f.api.callsOf("DELETE/deployments") != 0 {
		t.Fatal("the driver attempted to delete a replacement")
	}
}

func TestKubernetesWorkerCancellation(t *testing.T) {
	f := newTestDriver(t, false)
	cancelImport := func(id, target string) *pb.OperationResult {
		ctx, end := f.ctx()
		defer end()
		p := f.driver.plans["profile-a"]
		out, err := f.client.CancelImport(ctx, &pb.CancelImportRequest{Operation: operationFor(ctx, id), ImportOperationId: target,
			Model: &pb.RevisionRef{Id: p.model.Id, Revision: p.model.Revision}, ModelSha256: p.modelDigest})
		if err != nil {
			t.Fatal(err)
		}
		return out
	}
	assertResult(t, cancelImport("cancel-before", "before"), cancelled, "host_import_cancelled")
	assertResult(t, f.artifactCall(f.client.Import, "before"), cancelled, "host_import_cancelled")
	if f.api.callsOf("POST/jobs") != 0 {
		t.Fatal("a cancelled import created a worker")
	}

	f.api.mutate(func() { f.api.drop["POST/jobs"] = true })
	assertResult(t, f.artifactCall(f.client.Import, "active"), uncertain, "kubernetes_create_outcome_uncertain")
	f.restart()
	assertResult(t, f.artifactCall(f.client.Import, "active"), inProgress, "")
	if f.api.callsOf("POST/jobs") != 1 {
		t.Fatal("a lost worker create started another Job")
	}
	f.api.mutate(func() { f.api.drop["DELETE/jobs"] = true; f.api.stuckPod = true })
	assertResult(t, cancelImport("cancel-active", "active"), uncertain, "kubernetes_delete_outcome_uncertain")
	f.restart()
	assertResult(t, cancelImport("cancel-active", "active"), inProgress, "")
	f.api.mutate(func() { delete(f.api.objects, "pods/"+fixtureJob+"-pod"); f.api.stuckPod = false })
	assertResult(t, cancelImport("cancel-active", "active"), cancelled, "host_import_cancelled")
	assertResult(t, f.artifactCall(f.client.Import, "active"), cancelled, "host_import_cancelled")
	if f.api.callsOf("DELETE/jobs") != 1 || f.api.callsOf("POST/jobs") != 1 {
		t.Fatal("cancel retry duplicated a worker mutation")
	}

	assertResult(t, f.artifactCall(f.client.Import, "published"), inProgress, "")
	f.api.completeJob()
	assertResult(t, cancelImport("cancel-published", "published"), inProgress, "")
	assertResult(t, cancelImport("cancel-published", "published"), success, "import_already_published")
	assertResult(t, f.artifactCall(f.client.Import, "published"), success, "")
}

func TestKubernetesProvisionedClaimRecovery(t *testing.T) {
	f := newTestDriver(t, true)
	assertResult(t, f.profileCall(f.client.CheckProfile, "check", "profile-a"), success, "")
	if f.api.callsOf("POST/persistentvolumeclaims") != 0 {
		t.Fatal("preflight created a claim")
	}
	f.api.mutate(func() { f.api.drop["POST/persistentvolumeclaims"] = true })
	assertResult(t, f.artifactCall(f.client.Import, "work"), uncertain, "kubernetes_create_outcome_uncertain")
	f.restart()
	assertResult(t, f.artifactCall(f.client.Import, "work"), inProgress, "")
	f.api.completeJob()
	assertResult(t, f.artifactCall(f.client.Import, "work"), inProgress, "")
	assertResult(t, f.artifactCall(f.client.Import, "work"), success, "")
	if f.api.callsOf("POST/persistentvolumeclaims") != 1 {
		t.Fatal("lost create duplicated claim provisioning")
	}
	f.api.mutate(func() { f.api.objects["persistentvolumeclaims/models"].SetUID("replacement-claim") })
	assertResult(t, f.profileCall(f.client.CheckProfile, "check", "profile-a"), uncertain, "kubernetes_ownership_changed")
}

func TestKubernetesAbsentAfterAmbiguousCreateRemainsFenced(t *testing.T) {
	f := newTestDriver(t, false)
	assertResult(t, f.profileCall(f.client.Activate, "activation", "profile-a"), inProgress, "")
	f.api.completeJob()
	assertResult(t, f.profileCall(f.client.Activate, "activation", "profile-a"), inProgress, "")
	f.api.mutate(func() { f.api.dropBefore["POST/deployments"] = true })
	assertResult(t, f.profileCall(f.client.Activate, "activation", "profile-a"), uncertain, "kubernetes_create_outcome_uncertain")
	f.restart()
	assertResult(t, f.profileCall(f.client.Activate, "activation", "profile-a"), uncertain, "kubernetes_recorded_object_missing")
	assertResult(t, f.profileCall(f.client.Activate, "independent", "profile-b"), uncertain, "kubernetes_recorded_object_missing")
	if f.api.callsOf("POST/deployments") != 1 || f.observe().GetState() != ownershipLost {
		t.Fatal("ambiguous absence released the create intent")
	}
}

func TestKubernetesReadsRotatedAPIToken(t *testing.T) {
	f := newTestDriver(t, false)
	if f.observe().GetState() != inactive {
		t.Fatal("initial token failed")
	}
	f.api.mutate(func() { f.api.token = "fixture.rotated.token" })
	writeFixture(t, f.driver.config.TokenPath, []byte("fixture.rotated.token"))
	if f.observe().GetState() != inactive {
		t.Fatal("rotated token was not read")
	}
}

func TestKubernetesRuntimeConfigRecovery(t *testing.T) {
	f := newTestDriver(t, false)
	assertResult(t, f.profileCall(f.client.Activate, "strata", "profile-strata"), inProgress, "")
	f.api.completeJob()
	assertResult(t, f.profileCall(f.client.Activate, "strata", "profile-strata"), inProgress, "")
	f.api.mutate(func() { f.api.drop["POST/configmaps"] = true })
	assertResult(t, f.profileCall(f.client.Activate, "strata", "profile-strata"), uncertain, "kubernetes_create_outcome_uncertain")
	if f.api.callsOf("POST/deployments") != 0 {
		t.Fatal("created the inference workload before confirming its runtime config")
	}
	f.restart()
	activated := f.profileCall(f.client.Activate, "strata", "profile-strata")
	assertResult(t, activated, success, "")
	a := activated.GetObserved().GetWorkload()
	if f.api.callsOf("POST/configmaps") != 1 || f.api.callsOf("POST/deployments") != 1 || a.GetId() == "" {
		t.Fatal("did not recover the runtime config exactly once")
	}
	assertResult(t, f.stopCall("strata-stop", a), inProgress, "")
	f.api.mutate(func() { f.api.drop["DELETE/configmaps"] = true })
	assertResult(t, f.stopCall("strata-stop", a), uncertain, "kubernetes_delete_outcome_uncertain")
	f.restart()
	view := f.observe()
	if view.GetState() != stopping || view.GetWorkload().GetId() != a.GetId() {
		t.Fatal("lost the stopping workload identity before runtime config retirement")
	}
	assertResult(t, f.stopCall("strata-stop", a), success, "")
	if f.api.callsOf("DELETE/configmaps") != 1 || f.observe().GetState() != inactive {
		t.Fatal("runtime config retirement did not reconcile")
	}
}
