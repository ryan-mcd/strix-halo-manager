package podman

import (
	"context"
	"encoding/json"
	"errors"
	"time"

	"github.com/cyberphone/json-canonicalization/go/src/webpki.org/jsoncanonicalizer"
	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

const runtimePlanFile = "runtime-plans.json"
const maxRuntimePlan = 65536

func (d *Driver) validateRuntimePlan(ctx context.Context, raw []byte) (*plan, error) {
	if len(raw) == 0 || len(raw) > maxRuntimePlan {
		return nil, status.Error(codes.InvalidArgument, "invalid_runtime_plan")
	}
	canonical, err := jsoncanonicalizer.Transform(raw)
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, "invalid_runtime_plan")
	}
	p, err := parsePlan(canonical, d.config)
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, "invalid_runtime_plan")
	}
	if prior := d.plans[p.Profile.ID]; prior != nil && prior.digest == p.digest {
		return prior, nil
	}
	if len(d.plans) >= 64 || !plansCompatible(d.plans, p) {
		return nil, status.Error(codes.FailedPrecondition, "invalid_approval_policy")
	}
	input, err := json.Marshal(map[string]any{
		"plan": p.raw, "installed": append([]json.RawMessage{}, d.config.Plans...),
	})
	if err != nil {
		return nil, status.Error(codes.InvalidArgument, "invalid_runtime_plan")
	}
	validate, cancel := context.WithTimeout(ctx, 10*time.Second)
	defer cancel()
	if _, err := d.runWorker(validate, input, "validate-plan"); err != nil {
		return nil, status.Error(codes.FailedPrecondition, "runtime_plan_rejected")
	}
	return p, nil
}

func (d *Driver) loadRuntimePlans() error {
	_, err := d.journal.readLimit(runtimePlanFile, &d.runtimePlans, 5*maxConfig)
	if err != nil {
		return err
	}
	if len(d.runtimePlans) > 64 {
		return errors.New("too many saved runtime plans")
	}
	for _, raw := range d.runtimePlans {
		p, err := d.validateRuntimePlan(context.Background(), raw)
		if err != nil {
			return err
		}
		d.plans[p.Profile.ID] = p
	}
	return nil
}

func (d *Driver) RegisterRuntimePlan(ctx context.Context, req *pb.RuntimePlanRequest) (*pb.ProfileApproval, error) {
	if d.config.Installation != req.GetInstallationId() {
		return nil, status.Error(codes.NotFound, "unknown installation")
	}
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	p, err := d.validateRuntimePlan(ctx, req.GetPlanJson())
	if err != nil {
		return nil, err
	}
	if !req.GetPreviewOnly() && d.plans[p.Profile.ID] == nil {
		updated := append(d.runtimePlans, p.raw)
		if err := d.journal.write(runtimePlanFile, updated); err != nil {
			return nil, status.Error(codes.Unavailable, "runtime_plan_write_failed")
		}
		d.runtimePlans = updated
		d.plans[p.Profile.ID] = p
	}
	return &pb.ProfileApproval{Approved: true}, nil
}
