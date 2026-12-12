// Package podman implements the v1 lifecycle on a dedicated rootless Libpod socket.
package podman

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net/http"
	"os"
	"regexp"
	"time"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

const (
	success     = pb.OperationOutcome_OPERATION_OUTCOME_SUCCEEDED
	rejected    = pb.OperationOutcome_OPERATION_OUTCOME_REJECTED
	uncertain   = pb.OperationOutcome_OPERATION_OUTCOME_UNCERTAIN
	inProgress  = pb.OperationOutcome_OPERATION_OUTCOME_IN_PROGRESS
	cancelled   = pb.OperationOutcome_OPERATION_OUTCOME_CANCELLED
	inactive    = pb.InstallationState_INSTALLATION_STATE_INACTIVE
	starting    = pb.InstallationState_INSTALLATION_STATE_STARTING
	ready       = pb.InstallationState_INSTALLATION_STATE_READY
	stopping    = pb.InstallationState_INSTALLATION_STATE_STOPPING
	failed      = pb.InstallationState_INSTALLATION_STATE_FAILED
	unknown     = pb.InstallationState_INSTALLATION_STATE_OWNERSHIP_UNCERTAIN
	unavailable = pb.InstallationState_INSTALLATION_STATE_UNAVAILABLE
)

var operationPattern = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$`)

type Driver struct {
	pb.UnimplementedPlatformDriverServer
	config        config
	plans         map[string]*plan
	journal       journal
	engine        engine
	provider      *http.Client
	driverToken   string
	workerPath    string
	activeImport  *runningImport
	verifications int
	operatorPlans []json.RawMessage
	runtimePlans  []json.RawMessage
	hubRuntime    *plan
	hubRuntimes   map[string]bool
	// Platform calls and journal transitions use one lock. A blocked caller
	// can still cancel without waiting for the in-flight operation.
	lock          chan struct{}
	verifiedNonce string
	meminfo       func() ([]byte, error)
}

func Open(path, driverToken string) (*Driver, error) {
	c, plans, token, err := loadConfig(path)
	if err != nil {
		return nil, err
	}
	if driverToken == token {
		return nil, errors.New("driver and provider credentials must be distinct")
	}
	if st, err := os.Lstat(c.Socket); err != nil || st.Mode()&os.ModeSocket == 0 {
		return nil, errors.New("configured Podman socket is not a Unix socket")
	}
	j, err := openJournal(c.Journal)
	if err != nil {
		return nil, err
	}
	driver := &Driver{
		config: c, plans: plans, journal: j, driverToken: driverToken, engine: newEngine(c.Socket),
		workerPath: "/strix-manager",
		provider:   &http.Client{Transport: &http.Transport{}, CheckRedirect: noRedirect, Timeout: 2 * time.Second},
		lock:       make(chan struct{}, 1), meminfo: hostMemInfo,
	}
	if err := driver.loadOperatorPlans(); err != nil {
		_ = driver.Close()
		return nil, err
	}
	if err := driver.loadRuntimePlans(); err != nil {
		_ = driver.Close()
		return nil, err
	}
	return driver, nil
}

func (d *Driver) Close() error {
	d.engine.http.CloseIdleConnections()
	d.provider.CloseIdleConnections()
	return d.journal.lock.Close()
}

func (d *Driver) acquire(ctx context.Context) error {
	select {
	case d.lock <- struct{}{}:
		if err := ctx.Err(); err != nil {
			d.release()
			return status.FromContextError(err).Err()
		}
		return nil
	case <-ctx.Done():
		return status.FromContextError(ctx.Err()).Err()
	}
}

func (d *Driver) release() { <-d.lock }

const operationTimeout = 30 * time.Minute

func (d *Driver) operationContext(ctx context.Context, op *pb.Operation, timeout time.Duration) (context.Context, context.CancelFunc, error) {
	if op == nil || !operationPattern.MatchString(op.GetId()) || op.GetDeadlineUnixMillis() <= 0 {
		return nil, nil, status.Error(codes.InvalidArgument, "operation ID and deadline required")
	}
	if op.GetInstallationId() != d.config.Installation {
		return nil, nil, status.Error(codes.NotFound, "unknown installation")
	}
	if _, ok := ctx.Deadline(); !ok {
		return nil, nil, status.Error(codes.InvalidArgument, "gRPC deadline required")
	}
	deadline := minTime(time.UnixMilli(op.GetDeadlineUnixMillis()), time.Now().Add(timeout))
	ctx, cancel := context.WithDeadline(ctx, deadline)
	return ctx, cancel, nil
}

func minTime(a, b time.Time) time.Time {
	if a.Before(b) {
		return a
	}
	return b
}

func (d *Driver) authorize(r *pb.ProfileRef) *plan {
	p := d.plans[r.GetId()]
	if p == nil || p.digest != r.GetPlanSha256() {
		return nil
	}
	return p
}

func (d *Driver) IsProfileApproved(ctx context.Context, request *pb.ProfileApprovalRequest) (*pb.ProfileApproval, error) {
	if request.GetInstallationId() != d.config.Installation {
		return nil, status.Error(codes.NotFound, "unknown installation")
	}
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	return &pb.ProfileApproval{Approved: d.authorize(request.GetProfile()) != nil}, nil
}

func (d *Driver) ReadProfileMemory(ctx context.Context, request *pb.ProfileApprovalRequest) (*pb.ProfileMemory, error) {
	if request.GetInstallationId() != d.config.Installation {
		return nil, status.Error(codes.NotFound, "unknown installation")
	}
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	if d.authorize(request.GetProfile()) == nil {
		return nil, status.Error(codes.FailedPrecondition, "profile_unapproved")
	}
	total, available := d.readMemory()
	return &pb.ProfileMemory{Profile: request.GetProfile(), HostCapacityBytes: total, HostAvailableBytes: available,
		RuntimeOverheadBytes: d.config.Overhead, HostReserveBytes: d.config.Reserve}, nil
}

type state struct {
	current    *current
	plan       *plan
	storedSpec spec
	status     pb.InstallationState
	reason     string
}

func report(kind pb.InstallationState, reason string) state {
	return state{status: kind, reason: reason}
}

func (d *Driver) reconcile(ctx context.Context) state {
	var c current
	exists, err := d.journal.read(currentFile, &c)
	if err != nil {
		return report(unknown, "podman_journal_invalid")
	}
	if !d.engine.rootless(ctx) {
		return report(unavailable, "podman_rootless_unavailable")
	}
	inventory, err := d.engine.inventory(ctx)
	if err != nil {
		return report(unavailable, "podman_inventory_unavailable")
	}
	found, unique := candidate(inventory, d.config.Installation)
	if !unique || (!exists && found != "") {
		return report(unknown, "podman_unrecorded_or_multiple_workloads")
	}
	if !exists {
		return report(inactive, "")
	}
	p := d.plans[c.Profile]
	if c.Version != 1 || c.Socket != d.config.Socket || c.Installation != d.config.Installation ||
		p == nil || c.PlanDigest != p.digest || !digestPattern.MatchString(c.Nonce) ||
		!operationPattern.MatchString(c.ActivateID) ||
		(c.ContainerID != "" && !digestPattern.MatchString(c.ContainerID)) ||
		(c.StopID != "" && (!operationPattern.MatchString(c.StopID) || c.StopID == c.ActivateID || c.ContainerID == "")) {
		return report(unknown, "podman_journal_mismatch")
	}
	want, err := d.config.launchSpec(p, c.Nonce)
	if err != nil {
		return report(unavailable, "podman_launch_spec_unavailable")
	}
	raw, err := json.Marshal(want)
	if err != nil || hash(raw) != c.SpecDigest {
		return report(unknown, "podman_launch_spec_changed")
	}
	if found == "" {
		// A recorded full ID can be retired only after both lookups confirm
		// absence. A lost create without an assigned ID remains fenced.
		if c.ContainerID != "" {
			old, err := d.engine.inspect(ctx, c.ContainerID)
			if err != nil {
				return report(unavailable, "podman_inspection_unavailable")
			}
			if old != nil {
				return report(unknown, "podman_workload_identity_mismatch")
			}
			if c.StopID != "" {
				if d.finishStop(&c) != nil {
					return report(unknown, "podman_stop_unresolved")
				}
				return report(inactive, "")
			}
			if d.retireActivation(&c) != nil || d.journal.clearCurrent() != nil {
				return report(unknown, "podman_journal_write_failed")
			}
			return report(inactive, "podman_workload_disappeared")
		}
		return report(unknown, "podman_recorded_workload_missing")
	}
	if c.ContainerID != "" && c.ContainerID != found {
		return report(unknown, "podman_workload_identity_mismatch")
	}
	if !d.engine.checkNetwork(ctx, d.config.PrivateNetwork) {
		return report(unknown, "podman_network_changed")
	}
	have, err := d.engine.inspect(ctx, found)
	if err != nil {
		return report(unavailable, "podman_inspection_unavailable")
	}
	if !have.matches(found, want, d.config.PrivateNetwork) {
		return report(unknown, "podman_workload_identity_mismatch")
	}
	if d.verifiedNonce != c.Nonce {
		if err := d.config.verifyFiles(ctx, p); err != nil {
			return report(unknown, "artifact_verification_failed")
		}
		d.verifiedNonce = c.Nonce
	}
	if c.ContainerID == "" {
		c.ContainerID = found
		if err := d.journal.write(currentFile, &c); err != nil {
			return report(unknown, "podman_journal_write_failed")
		}
	}
	view := state{current: &c, plan: p, storedSpec: want}
	switch {
	case c.StopID != "":
		view.status = stopping
	case *have.State.Running && have.State.Status == "running":
		// The provider protocol must still prove health and exact model alias.
		view.status = ready
	case !*have.State.Running && (have.State.Status == "created" || have.State.Status == "configured"):
		view.status = starting
		view.reason = "podman_workload_created"
	case !*have.State.Running && (have.State.Status == "exited" || have.State.Status == "stopped"):
		view.status = failed
		view.reason = "podman_workload_stopped"
	default:
		return report(unknown, "podman_workload_state_unknown")
	}
	return view
}

func (d *Driver) readMemory() (*uint64, *uint64) {
	data, err := d.meminfo()
	if err != nil {
		return nil, nil
	}
	return memoryInfo(data)
}

func (d *Driver) observe(ctx context.Context, s state) *pb.Observation {
	total, headroom := d.readMemory()
	o := &pb.Observation{InstallationId: d.config.Installation, State: s.status,
		ReasonCode: s.reason, HostCapacityBytes: total, HostAvailableBytes: headroom}
	if s.current != nil {
		o.Workload = s.current.identity()
	}
	if s.status == ready {
		code := d.probe(ctx, s.plan)
		if code == "provider_identity_mismatch" {
			o.State, o.ReasonCode = failed, code
		} else if code != "" {
			o.State, o.ReasonCode = starting, code
		} else {
			id := s.current.ContainerID
			after, err := d.engine.inspect(ctx, id)
			if err != nil || !after.matches(id, s.storedSpec, d.config.PrivateNetwork) ||
				!*after.State.Running || after.State.Status != "running" {
				o.State, o.ReasonCode, o.Workload = unknown, "podman_workload_changed_during_probe", nil
			}
		}
	}
	return o
}

func (c *current) identity() *pb.WorkloadIdentity {
	return &pb.WorkloadIdentity{Id: c.ContainerID, ActivationOperationId: c.ActivateID,
		Profile: &pb.ProfileRef{Id: c.Profile, PlanSha256: c.PlanDigest}}
}

func (d *Driver) Observe(ctx context.Context, req *pb.ObserveRequest) (*pb.Observation, error) {
	if req.GetInstallationId() != d.config.Installation {
		return nil, status.Error(codes.NotFound, "unknown installation")
	}
	ctx, cancel := context.WithTimeout(ctx, 1220*time.Second)
	defer cancel()
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	s := d.reconcile(ctx)
	view := d.observe(ctx, s)
	if view.State == ready {
		counters := d.providerMetrics(ctx, s.plan.Runtime.Adapter)
		view.ActiveRequests, view.QueuedRequests = counters[0], counters[1]
		view.PromptTokens, view.DecodedTokens = counters[2], counters[3]
	}
	return view, nil
}

func result(id string, outcome pb.OperationOutcome, reason string, observed *pb.Observation) *pb.OperationResult {
	return &pb.OperationResult{OperationId: id, Outcome: outcome, ReasonCode: reason, Observed: observed}
}

func (d *Driver) CheckProfile(ctx context.Context, req *pb.ProfileRequest) (*pb.OperationResult, error) {
	ctx, cancel, err := d.operationContext(ctx, req.GetOperation(), operationTimeout)
	if err != nil {
		return nil, err
	}
	defer cancel()
	checked, image, err := d.checkProfile(ctx, req)
	if err != nil || image == "" {
		return checked, err
	}
	// Pull before draining the old workload, without holding the lifecycle
	// lock. The approved plan is immutable and its digest is rechecked below.
	if !d.engine.pullImage(ctx, image) {
		return checked, nil
	}
	checked, _, err = d.checkProfile(ctx, req)
	return checked, err
}

func (d *Driver) checkProfile(ctx context.Context, req *pb.ProfileRequest) (*pb.OperationResult, string, error) {
	if err := d.acquire(ctx); err != nil {
		return nil, "", err
	}
	defer d.release()
	id := req.GetOperation().GetId()
	p := d.authorize(req.GetProfile())
	if p == nil {
		return result(id, rejected, "profile_unapproved", nil), "", nil
	}
	if reason := d.recordCheck(id, p); reason != "" {
		outcome := uncertain
		if reason == "operation_conflict" {
			outcome = rejected
		}
		return result(id, outcome, reason, nil), "", nil
	}
	if p.required == 0 {
		return result(id, rejected, "memory_estimate_unavailable", nil), "", nil
	}
	total, _ := d.readMemory()
	if total == nil || *total == 0 {
		return result(id, rejected, "memory_info_unavailable", nil), "", nil
	}
	if *total < p.required {
		return result(id, rejected, "insufficient_memory_capacity", nil), "", nil
	}
	s := d.reconcile(ctx)
	if s.status == unknown || s.status == unavailable {
		return result(id, uncertain, s.reason, d.observe(ctx, s)), "", nil
	}
	why := d.preflight(ctx, p)
	if why != "" {
		var image string
		if why == "podman_image_unavailable" {
			image = p.Runtime.Image
		}
		return result(id, rejected, why, d.observe(ctx, s)), image, nil
	}
	return result(id, success, "", d.observe(ctx, s)), "", nil
}

// Keep the check's immutable target bound to its job step. Each attempt
// evaluates fresh host memory instead of reusing an earlier decision.
func (d *Driver) recordCheck(id string, p *plan) string {
	prior, err := d.journal.receiptFor(id)
	if err != nil {
		return "podman_journal_invalid"
	}
	if prior != nil {
		if prior.Method != "check" || prior.Profile != p.Profile.ID || prior.PlanDigest != p.digest {
			return "operation_conflict"
		}
		return ""
	}
	var c current
	exists, err := d.journal.read(currentFile, &c)
	if err != nil {
		return "podman_journal_invalid"
	}
	if exists && (id == c.ActivateID || id == c.StopID) {
		return "operation_conflict"
	}
	value := receipt{Operation: id, Method: "check", Profile: p.Profile.ID, PlanDigest: p.digest, Outcome: inProgress}
	if err := d.journal.write(receiptFile(id), &value); err != nil {
		return "podman_journal_write_failed"
	}
	return ""
}

func (d *Driver) preflight(ctx context.Context, p *plan) string {
	if token, err := servingToken(d.config.ServingCredential); err != nil || token == d.driverToken {
		return "invalid_provider_credential"
	}
	if _, err := d.config.launchSpec(p, ""); err != nil {
		return "podman_launch_spec_unavailable"
	}
	if !d.engine.checkNetwork(ctx, d.config.PrivateNetwork) {
		return "podman_network_changed"
	}
	if err := d.config.verifyFiles(ctx, p); err != nil {
		return "artifact_verification_failed"
	}
	if !d.engine.hasImage(ctx, p.Runtime.Image) {
		return "podman_image_unavailable"
	}
	return ""
}

func (d *Driver) Activate(ctx context.Context, req *pb.ProfileRequest) (*pb.OperationResult, error) {
	ctx, cancel, err := d.operationContext(ctx, req.GetOperation(), operationTimeout)
	if err != nil {
		return nil, err
	}
	defer cancel()
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	op := req.GetOperation().GetId()
	p := d.authorize(req.GetProfile())
	if p == nil {
		return result(op, rejected, "profile_unapproved", nil), nil
	}

	s := d.reconcile(ctx)
	prior, err := d.journal.receiptFor(op)
	if err != nil {
		return result(op, uncertain, "podman_journal_invalid", nil), nil
	}
	if prior != nil {
		if prior.Method != "activate" || prior.Profile != p.Profile.ID || prior.PlanDigest != p.digest {
			return result(op, rejected, "operation_conflict", nil), nil
		}
		return result(op, prior.Outcome, prior.Reason, d.observe(ctx, s)), nil
	}
	if s.status == unknown || s.status == unavailable {
		return result(op, uncertain, s.reason, d.observe(ctx, s)), nil
	}
	if s.current != nil && (s.current.ActivateID != op || s.current.StopID != "") {
		return result(op, rejected, "podman_workload_exists", d.observe(ctx, s)), nil
	}
	if s.current != nil && s.current.PlanDigest != p.digest {
		return result(op, rejected, "operation_conflict", nil), nil
	}
	if s.status == inactive {
		s, err = d.create(ctx, op, p)
		if err != nil {
			outcome, why := uncertain, s.reason
			if why == "" {
				outcome, why = rejected, err.Error()
			}
			return result(op, outcome, why, d.observe(ctx, s)), nil
		}
	}
	if s.status == starting {
		// Recheck immediately before start, including recovered creates.
		if why := d.headroom(p); why != "" {
			return result(op, rejected, why, d.observe(ctx, s)), nil
		}
		if !d.engine.start(ctx, s.current.ContainerID) {
			return result(op, uncertain, "podman_start_outcome_uncertain", d.observe(ctx, d.reconcile(ctx))), nil
		}
		s = d.reconcile(ctx)
	}
	o := d.observe(ctx, s)
	if o.State == ready {
		c := s.current
		if err := d.saveActivation(c, success, ""); err != nil {
			return result(op, uncertain, "podman_journal_write_failed", o), nil
		}
		return result(op, success, "", o), nil
	}
	switch o.State {
	case starting:
		return result(op, inProgress, o.ReasonCode, o), nil
	case failed:
		return result(op, rejected, o.ReasonCode, o), nil
	default:
		return result(op, uncertain, o.ReasonCode, o), nil
	}
}

func (d *Driver) headroom(p *plan) string {
	if p.required == 0 {
		return "memory_estimate_unavailable"
	}
	_, space := d.readMemory()
	if space == nil {
		return "memory_info_unavailable"
	}
	if *space < p.required {
		return "insufficient_memory_headroom"
	}
	return ""
}

func (d *Driver) create(ctx context.Context, op string, p *plan) (state, error) {
	clear := report(inactive, "")
	if why := d.preflight(ctx, p); why != "" {
		return clear, errors.New(why)
	}
	if why := d.headroom(p); why != "" {
		return clear, errors.New(why)
	}
	nonce := make([]byte, 32)
	if _, err := rand.Read(nonce); err != nil {
		return report(unknown, "podman_journal_write_failed"), err
	}
	c := current{Version: 1, Installation: d.config.Installation, Socket: d.config.Socket,
		Profile: p.Profile.ID, PlanDigest: p.digest, ActivateID: op, Nonce: hex.EncodeToString(nonce)}
	s, err := d.config.launchSpec(p, c.Nonce)
	if err != nil {
		return clear, errors.New("podman_launch_spec_unavailable")
	}
	raw, err := json.Marshal(s)
	if err != nil {
		return clear, errors.New("podman_launch_spec_unavailable")
	}
	c.SpecDigest = hash(raw)
	if err := d.journal.write(currentFile, &c); err != nil {
		return report(unknown, "podman_journal_write_failed"), err
	}
	d.verifiedNonce = c.Nonce
	id, err := d.engine.create(ctx, s)
	if err != nil {
		return report(unknown, "podman_create_outcome_uncertain"), err
	}
	have, err := d.engine.inspect(ctx, id)
	if err != nil || !have.matches(id, s, d.config.PrivateNetwork) {
		return report(unknown, "podman_workload_identity_mismatch"), errors.New("created workload cannot be verified")
	}
	c.ContainerID = id
	if err := d.journal.write(currentFile, &c); err != nil {
		return report(unknown, "podman_journal_write_failed"), err
	}
	resolved := d.reconcile(ctx)
	if resolved.current == nil || resolved.current.ContainerID != id {
		if resolved.reason == "" {
			resolved.reason = "podman_create_outcome_uncertain"
		}
		return resolved, errors.New("created workload cannot be reconciled")
	}
	return resolved, nil
}

func (d *Driver) saveActivation(c *current, outcome pb.OperationOutcome, reason string) error {
	rec := receipt{Operation: c.ActivateID, Method: "activate", Profile: c.Profile, PlanDigest: c.PlanDigest,
		Container: c.ContainerID, Activation: c.ActivateID, Outcome: outcome, Reason: reason}
	return d.journal.write(receiptFile(rec.Operation), &rec)
}

func (d *Driver) retireActivation(c *current) error {
	activation, err := d.journal.receiptFor(c.ActivateID)
	if err != nil {
		return err
	}
	if activation == nil {
		return d.saveActivation(c, rejected, "activation_retired")
	}
	if activation.Method != "activate" || !activation.matches(c) {
		return errors.New("activation receipt does not match the owned workload")
	}
	return nil
}

func (d *Driver) finishStop(c *current) error {
	if err := d.retireActivation(c); err != nil {
		return err
	}
	rec := receipt{Operation: c.StopID, Method: "stop", Profile: c.Profile, PlanDigest: c.PlanDigest,
		Container: c.ContainerID, Activation: c.ActivateID, Outcome: success}
	if prior, err := d.journal.receiptFor(c.StopID); err != nil || (prior != nil && *prior != rec) {
		return errors.New("stop receipt does not match the owned workload")
	}
	if err := d.journal.write(receiptFile(rec.Operation), &rec); err != nil {
		return err
	}
	return d.journal.clearCurrent()
}

func (d *Driver) Stop(ctx context.Context, req *pb.StopRequest) (*pb.OperationResult, error) {
	ctx, cancel, err := d.operationContext(ctx, req.GetOperation(), operationTimeout)
	if err != nil {
		return nil, err
	}
	defer cancel()
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	op := req.GetOperation().GetId()
	want := req.GetExpectedWorkload()
	wantProfile := want.GetProfile()
	if !digestPattern.MatchString(want.GetId()) || !idPattern.MatchString(wantProfile.GetId()) ||
		!digestPattern.MatchString(wantProfile.GetPlanSha256()) || !operationPattern.MatchString(want.GetActivationOperationId()) {
		return result(op, rejected, "invalid_expected_workload", nil), nil
	}
	s := d.reconcile(ctx)
	prior, err := d.journal.receiptFor(op)
	if err != nil {
		return result(op, uncertain, "podman_journal_invalid", nil), nil
	}
	if prior != nil {
		if prior.Method != "stop" || prior.Container != want.Id || prior.Activation != want.ActivationOperationId ||
			prior.Profile != wantProfile.Id || prior.PlanDigest != wantProfile.PlanSha256 {
			return result(op, rejected, "operation_conflict", nil), nil
		}
		return result(op, prior.Outcome, prior.Reason, d.observe(ctx, s)), nil
	}
	if s.status == unknown || s.status == unavailable {
		return result(op, uncertain, s.reason, d.observe(ctx, s)), nil
	}
	c := s.current
	if c == nil || c.ContainerID != want.Id || c.ActivateID != want.ActivationOperationId ||
		c.Profile != wantProfile.Id || c.PlanDigest != wantProfile.PlanSha256 {
		return result(op, rejected, "podman_workload_identity_mismatch", d.observe(ctx, s)), nil
	}
	if c.ActivateID == op || (c.StopID != "" && c.StopID != op) {
		return result(op, rejected, "operation_conflict", nil), nil
	}
	if c.StopID == "" {
		c.StopID = op
		if err := d.journal.write(currentFile, c); err != nil {
			return result(op, uncertain, "podman_journal_write_failed", nil), nil
		}
	}
	accepted := d.engine.stop(ctx, c.ContainerID)
	resolved := d.reconcile(ctx)
	if resolved.status == inactive {
		return result(op, success, "", d.observe(ctx, resolved)), nil
	}
	if resolved.status != stopping || resolved.current.ContainerID != c.ContainerID {
		reason := resolved.reason
		if reason == "" {
			reason = "podman_stop_not_verified"
		}
		return result(op, uncertain, reason, d.observe(ctx, resolved)), nil
	}
	// A stop may have completed even when its reply was lost. Verify the
	// owned container is stopped before requesting non-forced removal.
	stopped, err := d.engine.inspect(ctx, c.ContainerID)
	if err != nil || !stopped.matches(c.ContainerID, s.storedSpec, d.config.PrivateNetwork) || !stopped.removable() {
		reason := "podman_stop_not_verified"
		if !accepted {
			reason = "podman_stop_outcome_uncertain"
		}
		return result(op, uncertain, reason, nil), nil
	}
	if !d.engine.remove(ctx, c.ContainerID) {
		return result(op, uncertain, "podman_remove_outcome_uncertain", nil), nil
	}
	resolved = d.reconcile(ctx)
	if resolved.status != inactive {
		return result(op, uncertain, "podman_remove_not_verified", d.observe(ctx, resolved)), nil
	}
	return result(op, success, "", d.observe(ctx, resolved)), nil
}
