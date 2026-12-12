// Package kubernetes implements the platform driver with a namespace-scoped
// Kubernetes client. Its inputs are immutable references to administrator plans.
package kubernetes

import (
	"context"
	"errors"
	"net/http"
	"net/netip"
	"regexp"
	"time"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"github.com/ryan-mcd/strix-halo-manager/driver/internal/provider"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

const (
	success    = pb.OperationOutcome_OPERATION_OUTCOME_SUCCEEDED
	rejected   = pb.OperationOutcome_OPERATION_OUTCOME_REJECTED
	uncertain  = pb.OperationOutcome_OPERATION_OUTCOME_UNCERTAIN
	cancelled  = pb.OperationOutcome_OPERATION_OUTCOME_CANCELLED
	inProgress = pb.OperationOutcome_OPERATION_OUTCOME_IN_PROGRESS

	inactive      = pb.InstallationState_INSTALLATION_STATE_INACTIVE
	starting      = pb.InstallationState_INSTALLATION_STATE_STARTING
	ready         = pb.InstallationState_INSTALLATION_STATE_READY
	stopping      = pb.InstallationState_INSTALLATION_STATE_STOPPING
	failed        = pb.InstallationState_INSTALLATION_STATE_FAILED
	ownershipLost = pb.InstallationState_INSTALLATION_STATE_OWNERSHIP_UNCERTAIN
	unavailable   = pb.InstallationState_INSTALLATION_STATE_UNAVAILABLE
)

var servingTokenPattern = regexp.MustCompile(`^[a-zA-Z0-9_-]{32,256}$`)

type Driver struct {
	pb.UnimplementedPlatformDriverServer
	config   config
	workload workloadConfig
	plans    map[string]*templates
	renderer string
	client   client
	serial   chan struct{}
	state    journal
	journal  journalFile
	poisoned bool
	provider provider.Fetch
}

func Open(configPath, rendererPath, driverToken string) (*Driver, error) {
	c, w, plans, err := loadConfig(configPath, rendererPath)
	if err != nil {
		return nil, err
	}
	apiToken, apiErr := readToken(c.TokenPath)
	providerToken, providerErr := readToken(c.ProviderCredential)
	if apiErr != nil || providerErr != nil || !servingTokenPattern.MatchString(providerToken) ||
		apiToken == driverToken || providerToken == driverToken || apiToken == providerToken {
		return nil, errors.New("Kubernetes API, driver, and provider credentials must be configured separately")
	}
	kube, err := makeClient(c, w, driverToken, c.ProviderCredential)
	if err != nil {
		return nil, err
	}
	scope, err := c.scope()
	if err != nil {
		return nil, err
	}
	jf, state, err := openJournal(c.Journal, scope)
	if err != nil {
		return nil, err
	}
	d := &Driver{config: c, workload: w, plans: plans, renderer: rendererPath, client: kube, journal: jf, state: state, serial: make(chan struct{}, 1)}
	if err := d.loadRuntimePlans(); err != nil {
		_ = d.Close()
		return nil, err
	}
	endpoint := netip.AddrPortFrom(w.ServiceIP, w.ServicePort).String()
	conn := &http.Client{Transport: &http.Transport{}, Timeout: 3 * time.Second, CheckRedirect: noRedirect}
	d.provider = func(ctx context.Context, path string, limit int64) ([]byte, error) {
		token, err := readToken(c.ProviderCredential)
		if err != nil || !servingTokenPattern.MatchString(token) || token == driverToken {
			return nil, errors.New("unavailable provider credential")
		}
		apiToken, err := readToken(c.TokenPath)
		if err != nil || token == apiToken {
			return nil, errors.New("unavailable provider credential")
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, "http://"+endpoint+path, nil)
		if err != nil {
			return nil, err
		}
		req.Header.Set("Authorization", "Bearer "+token)
		resp, err := conn.Do(req)
		if err != nil {
			return nil, err
		}
		defer resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			return nil, errors.New("provider rejected observation")
		}
		return readLimited(resp.Body, limit)
	}
	return d, nil
}

func (d *Driver) Close() error { return d.journal.lock.Close() }

func (d *Driver) acquire(ctx context.Context) error {
	select {
	case <-ctx.Done():
		return status.FromContextError(ctx.Err()).Err()
	case d.serial <- struct{}{}:
		if err := ctx.Err(); err != nil {
			d.release()
			return status.FromContextError(err).Err()
		}
		return nil
	}
}

func (d *Driver) release() { <-d.serial }

func (d *Driver) commit() error {
	if d.poisoned {
		return errJournal
	}
	if err := d.journal.write(&d.state); err != nil {
		d.poisoned = true
		return errJournal
	}
	return nil
}

func (d *Driver) scope(id string) error {
	if id != d.workload.Installation {
		return status.Error(codes.NotFound, "unknown installation")
	}
	return nil
}

func (d *Driver) begin(ctx context.Context, op *pb.Operation) (context.Context, context.CancelFunc, error) {
	_, deadlineSet := ctx.Deadline()
	if !deadlineSet || !operationID.MatchString(op.GetId()) || op.GetDeadlineUnixMillis() <= 0 {
		return nil, nil, status.Error(codes.InvalidArgument, "operation ID and both deadlines are required")
	}
	if err := d.scope(op.GetInstallationId()); err != nil {
		return nil, nil, err
	}
	deadline := time.UnixMilli(op.GetDeadlineUnixMillis())
	if cap := time.Now().Add(pollBudget); deadline.After(cap) {
		deadline = cap
	}
	active, cancel := context.WithDeadline(ctx, deadline)
	if err := d.acquire(active); err != nil {
		cancel()
		return nil, nil, err
	}
	return active, func() { d.release(); cancel() }, nil
}

func (d *Driver) profile(ref *pb.ProfileRef) *templates {
	t := d.plans[ref.GetId()]
	if t == nil || t.profile.PlanSha256 != ref.GetPlanSha256() {
		return nil
	}
	return t
}

func (d *Driver) artifact(ref *pb.RevisionRef, hash string) *templates {
	var match *templates
	for _, t := range d.plans {
		if t.model.Id == ref.GetId() && t.model.Revision == ref.GetRevision() && t.modelDigest == hash &&
			(match == nil || t.profile.Id < match.profile.Id) {
			match = t
		}
	}
	return match
}

func (d *Driver) bind(id, action, target string) (*operation, error) {
	if d.poisoned {
		return nil, errJournal
	}
	if rec := d.state.Operations[id]; rec != nil {
		if rec.Action != action || rec.Target != target {
			return nil, errConflict
		}
		return rec, nil
	}
	record := &operation{Action: action, Target: target, Outcome: inProgress}
	d.state.Operations[id] = record
	return record, d.commit()
}

func result(id string, outcome pb.OperationOutcome, reason string, view *pb.Observation) *pb.OperationResult {
	return &pb.OperationResult{OperationId: id, Outcome: outcome, ReasonCode: reason, Observed: view}
}

func problem(id string, err error, view *pb.Observation) *pb.OperationResult {
	switch err {
	case errNotReady:
		return result(id, inProgress, err.Error(), view)
	case errConflict, errDenied, errBusy:
		return result(id, rejected, err.Error(), view)
	case errChanged, errIncomplete, errMissing, errStorage, errService, errJournal, errCreate, errDelete:
		return result(id, uncertain, err.Error(), view)
	default:
		return result(id, uncertain, "kubernetes_api_unavailable", view)
	}
}

func (d *Driver) finish(id string, rec *operation, outcome pb.OperationOutcome, reason string, view *pb.Observation) *pb.OperationResult {
	rec.Outcome, rec.Reason = outcome, reason
	if err := d.commit(); err != nil {
		return problem(id, err, view)
	}
	return result(id, outcome, reason, view)
}

var errConflict = errors.New("operation_conflict")

func (d *Driver) IsProfileApproved(ctx context.Context, req *pb.ProfileApprovalRequest) (*pb.ProfileApproval, error) {
	if err := d.scope(req.GetInstallationId()); err != nil {
		return nil, err
	}
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	return &pb.ProfileApproval{Approved: d.profile(req.GetProfile()) != nil}, nil
}

func (d *Driver) ReadProfileMemory(ctx context.Context, req *pb.ProfileApprovalRequest) (*pb.ProfileMemory, error) {
	if err := d.scope(req.GetInstallationId()); err != nil {
		return nil, err
	}
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	if d.profile(req.GetProfile()) == nil {
		return nil, status.Error(codes.FailedPrecondition, "profile_unapproved")
	}
	// Kubernetes schedules the approved resource request. Capacity and
	// available memory are properties of the selected node, not the driver.
	return &pb.ProfileMemory{Profile: req.GetProfile()}, nil
}

func (d *Driver) Observe(ctx context.Context, req *pb.ObserveRequest) (*pb.Observation, error) {
	if err := d.scope(req.GetInstallationId()); err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(ctx, pollBudget)
	defer cancel()
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	return d.observe(ctx), nil
}

func (d *Driver) view(state pb.InstallationState, reason string, workload *pb.WorkloadIdentity) *pb.Observation {
	return &pb.Observation{InstallationId: d.workload.Installation, State: state, ReasonCode: reason, Workload: workload}
}

func workloadIdentity(record *resource) *pb.WorkloadIdentity {
	return &pb.WorkloadIdentity{Id: record.UID, ActivationOperationId: record.Operation,
		Profile: &pb.ProfileRef{Id: record.Profile, PlanSha256: record.Digest}}
}

func (d *Driver) viewError(err error) *pb.Observation {
	switch err {
	case errChanged, errIncomplete, errMissing, errService, errStorage:
		return d.view(ownershipLost, err.Error(), nil)
	case errJournal:
		return d.view(unavailable, err.Error(), nil)
	default:
		return d.view(unavailable, "kubernetes_api_unavailable", nil)
	}
}

func (d *Driver) observe(ctx context.Context) *pb.Observation {
	if d.poisoned {
		return d.viewError(errJournal)
	}
	obj, t, err := d.deployment(ctx)
	if err != nil {
		return d.viewError(err)
	}
	record := d.state.Deployment
	if record == nil {
		// An owned worker is a valid idle inference state. An unrecorded
		// Job or a residual Pod/ReplicaSet prevents an idle report.
		if _, _, err := d.inspectWorker(ctx); err != nil {
			return d.viewError(err)
		}
		if d.state.Job == nil {
			idle, err := d.dependentsAbsent(ctx, nil, "")
			if err != nil {
				return d.viewError(err)
			}
			if !idle {
				return d.viewError(errChanged)
			}
		}
		return d.view(inactive, "", nil)
	}
	identity := workloadIdentity(record)
	if record.Deleting || record.StopOperation != "" {
		return d.view(stopping, "", identity)
	}
	if _, _, err := d.inspectWorker(ctx); err != nil {
		return d.viewError(err)
	}
	if d.state.Job != nil {
		return d.viewError(errChanged)
	}
	podUID, err := d.readyBackend(ctx, obj, t)
	if err == errNotReady {
		return d.view(starting, err.Error(), identity)
	}
	if err != nil {
		return d.viewError(err)
	}
	if reason := provider.Probe(ctx, d.provider, t.adapter, t.alias); reason != "" {
		state := starting
		if reason == "provider_identity_mismatch" {
			state = failed
		}
		return d.view(state, reason, identity)
	}
	metrics := provider.Metrics(ctx, d.provider, t.adapter)
	if err := d.verifyBackend(ctx, t, podUID); err != nil {
		if err == errNotReady {
			return d.view(starting, err.Error(), identity)
		}
		return d.viewError(err)
	}
	view := d.view(ready, "", identity)
	view.ActiveRequests, view.QueuedRequests = metrics[0], metrics[1]
	view.PromptTokens, view.DecodedTokens = metrics[2], metrics[3]
	return view
}

func (d *Driver) CheckProfile(ctx context.Context, req *pb.ProfileRequest) (*pb.OperationResult, error) {
	ctx, end, err := d.begin(ctx, req.GetOperation())
	if err != nil {
		return nil, err
	}
	defer end()
	id := req.GetOperation().GetId()
	t := d.profile(req.GetProfile())
	if t == nil {
		return result(id, rejected, "profile_unapproved", nil), nil
	}
	if _, err := d.bind(id, "check", t.profile.PlanSha256); err != nil {
		return problem(id, err, nil), nil
	}
	if err := d.service(ctx, t); err != nil {
		return problem(id, err, nil), nil
	}
	if err := d.storage(ctx, "", t, false, false); err != nil {
		return problem(id, err, nil), nil
	}
	view := d.observe(ctx)
	if view.State == ownershipLost || view.State == unavailable {
		return result(id, uncertain, view.ReasonCode, view), nil
	}
	return result(id, success, "", view), nil
}
