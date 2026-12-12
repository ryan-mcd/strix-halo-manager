package kubernetes

import (
	"context"
	"encoding/json"
	"errors"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

func (d *Driver) validateRuntimePlan(ctx context.Context, raw json.RawMessage) (*templates, error) {
	if len(raw) == 0 || len(raw) > 65536 {
		return nil, status.Error(codes.InvalidArgument, "invalid_runtime_plan")
	}
	var identity struct{ Profile struct{ ID string } }
	hash, err := fingerprint(raw)
	if err != nil || json.Unmarshal(raw, &identity) != nil {
		return nil, status.Error(codes.InvalidArgument, "invalid_runtime_plan")
	}
	if prior := d.plans[identity.Profile.ID]; prior != nil && prior.profile.PlanSha256 == hash {
		return prior, nil
	}
	if len(d.plans) >= 64 || d.plans[identity.Profile.ID] != nil {
		return nil, status.Error(codes.FailedPrecondition, "invalid_approval_policy")
	}
	rendered, err := renderPlans(ctx, d.config, d.renderer, raw)
	if err != nil {
		return nil, status.Error(codes.FailedPrecondition, "runtime_plan_rejected")
	}
	candidate := rendered[identity.Profile.ID]
	if candidate == nil || candidate.profile.PlanSha256 != hash {
		return nil, status.Error(codes.InvalidArgument, "invalid_runtime_plan")
	}
	for _, saved := range d.plans {
		if (saved.model.Id == candidate.model.Id && saved.model.Revision == candidate.model.Revision && saved.modelDigest != candidate.modelDigest) ||
			(saved.runtime.Id == candidate.runtime.Id && saved.runtime.Revision == candidate.runtime.Revision && saved.runtimeDigest != candidate.runtimeDigest) {
			return nil, status.Error(codes.FailedPrecondition, "invalid_approval_policy")
		}
	}
	return candidate, nil
}

func (d *Driver) loadRuntimePlans() error {
	if len(d.state.RuntimePlans) > 64 {
		return errors.New("too many saved runtime plans")
	}
	for _, raw := range d.state.RuntimePlans {
		plan, err := d.validateRuntimePlan(context.Background(), raw)
		if err != nil {
			return err
		}
		d.plans[plan.profile.Id] = plan
	}
	return nil
}

func (d *Driver) RegisterRuntimePlan(ctx context.Context, req *pb.RuntimePlanRequest) (*pb.ProfileApproval, error) {
	if err := d.scope(req.GetInstallationId()); err != nil {
		return nil, err
	}
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	plan, err := d.validateRuntimePlan(ctx, req.GetPlanJson())
	if err != nil {
		return nil, err
	}
	if !req.GetPreviewOnly() && d.plans[plan.profile.Id] == nil {
		d.state.RuntimePlans = append(d.state.RuntimePlans, plan.Plan)
		if err := d.commit(); err != nil {
			return nil, status.Error(codes.Unavailable, "runtime_plan_write_failed")
		}
		d.plans[plan.profile.Id] = plan
	}
	return &pb.ProfileApproval{Approved: true}, nil
}
