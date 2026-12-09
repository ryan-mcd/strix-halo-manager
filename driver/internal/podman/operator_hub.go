package podman

import (
	"context"
	"encoding/json"
	"errors"
	"io/fs"
	"strings"

	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/encoding/protojson"
)

const operatorPlanFile = "operator-plans.json"

func (d *Driver) loadOperatorPlans() error {
	if !d.config.OperatorHub {
		return nil
	}
	d.hubRuntimes = make(map[string]bool)
	for _, raw := range d.config.Plans {
		var id struct {
			Profile struct{ ID string } `json:"profile"`
		}
		if err := json.Unmarshal(raw, &id); err != nil {
			return err
		}
		p := d.plans[id.Profile.ID]
		if ggufRuntime(p) {
			d.hubRuntimes[p.runtimeDigest] = true
			if d.hubRuntime == nil {
				d.hubRuntime = p
			}
		}
	}
	_, err := d.journal.readLimit(operatorPlanFile, &d.operatorPlans, 4*maxConfig)
	if err != nil {
		return err
	}
	if len(d.plans)+len(d.operatorPlans) > 64 {
		return errors.New("too many approved Podman profiles")
	}
	for _, raw := range d.operatorPlans {
		p, err := parsePlan(raw, d.config)
		if err != nil || !d.permittedHubPlan(p) || !plansCompatible(d.plans, p) {
			return errors.New("invalid saved operator GGUF approval")
		}
		d.plans[p.Profile.ID] = p
	}
	return nil
}

func ggufRuntime(p *plan) bool {
	return p != nil && (p.Runtime.Adapter == "ai_box_gguf_v1" || p.Runtime.Adapter == "llama_cpp_local_v1")
}

func (d *Driver) permittedHubPlan(p *plan) bool {
	if !ggufRuntime(p) || p.Model.Source.Kind != "hugging_face" || p.Model.Format != "gguf" || p.Profile.Alias != p.Profile.ID {
		return false
	}
	ref := p.Model.Reference
	if p.Profile.ID != "hf-"+hash([]byte(ref.ID + "@" + ref.Revision))[:24] {
		return false
	}
	for name, parameter := range p.Runtime.Parameters {
		if p.Profile.Settings[name] != parameter.Default {
			return false
		}
	}
	for _, f := range p.Model.Files {
		if f.Role != "weights" {
			return false
		}
	}
	// Only administrator plans may authorize a runtime; existing operator
	// approvals cannot be used as the source of further runtime authority.
	return d.hubRuntimes[p.runtimeDigest]
}

func (d *Driver) checkHub(installation, repo string) error {
	if d.config.Installation != installation {
		return status.Error(codes.NotFound, "unknown installation")
	}
	if !d.config.OperatorHub || d.hubRuntime == nil || d.config.HubCA == nil {
		return status.Error(codes.FailedPrecondition, "hub_discovery_unavailable")
	}
	if !fs.ValidPath(repo) || !filePattern.MatchString(repo) || strings.Count(repo, "/") != 1 {
		return status.Error(codes.InvalidArgument, "invalid_hub_repository")
	}
	return nil
}

func (d *Driver) SearchHub(ctx context.Context, req *pb.HubSearchRequest) (*pb.HubRepository, error) {
	if err := d.checkHub(req.GetInstallationId(), req.GetRepository()); err != nil {
		return nil, err
	}
	json, err := d.runWorker(ctx, nil, "search", d.config.hubCAPath(), req.GetRepository())
	if err != nil {
		return nil, status.Error(codes.FailedPrecondition, "hub_metadata_failed")
	}
	var repository pb.HubRepository
	if err := protojson.Unmarshal(json, &repository); err != nil || repository.GetRepo() != req.GetRepository() {
		return nil, status.Error(codes.DataLoss, "invalid Hub response")
	}
	return &repository, nil
}

func (d *Driver) ApproveHub(ctx context.Context, req *pb.HubApprovalRequest) (*pb.HubApproval, error) {
	if err := d.checkHub(req.GetInstallationId(), req.GetRepository()); err != nil {
		return nil, err
	}
	if !commitPattern.MatchString(req.GetCommit()) || !fs.ValidPath(req.GetPath()) || !filePattern.MatchString(req.GetPath()) {
		return nil, status.Error(codes.InvalidArgument, "invalid_hub_revision_or_path")
	}
	raw, err := d.runWorker(ctx, d.hubRuntime.runtimeRaw, "approve", d.config.hubCAPath(),
		req.GetRepository(), req.GetCommit(), req.GetPath())
	if err != nil {
		return nil, status.Error(codes.FailedPrecondition, "hub_file_unavailable")
	}
	p, err := parsePlan(raw, d.config)
	if err != nil || p.runtimeDigest != d.hubRuntime.runtimeDigest ||
		p.Model.Source.Repo != req.GetRepository() || p.Model.Source.Commit != req.GetCommit() || p.Model.Source.First != req.GetPath() {
		return nil, status.Error(codes.DataLoss, "invalid selected plan")
	}
	if err := d.acquire(ctx); err != nil {
		return nil, err
	}
	defer d.release()
	if !d.permittedHubPlan(p) {
		return nil, status.Error(codes.FailedPrecondition, "unapproved_plan")
	}
	if existing := d.plans[p.Profile.ID]; existing != nil && existing.digest == p.digest {
		return &pb.HubApproval{ApprovedPlanJson: existing.raw}, nil
	}
	if len(d.plans) >= 64 || !plansCompatible(d.plans, p) {
		return nil, status.Error(codes.FailedPrecondition, "invalid_approval_policy")
	}
	updated := append(d.operatorPlans, p.raw)
	if err := d.journal.write(operatorPlanFile, updated); err != nil {
		return nil, status.Error(codes.Unavailable, "operator_plans_write_failed")
	}
	d.operatorPlans = updated
	d.plans[p.Profile.ID] = p
	return &pb.HubApproval{ApprovedPlanJson: p.raw}, nil
}
