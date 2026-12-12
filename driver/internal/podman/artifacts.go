package podman

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"log"
	"os"
	"os/exec"
	"path/filepath"
	"syscall"
	"time"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
)

const importTimeout = 12 * time.Hour

type runningImport struct {
	id   string
	stop context.CancelFunc
	done chan struct{}
}

func (d *Driver) artifactPlan(model *pb.RevisionRef, digest string) *plan {
	ref := reference{ID: model.GetId(), Revision: model.GetRevision()}
	if !ref.valid() || !digestPattern.MatchString(digest) {
		return nil
	}
	for _, p := range d.plans {
		if p.Model.Reference == ref && p.modelDigest == digest {
			return p
		}
	}
	return nil
}

// artifactReceipt binds an operation to one immutable artifact and refuses
// IDs already used by a lifecycle step. The caller holds the journal lock.
func (d *Driver) artifactReceipt(id, method, importID string, p *plan) (receipt, string) {
	prior, err := d.journal.receiptFor(id)
	if err != nil {
		return receipt{}, "podman_journal_invalid"
	}
	r := receipt{Operation: id, Method: method, Profile: p.Model.Reference.ID,
		Revision: p.Model.Reference.Revision, PlanDigest: p.modelDigest, ImportID: importID, Outcome: inProgress}
	if prior != nil {
		if prior.Method != method || prior.Profile != r.Profile || prior.Revision != r.Revision ||
			prior.PlanDigest != r.PlanDigest || prior.ImportID != importID {
			return receipt{}, "operation_conflict"
		}
		return *prior, ""
	}
	var current current
	exists, err := d.journal.read(currentFile, &current)
	if err != nil {
		return receipt{}, "podman_journal_invalid"
	}
	if exists && (id == current.ActivateID || id == current.StopID) {
		return receipt{}, "operation_conflict"
	}
	if err := d.journal.write(receiptFile(id), &r); err != nil {
		return receipt{}, "podman_journal_write_failed"
	}
	return r, ""
}

func artifactError(id, reason string) *pb.OperationResult {
	if reason == "operation_conflict" || reason == "unapproved_model" {
		return result(id, rejected, reason, nil)
	}
	return result(id, uncertain, reason, nil)
}

func (d *Driver) finishArtifact(r receipt, outcome pb.OperationOutcome, reason string) *pb.OperationResult {
	r.Outcome, r.Reason = outcome, reason
	if err := d.journal.write(receiptFile(r.Operation), &r); err != nil {
		return artifactError(r.Operation, "podman_journal_write_failed")
	}
	return result(r.Operation, outcome, reason, nil)
}

func (d *Driver) Import(ctx context.Context, req *pb.ArtifactRequest) (*pb.OperationResult, error) {
	ctx, cancel, err := d.operationContext(ctx, req.GetOperation(), importTimeout)
	if err != nil {
		return nil, err
	}
	defer cancel()
	id := req.GetOperation().GetId()
	for {
		if err := d.acquire(ctx); err != nil {
			return nil, err
		}
		p := d.artifactPlan(req.GetModel(), req.GetModelSha256())
		if p == nil {
			d.release()
			return artifactError(id, "unapproved_model"), nil
		}
		r, reason := d.artifactReceipt(id, "import", "", p)
		if reason != "" || r.Outcome != inProgress {
			d.release()
			if reason != "" {
				return artifactError(id, reason), nil
			}
			return result(id, r.Outcome, r.Reason, nil), nil
		}
		// Wait for any import to release the worker, including a retry of the
		// same operation. Observe and CancelImport can still read the journal.
		if active := d.activeImport; active != nil {
			d.release()
			select {
			case <-active.done:
				continue
			case <-ctx.Done():
				return nil, status.FromContextError(ctx.Err()).Err()
			}
		}
		workerCtx, stop := context.WithCancel(ctx)
		d.activeImport = &runningImport{id: id, stop: stop, done: make(chan struct{})}
		d.release()
		out, err := d.runImport(workerCtx, r, p)
		stop()
		return out, err
	}
}

func (d *Driver) runImport(ctx context.Context, initial receipt, p *plan) (*pb.OperationResult, error) {
	var workerErr error
	target := d.config.modelDir(p)
	if _, err := os.Lstat(target); err == nil {
		workerErr = d.config.verifyFiles(ctx, p)
	} else if errors.Is(err, fs.ErrNotExist) && !initial.Cancel {
		manifest, err := json.Marshal(struct {
			Plans []json.RawMessage `json:"plans"`
		}{Plans: []json.RawMessage{p.raw}})
		if err != nil {
			workerErr = err
		} else {
			_, workerErr = d.runWorker(ctx, manifest, "import", p.Model.Reference.ID, p.Model.Reference.Revision,
				d.config.Artifacts, d.config.OfflineSource, d.config.hubCAPath())
			if workerErr == nil {
				workerErr = d.config.verifyFiles(ctx, p)
			}
		}
	} else {
		workerErr = err
	}

	// Finish under the process lock even when the caller or CancelImport
	// interrupted the worker. Publication is atomic and wins a late cancel.
	if err := d.acquire(context.WithoutCancel(ctx)); err != nil {
		return nil, err
	}
	defer d.release()
	id := initial.Operation
	defer func() {
		close(d.activeImport.done)
		d.activeImport = nil
	}()
	r, err := d.journal.receiptFor(id)
	if err != nil || r == nil {
		return artifactError(id, "podman_journal_invalid"), nil
	}
	if workerErr == nil {
		return d.finishArtifact(*r, success, ""), nil
	}
	if r.Cancel {
		if _, err := os.Lstat(target); errors.Is(err, fs.ErrNotExist) {
			return d.finishArtifact(*r, cancelled, "host_import_cancelled"), nil
		}
		if initial.Cancel && ctx.Err() == nil {
			return d.finishArtifact(*r, rejected, "artifact_verification_failed"), nil
		}
		// The worker may have published just before interruption. A retry
		// verifies the full revision before recording import success.
		return artifactError(id, "import_publication_uncertain"), nil
	}
	if ctx.Err() != nil {
		// Leave the bound receipt retryable after transport and process loss.
		return nil, status.FromContextError(ctx.Err()).Err()
	}
	log.Printf("model import %s failed: %v", id, workerErr)
	return d.finishArtifact(*r, rejected, "artifact_import_failed"), nil
}

func (d *Driver) Verify(ctx context.Context, req *pb.ArtifactRequest) (*pb.OperationResult, error) {
	ctx, cancel, err := d.operationContext(ctx, req.GetOperation(), operationTimeout)
	if err != nil {
		return nil, err
	}
	defer cancel()
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	id := req.GetOperation().GetId()
	p := d.artifactPlan(req.GetModel(), req.GetModelSha256())
	if p == nil {
		d.release()
		return artifactError(id, "unapproved_model"), nil
	}
	r, reason := d.artifactReceipt(id, "verify", "", p)
	if reason != "" {
		d.release()
		return artifactError(id, reason), nil
	}
	d.verifications++
	d.release()
	// Verification reads the immutable publication, so the gateway monitor
	// can still observe any serving workload during a large file scan.
	verifyErr := d.config.verifyFiles(ctx, p)
	if err := d.acquire(context.WithoutCancel(ctx)); err != nil {
		return nil, err
	}
	defer d.release()
	d.verifications--
	if ctx.Err() != nil {
		return nil, status.FromContextError(ctx.Err()).Err()
	}
	if verifyErr != nil {
		return d.finishArtifact(r, rejected, "artifact_verification_failed"), nil
	}
	return d.finishArtifact(r, success, ""), nil
}

func (d *Driver) DeleteModel(ctx context.Context, req *pb.ArtifactRequest) (*pb.OperationResult, error) {
	ctx, cancel, err := d.operationContext(ctx, req.GetOperation(), operationTimeout)
	if err != nil {
		return nil, err
	}
	defer cancel()
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	id := req.GetOperation().GetId()
	p := d.artifactPlan(req.GetModel(), req.GetModelSha256())
	if p == nil {
		ref := reference{ID: req.GetModel().GetId(), Revision: req.GetModel().GetRevision()}
		if ref.valid() {
			// A catalog-only revision can be removed by the controller, but
			// an unapproved directory still requires an administrator.
			path := filepath.Join(d.config.Artifacts, "models", ref.ID, ref.Revision)
			if _, err := os.Lstat(path); !errors.Is(err, fs.ErrNotExist) {
				return artifactError(id, "artifact_delete_failed"), nil
			}
		}
		return artifactError(id, "unapproved_model"), nil
	}
	r, reason := d.artifactReceipt(id, "delete-model", "", p)
	if reason != "" {
		return artifactError(id, reason), nil
	}
	if r.Outcome != inProgress {
		return result(id, r.Outcome, r.Reason, nil), nil
	}
	if d.activeImport != nil || d.verifications != 0 {
		return d.finishArtifact(r, rejected, "model_busy"), nil
	}
	view := d.reconcile(ctx)
	if view.plan == nil && view.status != inactive {
		return artifactError(id, view.reason), nil
	}
	if view.plan != nil && view.plan.Model.Reference == p.Model.Reference {
		return d.finishArtifact(r, rejected, "model_in_use"), nil
	}
	if ctx.Err() != nil {
		return nil, status.FromContextError(ctx.Err()).Err()
	}
	if reason := d.config.removeModel(p); reason != "" {
		return d.finishArtifact(r, rejected, reason), nil
	}
	return d.finishArtifact(r, success, ""), nil
}

// A removed revision is unpublished with one rename. A retry can finish
// cleaning up that same revision if the process stops during file removal.
func (c config) removeModel(p *plan) string {
	if !canonicalPath(c.Artifacts) {
		return "artifact_delete_failed"
	}
	root, err := os.OpenRoot(c.Artifacts)
	if err != nil {
		return "artifact_delete_failed"
	}
	defer root.Close()
	trustedDir := func(path string) (bool, error) {
		info, err := root.Lstat(path)
		if errors.Is(err, fs.ErrNotExist) {
			return false, nil
		}
		if err != nil {
			return false, err
		}
		stat, ok := info.Sys().(*syscall.Stat_t)
		if !ok || !info.IsDir() || stat.Uid != c.ArtifactOwner || info.Mode().Perm()&0o022 != 0 {
			return false, errors.New("untrusted artifact directory")
		}
		return true, nil
	}
	ref := p.Model.Reference
	parent := filepath.Join("models", ref.ID)
	for _, path := range []string{".", "models", parent} {
		exists, err := trustedDir(path)
		if err != nil {
			return "artifact_delete_failed"
		}
		if !exists {
			return ""
		}
	}
	published := filepath.Join(parent, ref.Revision)
	retired := filepath.Join(parent, ".delete-"+ref.Revision)
	exists, err := trustedDir(published)
	if err != nil {
		return "artifact_delete_failed"
	}
	if pending, err := trustedDir(retired); err != nil || (pending && root.RemoveAll(retired) != nil) {
		if exists {
			return "artifact_delete_failed"
		}
		return "artifact_delete_cleanup_failed"
	}
	if exists {
		if root.Rename(published, retired) != nil {
			return "artifact_delete_failed"
		}
		if root.RemoveAll(retired) != nil {
			return "artifact_delete_cleanup_failed"
		}
	}
	dir, err := root.Open(parent)
	if err != nil {
		return "artifact_delete_cleanup_failed"
	}
	defer dir.Close()
	if dir.Sync() != nil {
		return "artifact_delete_cleanup_failed"
	}
	return ""
}

func (d *Driver) CancelImport(ctx context.Context, req *pb.CancelImportRequest) (*pb.OperationResult, error) {
	ctx, cancel, err := d.operationContext(ctx, req.GetOperation(), operationTimeout)
	if err != nil {
		return nil, err
	}
	defer cancel()
	id, importID := req.GetOperation().GetId(), req.GetImportOperationId()
	if importID == id || !operationPattern.MatchString(importID) {
		return nil, status.Error(codes.InvalidArgument, "valid import operation ID required")
	}
	for {
		if err := d.acquire(ctx); err != nil {
			return nil, err
		}
		p := d.artifactPlan(req.GetModel(), req.GetModelSha256())
		if p == nil {
			d.release()
			return artifactError(id, "unapproved_model"), nil
		}
		cr, reason := d.artifactReceipt(id, "cancel-import", importID, p)
		if reason != "" || cr.Outcome != inProgress {
			d.release()
			if reason != "" {
				return artifactError(id, reason), nil
			}
			return result(id, cr.Outcome, cr.Reason, nil), nil
		}
		prior, reason := d.artifactReceipt(importID, "import", "", p)
		if reason != "" {
			d.release()
			return artifactError(id, reason), nil
		}
		if active := d.activeImport; active != nil && active.id == importID {
			prior.Cancel = true
			if err := d.journal.write(receiptFile(importID), &prior); err != nil {
				d.release()
				return artifactError(id, "podman_journal_write_failed"), nil
			}
			active.stop()
			d.release()
			select {
			case <-active.done:
				continue
			case <-ctx.Done():
				return nil, status.FromContextError(ctx.Err()).Err()
			}
		}

		defer d.release()
		switch prior.Outcome {
		case success:
			return d.finishArtifact(cr, success, "import_already_published"), nil
		case cancelled:
			return d.finishArtifact(cr, cancelled, "host_import_cancelled"), nil
		case rejected:
			return d.finishArtifact(cr, rejected, prior.Reason), nil
		}
		if _, err := os.Lstat(d.config.modelDir(p)); !errors.Is(err, fs.ErrNotExist) {
			// The import caller will verify the published revision.
			return d.finishArtifact(cr, success, "import_already_published"), nil
		}
		if r := d.finishArtifact(prior, cancelled, "host_import_cancelled"); r.Outcome != cancelled {
			return artifactError(id, r.ReasonCode), nil
		}
		return d.finishArtifact(cr, cancelled, "host_import_cancelled"), nil
	}
}

func (c config) hubCAPath() string {
	if c.HubCA == nil {
		return ""
	}
	return *c.HubCA
}

type workerOutput struct{ bytes.Buffer }

func (w *workerOutput) Write(p []byte) (int, error) {
	if len(p)+w.Len() > 4*maxConfig {
		return 0, errors.New("artifact worker response too large")
	}
	return w.Buffer.Write(p)
}

func (d *Driver) runWorker(ctx context.Context, input []byte, args ...string) ([]byte, error) {
	cmd := exec.CommandContext(ctx, d.workerPath, append([]string{"podman-artifact-worker"}, args...)...)
	cmd.Env = []string{"LC_ALL=C"}
	cmd.Stdin = bytes.NewReader(input)
	cmd.Stderr = os.Stderr
	cmd.SysProcAttr = &syscall.SysProcAttr{Pdeathsig: syscall.SIGTERM}
	cmd.Cancel = func() error { return cmd.Process.Signal(syscall.SIGTERM) }
	cmd.WaitDelay = 8 * time.Second
	var output workerOutput
	cmd.Stdout = &output
	if err := cmd.Run(); err != nil {
		return nil, err
	}
	return output.Bytes(), nil
}
