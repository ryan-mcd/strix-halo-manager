package podman

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
)

func TestCancelImportBeforeAndDuringStaging(t *testing.T) {
	dir := t.TempDir()
	if err := os.Chmod(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	j, err := openJournal(dir)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = j.lock.Close() })
	revision, digest := strings.Repeat("a", 64), strings.Repeat("b", 64)
	p := &plan{modelDigest: digest, raw: []byte("{}")}
	p.Model.Reference = reference{ID: "fixture", Revision: revision}
	worker := filepath.Join(dir, "worker")
	marker := filepath.Join(dir, "worker-entered")
	if err := os.WriteFile(worker, []byte("#!/bin/sh\ntrap 'exit 1' TERM\n: > '"+marker+"'\nwhile :; do sleep .1; done\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	d := Driver{
		config: config{Artifacts: dir, Installation: "fixture"}, plans: map[string]*plan{"fixture": p},
		journal: j, workerPath: worker, lock: make(chan struct{}, 1),
	}
	ctx, stop := context.WithTimeout(t.Context(), 8*time.Second)
	defer stop()
	op := func(id string) *pb.Operation {
		deadline, _ := ctx.Deadline()
		return &pb.Operation{Id: id, InstallationId: "fixture", DeadlineUnixMillis: deadline.UnixMilli()}
	}
	model := &pb.RevisionRef{Id: "fixture", Revision: revision}
	cancel := func(id string) *pb.OperationResult {
		t.Helper()
		result, err := d.CancelImport(ctx, &pb.CancelImportRequest{
			Operation: op(id + "-cancel"), Model: model, ModelSha256: digest, ImportOperationId: id,
		})
		if err != nil || result.GetOutcome() != cancelled {
			t.Fatalf("cancel %s: %v %v", id, result, err)
		}
		return result
	}
	cancel("before")
	pre := &pb.ArtifactRequest{Operation: op("before"), Model: model, ModelSha256: digest}
	if result, err := d.Import(ctx, pre); err != nil || result.GetOutcome() != cancelled {
		t.Fatalf("pre-cancelled import: %v %v", result, err)
	}
	if _, err := os.Stat(marker); !os.IsNotExist(err) {
		t.Fatalf("pre-cancelled import started the worker: %v", err)
	}

	request := &pb.ArtifactRequest{Operation: op("during"), Model: model, ModelSha256: digest}
	finished := make(chan *pb.OperationResult, 1)
	go func() {
		result, _ := d.Import(ctx, request)
		finished <- result
	}()
	for {
		if _, err := os.Stat(marker); err == nil {
			break
		}
		select {
		case <-ctx.Done():
			t.Fatal("import worker never started")
		case <-time.After(20 * time.Millisecond):
		}
	}
	cancel("during")
	if result := <-finished; result.GetOutcome() != cancelled {
		t.Fatalf("running import returned %v", result)
	}
	cancel("during")
	if result, err := d.Import(ctx, request); err != nil || result.GetOutcome() != cancelled {
		t.Fatalf("retry of cancelled import: %v %v", result, err)
	}
	wrong := &pb.ArtifactRequest{Operation: op("mismatch"), Model: model, ModelSha256: strings.Repeat("c", 64)}
	if result, err := d.Import(ctx, wrong); err != nil || result.GetReasonCode() != "unapproved_model" {
		t.Fatalf("changed model digest: %v %v", result, err)
	}
}
