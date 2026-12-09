package kubernetes

import (
	"context"
	"strings"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
)

func (d *Driver) Activate(ctx context.Context, req *pb.ProfileRequest) (*pb.OperationResult, error) {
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
	op, err := d.bind(id, "activate", t.profile.PlanSha256)
	if err != nil {
		return problem(id, err, nil), nil
	}
	if op.Outcome != inProgress {
		return result(id, op.Outcome, op.Reason, d.observe(ctx)), nil
	}
	if err := d.advanceActivation(ctx, id, op, t); err != nil {
		if err == errDenied {
			return d.finish(id, op, rejected, err.Error(), nil), nil
		}
		return problem(id, err, nil), nil
	}
	view := d.observe(ctx)
	switch {
	case view.State == ready && view.GetWorkload().GetActivationOperationId() == id:
		return d.finish(id, op, success, "", view), nil
	case view.State == starting && view.GetWorkload().GetActivationOperationId() == id:
		return result(id, inProgress, view.ReasonCode, view), nil
	case view.State == failed && view.GetWorkload().GetActivationOperationId() == id:
		return d.finish(id, op, rejected, view.ReasonCode, view), nil
	default:
		return result(id, uncertain, view.ReasonCode, view), nil
	}
}

func (d *Driver) advanceActivation(ctx context.Context, id string, op *operation, t *templates) error {
	_, _, err := d.deployment(ctx)
	if err != nil {
		return err
	}
	if current := d.state.Deployment; current != nil {
		if current.Operation != id || current.Deleting || current.StopOperation != "" {
			return errBusy
		}
		return nil
	}

	if err := d.service(ctx, t); err != nil {
		return err
	}
	if !op.VerifyDone {
		outcome, err := d.advanceWorker(ctx, id, op, t, false)
		if err != nil {
			return err
		}
		switch outcome {
		case success:
			op.VerifyDone = true
			if err := d.commit(); err != nil {
				return err
			}
		case rejected:
			return errDenied
		default:
			return errNotReady
		}
	}
	if err := d.requireIdle(ctx); err != nil {
		return err
	}
	if err := d.storage(ctx, id, t, false, true); err != nil {
		return err
	}
	if err := d.prepareRuntime(ctx, id, t); err != nil {
		return err
	}
	// The claim and Service are checked again after verification and before
	// submitting the Deployment. The independent admission guard remains
	// responsible for enforcement at the API boundary.
	if err := d.service(ctx, t); err != nil {
		return err
	}
	_, err = d.create(ctx, id, t, deployments, &d.state.Deployment, t.Deployment)
	return err
}

func (d *Driver) requireIdle(ctx context.Context) error {
	if _, _, err := d.deployment(ctx); err != nil {
		return err
	}
	if _, _, err := d.inspectWorker(ctx); err != nil {
		return err
	}
	if d.state.Deployment != nil || d.state.Job != nil {
		return errBusy
	}
	idle, err := d.dependentsAbsent(ctx, nil, "")
	if err != nil {
		return err
	}
	if !idle {
		return errBusy
	}
	return nil
}

func (d *Driver) Stop(ctx context.Context, req *pb.StopRequest) (*pb.OperationResult, error) {
	ctx, end, err := d.begin(ctx, req.GetOperation())
	if err != nil {
		return nil, err
	}
	defer end()
	id := req.GetOperation().GetId()
	want := req.GetExpectedWorkload()
	t := d.profile(want.GetProfile())
	if t == nil || !uidFormat.MatchString(want.GetId()) || !operationID.MatchString(want.GetActivationOperationId()) {
		return result(id, rejected, "invalid_expected_workload", nil), nil
	}
	target := strings.Join([]string{want.GetId(), want.GetActivationOperationId(), t.profile.PlanSha256}, "|")
	op, err := d.bind(id, "stop", target)
	if err != nil {
		return problem(id, err, nil), nil
	}
	if op.Outcome != inProgress {
		return result(id, op.Outcome, op.Reason, d.observe(ctx)), nil
	}
	if _, _, err := d.deployment(ctx); err != nil {
		return problem(id, err, nil), nil
	}
	current := d.state.Deployment
	if current != nil && (current.UID != want.Id || current.Operation != want.ActivationOperationId ||
		current.Digest != t.profile.PlanSha256 || current.StopOperation != "" && current.StopOperation != id) ||
		current == nil && !op.Started {
		return d.finish(id, op, rejected, "kubernetes_workload_identity_mismatch", nil), nil
	}
	if current != nil {
		if current.StopOperation == "" {
			current.StopOperation, op.Started = id, true
			if err := d.commit(); err != nil {
				return problem(id, err, nil), nil
			}
		}
		removed, err := d.deleteResource(ctx, deployments, &d.state.Deployment, t.Deployment)
		if err != nil {
			return problem(id, err, nil), nil
		}
		if !removed {
			return result(id, inProgress, "kubernetes_deletion_pending", d.observe(ctx)), nil
		}
	}
	if record := d.state.Runtime; record != nil {
		if record.Digest != t.profile.PlanSha256 || t.RuntimeConfig == nil {
			return problem(id, errChanged, nil), nil
		}
		removed, err := d.deleteResource(ctx, configMaps, &d.state.Runtime, t.RuntimeConfig)
		if err != nil {
			return problem(id, err, nil), nil
		}
		if !removed {
			return result(id, inProgress, "kubernetes_runtime_config_deletion_pending", nil), nil
		}
	}
	if current != nil {
		d.state.Deployment = nil
		if err := d.commit(); err != nil {
			return problem(id, err, nil), nil
		}
	}
	view := d.observe(ctx)
	if view.State != inactive {
		return result(id, uncertain, view.ReasonCode, view), nil
	}
	return d.finish(id, op, success, "", view), nil
}
