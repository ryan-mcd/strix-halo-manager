package kubernetes

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net/netip"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"time"

	"github.com/cyberphone/json-canonicalization/go/src/webpki.org/jsoncanonicalizer"
	pb "github.com/ryan-mcd/strix-halo-manager/driver/internal/driverv1"
	"golang.org/x/sys/unix"
	"k8s.io/apimachinery/pkg/apis/meta/v1/unstructured"
)

const maxConfig = 1 << 20

var (
	uidFormat = regexp.MustCompile(`^[a-zA-Z0-9-]{1,128}$`)
	idFormat  = regexp.MustCompile(`^[a-z0-9][a-z0-9_-]{0,63}$`)
)

type config struct {
	APIHost            netip.Addr      `json:"api_host"`
	APIPort            uint16          `json:"api_port"`
	CAPath             string          `json:"ca_path"`
	TokenPath          string          `json:"token_path"`
	Journal            string          `json:"journal"`
	ProviderCredential string          `json:"provider_credential"`
	Workload           json.RawMessage `json:"workload"`
	Import             json.RawMessage `json:"import"`
	Plans              json.RawMessage `json:"plans"`
	ExistingClaimUID   *string         `json:"existing_claim_uid"`
	ServiceUID         string          `json:"service_uid"`
	// The same file can describe the old deployment. Gateway control belongs
	// to the controller and these fields are never used by the Go driver.
	GatewayControl    string `json:"gateway_control"`
	GatewayCredential string `json:"gateway_credential"`
}

type workloadConfig struct {
	Namespace    string     `json:"namespace"`
	Installation string     `json:"installation"`
	ServiceIP    netip.Addr `json:"service_cluster_ip"`
	ServicePort  uint16     `json:"service_port"`
	Storage      struct {
		Mode  string `json:"mode"`
		Claim string `json:"claim"`
	} `json:"storage"`
}

type templates struct {
	Plan          json.RawMessage            `json:"plan"`
	Deployment    *unstructured.Unstructured `json:"deployment"`
	Service       *unstructured.Unstructured `json:"service"`
	Claim         *unstructured.Unstructured `json:"claim"`
	RuntimeConfig *unstructured.Unstructured `json:"runtime_config"`
	Import        *unstructured.Unstructured `json:"import"`
	Verify        *unstructured.Unstructured `json:"verify"`
	Delete        *unstructured.Unstructured `json:"delete"`

	profile       pb.ProfileRef
	model         pb.RevisionRef
	modelDigest   string
	runtime       pb.RevisionRef
	runtimeDigest string
	alias         string
	adapter       string
}

func fingerprint(raw []byte) (string, error) {
	canonical, err := jsoncanonicalizer.Transform(raw)
	if err != nil {
		return "", err
	}
	sum := sha256.Sum256(canonical)
	return hex.EncodeToString(sum[:]), nil
}

func digest(value string, length int) bool {
	if len(value) != length || strings.ToLower(value) != value {
		return false
	}
	_, err := hex.DecodeString(value)
	return err == nil
}

func (t *templates) loadReferences() error {
	var plan struct {
		Profile struct{ ID, Alias string }
		Model   json.RawMessage
		Runtime json.RawMessage
	}
	if err := json.Unmarshal(t.Plan, &plan); err != nil {
		return err
	}
	var model struct{ Reference struct{ ID, Revision string } }
	var runtime struct {
		Reference struct{ ID, Revision string }
		Adapter   string
	}
	if err := json.Unmarshal(plan.Model, &model); err != nil {
		return err
	}
	if err := json.Unmarshal(plan.Runtime, &runtime); err != nil {
		return err
	}
	planHash, err := fingerprint(t.Plan)
	if err != nil {
		return err
	}
	modelHash, err := fingerprint(plan.Model)
	if err != nil {
		return err
	}
	runtimeHash, err := fingerprint(plan.Runtime)
	if err != nil {
		return err
	}
	if !idFormat.MatchString(plan.Profile.ID) || !idFormat.MatchString(plan.Profile.Alias) ||
		!idFormat.MatchString(model.Reference.ID) || !digest(model.Reference.Revision, 64) ||
		t.Deployment == nil || t.Service == nil || t.Import == nil || t.Verify == nil {
		return errors.New("invalid generated templates")
	}
	t.profile = pb.ProfileRef{Id: plan.Profile.ID, PlanSha256: planHash}
	t.model = pb.RevisionRef{Id: model.Reference.ID, Revision: model.Reference.Revision}
	t.modelDigest = modelHash
	t.runtime = pb.RevisionRef{Id: runtime.Reference.ID, Revision: runtime.Reference.Revision}
	t.runtimeDigest = runtimeHash
	t.alias, t.adapter = plan.Profile.Alias, runtime.Adapter
	return nil
}

func readLimited(r io.Reader, limit int64) ([]byte, error) {
	data, err := io.ReadAll(io.LimitReader(r, limit+1))
	if err == nil && int64(len(data)) > limit {
		return nil, errors.New("input exceeds size limit")
	}
	return data, err
}

func readFile(path string, limit int64) ([]byte, error) {
	// Open the target of a projected-volume symlink. Do not block on pipes.
	fd, err := unix.Open(path, unix.O_RDONLY|unix.O_CLOEXEC|unix.O_NONBLOCK, 0)
	if err != nil {
		return nil, err
	}
	f := os.NewFile(uintptr(fd), path)
	defer f.Close()
	meta, err := f.Stat()
	if err != nil || !meta.Mode().IsRegular() {
		return nil, errors.New("expected a regular configuration file")
	}
	return readLimited(f, limit)
}

func checkConfigFile(path string) error {
	if !filepath.IsAbs(path) || filepath.Clean(path) != path {
		return errors.New("approval file must have an absolute path")
	}
	canonical, err := filepath.EvalSymlinks(path)
	if err != nil {
		return err
	}
	for _, file := range []string{path, canonical} {
		for folder := filepath.Dir(file); ; folder = filepath.Dir(folder) {
			var info unix.Stat_t
			if unix.Stat(folder, &info) != nil || info.Mode&unix.S_IFMT != unix.S_IFDIR ||
				info.Uid != 0 && info.Uid != uint32(os.Geteuid()) ||
				info.Mode&0o022 != 0 && !(info.Uid == 0 && info.Mode&unix.S_ISVTX != 0) {
				return errors.New("approval path has an untrusted directory")
			}
			if folder == "/" {
				break
			}
		}
	}
	var info unix.Stat_t
	if unix.Stat(canonical, &info) != nil || info.Mode&unix.S_IFMT != unix.S_IFREG ||
		info.Uid != 0 && info.Uid != uint32(os.Geteuid()) || info.Mode&0o022 != 0 || info.Nlink != 1 {
		return errors.New("approval file has untrusted ownership or permissions")
	}
	return nil
}

func loadConfig(path, renderer string) (config, workloadConfig, map[string]*templates, error) {
	var c config
	var w workloadConfig
	if err := checkConfigFile(path); err != nil {
		return c, w, nil, err
	}
	raw, err := readFile(path, maxConfig)
	if err != nil {
		return c, w, nil, err
	}
	if _, err := jsoncanonicalizer.Transform(raw); err != nil {
		return c, w, nil, errors.New("invalid or duplicate approval fields")
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&c); err != nil {
		return c, w, nil, err
	}
	if err := json.Unmarshal(c.Workload, &w); err != nil {
		return c, w, nil, err
	}
	if !c.APIHost.IsValid() || c.APIHost.IsUnspecified() || c.APIHost.IsMulticast() || c.APIHost.Zone() != "" || c.APIPort == 0 ||
		!w.ServiceIP.IsPrivate() || w.ServiceIP.Is4In6() || w.ServiceIP.Zone() != "" || w.ServicePort == 0 || !uidFormat.MatchString(c.ServiceUID) ||
		w.Storage.Mode == "existing" && (c.ExistingClaimUID == nil || !uidFormat.MatchString(*c.ExistingClaimUID)) ||
		w.Storage.Mode == "provision" && c.ExistingClaimUID != nil {
		return c, w, nil, errors.New("invalid Kubernetes API, Service or claim identity")
	}
	for _, file := range []string{c.CAPath, c.TokenPath, c.Journal, c.ProviderCredential, renderer} {
		if !filepath.IsAbs(file) || filepath.Clean(file) != file {
			return c, w, nil, errors.New("driver paths must be absolute and clean")
		}
	}
	plans, err := renderPlans(context.Background(), c, renderer, nil)
	if err != nil {
		return c, w, nil, err
	}
	return c, w, plans, nil
}

func renderPlans(ctx context.Context, c config, renderer string, operator json.RawMessage) (map[string]*templates, error) {
	parameters := map[string]any{"workload": c.Workload, "import": c.Import, "plans": c.Plans}
	if operator != nil {
		parameters["operator_plans"] = []json.RawMessage{operator}
	}
	input, err := json.Marshal(parameters)
	if err != nil {
		return nil, err
	}
	ctx, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, renderer)
	cmd.Env = []string{"LC_ALL=C"}
	cmd.Stdin = bytes.NewReader(input)
	var out templateOutput
	cmd.Stdout = &out
	if err := cmd.Run(); err != nil {
		return nil, errors.New("Kubernetes template generation rejected the approval configuration")
	}
	var generated []templates
	if err := json.Unmarshal(out.Bytes(), &generated); err != nil || len(generated) > 64 || (operator != nil && len(generated) != 1) {
		return nil, errors.New("invalid generated Kubernetes approval configuration")
	}
	plans := make(map[string]*templates, len(generated))
	for i := range generated {
		t := &generated[i]
		if err := t.loadReferences(); err != nil || plans[t.profile.Id] != nil {
			return nil, errors.New("invalid generated profile")
		}
		plans[t.profile.Id] = t
	}
	return plans, nil
}

type templateOutput struct{ bytes.Buffer }

func (b *templateOutput) Write(p []byte) (int, error) {
	if len(p)+b.Len() > 8*maxConfig {
		return 0, errors.New("generated templates exceed size limit")
	}
	return b.Buffer.Write(p)
}

func (c config) origin() string {
	return "https://" + netip.AddrPortFrom(c.APIHost, c.APIPort).String()
}

func (c config) scope() (string, error) {
	raw, err := json.Marshal(map[string]any{
		"origin": c.origin(), "workload": c.Workload, "import": c.Import,
		"service_uid": c.ServiceUID, "existing_claim_uid": c.ExistingClaimUID,
	})
	if err != nil {
		return "", err
	}
	// Hash the canonical config rather than secrets. Rotating a credential
	// should not invalidate a journal.
	return fingerprint(raw)
}

func value(s *string) string {
	if s == nil {
		return ""
	}
	return *s
}

func readToken(path string) (string, error) {
	data, err := readFile(path, 16<<10)
	if err != nil {
		return "", err
	}
	token := strings.TrimSpace(string(data))
	if len(token) < 1 || strings.ContainsFunc(token, func(c rune) bool { return c < 33 || c > 126 }) {
		return "", errors.New("invalid Kubernetes credential")
	}
	return token, nil
}

func stringInt(n int64) string { return strconv.FormatInt(n, 10) }
