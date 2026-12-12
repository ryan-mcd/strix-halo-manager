package kubernetes

import (
	"context"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
)

func artifactTarget(t *templates) string {
	return t.model.Id + "@" + t.model.Revision + ":" + t.modelDigest
}

func workerTemplate(t *templates, action string) *unstructured.Unstructured {
	switch action {
	case "import":
		return t.Import
	case "delete-model":
		return t.Delete
	default:
		return t.Verify
	}
}

func (d *Driver) inspectWorker(ctx context.Context) (*unstructured.Unstructured, *unstructured.Unstructured, error) {
	record := d.state.Job
	if record == nil {
		obj, err := d.client.get(ctx, jobs, d.client.name+"-import")
		if err == nil && obj != nil {
			err = errChanged
		}
		return nil, nil, err
	}
	t, err := d.template(record)
	if err != nil {
		return nil, nil, err
	}
	op := d.state.Operations[record.Operation]
	if op == nil || (op.Action != "import" && op.Action != "verify" && op.Action != "activate" && op.Action != "delete-model") {
		return nil, nil, errChanged
	}
	template := workerTemplate(t, op.Action)
	if template == nil {
		return nil, nil, errChanged
	}
	job, err := d.inspectResource(ctx, jobs, record, template)
	return job, template, err
}

// One poll advances the named worker. The result is persisted before deletion
// so a lost delete reply or process restart cannot run a second worker.
func (d *Driver) advanceWorker(ctx context.Context, id string, op *operation,
	t *templates, cancelRequested bool) (pb.OperationOutcome, error) {
	job, template, err := d.inspectWorker(ctx)
	if err != nil {
		return uncertain, err
	}
	record := d.state.Job
	if record != nil && record.Operation != id {
		if cancelRequested && op.WorkerResult == 0 {
			return cancelled, nil
		}
		return rejected, errBusy
	}

	if record == nil {
		if op.WorkerResult != 0 {
			if op.WorkerResult == success {
				if err := d.storage(ctx, id, t, false, true); err != nil {
					return inProgress, err
				}
			}
			return op.WorkerResult, nil
		}
		if cancelRequested {
			return cancelled, nil
		}
		if err := d.requireIdle(ctx); err != nil {
			return uncertain, err
		}
		deleting := op.Action == "delete-model"
		// A managed claim that has never been created has no data to remove.
		// Still check the API for an unexpected claim with the same name.
		if deleting && t.Claim != nil && d.state.Claim == nil {
			if _, err := d.inspectResource(ctx, claims, nil, t.Claim); err != nil {
				return uncertain, err
			}
			return success, nil
		}
		if err := d.storage(ctx, id, t, !deleting, deleting); err != nil {
			return uncertain, err
		}
		// The worker is charged against the installation's one active
		// workload slot, even while the claim awaits first consumption.
		op.Started = true
		_, err := d.create(ctx, id, t, jobs, &d.state.Job, workerTemplate(t, op.Action))
		return inProgress, err
	}

	if op.WorkerResult == 0 {
		mode, err := workerStatus(job)
		if err != nil {
			return uncertain, err
		}
		switch {
		case mode == "complete":
			op.WorkerResult = success
		case mode == "failed":
			op.WorkerResult = rejected
		case cancelRequested:
			op.WorkerResult = cancelled
		default:
			return inProgress, nil
		}
		if err := d.commit(); err != nil {
			return uncertain, err
		}
	}
	done, err := d.deleteResource(ctx, jobs, &d.state.Job, template)
	if err != nil {
		return uncertain, err
	}
	if !done {
		return inProgress, nil
	}
	if op.WorkerResult == success {
		if err := d.storage(ctx, id, t, false, true); err != nil {
			return inProgress, err
		}
	}
	return op.WorkerResult, nil
}

func (d *Driver) Import(ctx context.Context, req *pb.ArtifactRequest) (*pb.OperationResult, error) {
	return d.artifactOperation(ctx, req, "import")
}

func (d *Driver) Verify(ctx context.Context, req *pb.ArtifactRequest) (*pb.OperationResult, error) {
	return d.artifactOperation(ctx, req, "verify")
}

func (d *Driver) DeleteModel(ctx context.Context, req *pb.ArtifactRequest) (*pb.OperationResult, error) {
	return d.artifactOperation(ctx, req, "delete-model")
}

func (d *Driver) artifactOperation(ctx context.Context, req *pb.ArtifactRequest, action string) (*pb.OperationResult, error) {
	ctx, end, err := d.begin(ctx, req.GetOperation())
	if err != nil {
		return nil, err
	}
	defer end()
	id := req.GetOperation().GetId()
	t := d.artifact(req.GetModel(), req.GetModelSha256())
	if t == nil {
		if action == "delete-model" {
			return result(id, rejected, "model_delete_unapproved", nil), nil
		}
		return result(id, rejected, "unapproved_model", nil), nil
	}
	if workerTemplate(t, action) == nil {
		return result(id, rejected, "model_deletion_unavailable", nil), nil
	}
	op, err := d.bind(id, action, artifactTarget(t))
	if err != nil {
		return problem(id, err, nil), nil
	}
	return d.pollArtifact(ctx, id, op, t), nil
}

func (d *Driver) pollArtifact(ctx context.Context, id string, op *operation, t *templates) *pb.OperationResult {
	if op.Outcome != inProgress {
		return result(id, op.Outcome, op.Reason, nil)
	}
	outcome, err := d.advanceWorker(ctx, id, op, t, op.Cancel)
	if err != nil {
		if err == errDenied || (op.Action == "delete-model" && err == errBusy) {
			return d.finish(id, op, rejected, err.Error(), nil)
		}
		return problem(id, err, nil)
	}
	switch outcome {
	case success:
		return d.finish(id, op, success, "", nil)
	case cancelled:
		return d.finish(id, op, cancelled, "host_import_cancelled", nil)
	case rejected:
		if op.Action == "delete-model" {
			return d.finish(id, op, rejected, "kubernetes_model_delete_worker_failed", nil)
		}
		return d.finish(id, op, rejected, "kubernetes_worker_failed", nil)
	default:
		return result(id, inProgress, "kubernetes_worker_pending", nil)
	}
}

func (d *Driver) CancelImport(ctx context.Context, req *pb.CancelImportRequest) (*pb.OperationResult, error) {
	ctx, end, err := d.begin(ctx, req.GetOperation())
	if err != nil {
		return nil, err
	}
	defer end()
	id, target := req.GetOperation().GetId(), req.GetImportOperationId()
	if id == target || !operationID.MatchString(target) {
		return nil, status.Error(codes.InvalidArgument, "valid import operation ID required")
	}
	t := d.artifact(req.GetModel(), req.GetModelSha256())
	if t == nil {
		return result(id, rejected, "unapproved_model", nil), nil
	}
	cancelOp, err := d.bind(id, "cancel-import", target+"|"+artifactTarget(t))
	if err != nil {
		return problem(id, err, nil), nil
	}
	if cancelOp.Outcome != inProgress {
		return result(id, cancelOp.Outcome, cancelOp.Reason, nil), nil
	}
	importOp, err := d.bind(target, "import", artifactTarget(t))
	if err != nil {
		return problem(id, err, nil), nil
	}
	if importOp.Outcome == inProgress && !importOp.Cancel {
		importOp.Cancel = true
		if err := d.commit(); err != nil {
			return problem(id, err, nil), nil
		}
	}
	resultOfImport := d.pollArtifact(ctx, target, importOp, t)
	switch importOp.Outcome {
	case cancelled:
		return d.finish(id, cancelOp, cancelled, "host_import_cancelled", nil), nil
	case success:
		return d.finish(id, cancelOp, success, "import_already_published", nil), nil
	case rejected:
		return d.finish(id, cancelOp, rejected, importOp.Reason, nil), nil
	default:
		return result(id, resultOfImport.Outcome, resultOfImport.ReasonCode, nil), nil
	}
}
