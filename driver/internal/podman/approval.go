package podman

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"io/fs"
	"math"
	"net/netip"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"syscall"

	"github.com/cyberphone/json-canonicalization/go/src/webpki.org/jsoncanonicalizer"
	"golang.org/x/sys/unix"
)

const (
	gib       = 1 << 30
	maxConfig = 1 << 20
)

var (
	idPattern         = regexp.MustCompile(`^[a-z0-9][a-z0-9_-]{0,63}$`)
	digestPattern     = regexp.MustCompile(`^[a-f0-9]{64}$`)
	imagePattern      = regexp.MustCompile(`^[a-z0-9][a-z0-9._:/-]{0,254}@sha256:[a-f0-9]{64}$`)
	renderPattern     = regexp.MustCompile(`^/dev/dri/renderD[0-9]{1,6}$`)
	cdiPattern        = regexp.MustCompile(`^amd\.com/gpu=[a-zA-Z0-9_.-]{1,64}$`)
	filePattern       = regexp.MustCompile(`^[a-zA-Z0-9._/-]{1,256}$`)
	commitPattern     = regexp.MustCompile(`^[a-f0-9]{40}$`)
	credentialPattern = regexp.MustCompile(`^[A-Za-z0-9_-]{32,256}$`)
)

type config struct {
	Socket            string            `json:"socket"`
	Installation      string            `json:"installation_id"`
	Journal           string            `json:"journal"`
	Artifacts         string            `json:"artifact_store"`
	ServingCredential string            `json:"serving_credential"`
	Provider          netip.AddrPort    `json:"provider"`
	ArtifactOwner     uint32            `json:"artifact_owner_uid"`
	Reserve           uint64            `json:"memory_reserve_bytes"`
	Overhead          uint64            `json:"runtime_overhead_bytes"`
	APIMode           string            `json:"api_mode"`
	Network           string            `json:"network"`
	PrivateNetwork    *privateNetwork   `json:"private_network"`
	Relabel           bool              `json:"selinux_shared_relabel"`
	GPU               gpuConfig         `json:"gpu"`
	Plans             []json.RawMessage `json:"plans"`
	OfflineSource     string            `json:"offline_source"`
	HubCA             *string           `json:"hub_ca_bundle"`
	OperatorHub       bool              `json:"operator_hub_gguf"`
	// Accepted from the old configuration during migration. Gateway control is
	// configured separately for the controller and is never used by this process.
	GatewayCredential string `json:"gateway_credential"`
	GatewayControl    string `json:"gateway_control"`
}

type gpuConfig struct {
	Kind        string `json:"kind"`
	Render      string `json:"render_node"`
	Name        string `json:"name"`
	SELinuxType string `json:"selinux_type"`
}

type privateNetwork struct {
	Name string     `json:"name"`
	ID   string     `json:"id"`
	IP   netip.Addr `json:"provider_ip"`
}

type reference struct {
	ID       string `json:"id"`
	Revision string `json:"revision"`
}

func (r reference) valid() bool {
	return idPattern.MatchString(r.ID) && digestPattern.MatchString(r.Revision)
}

type artifact struct {
	Path   string `json:"path"`
	Digest string `json:"digest"`
	Bytes  uint64 `json:"bytes"`
	Role   string `json:"role"`
}

type parameter struct {
	Min     int64 `json:"min"`
	Max     int64 `json:"max"`
	Default int64 `json:"default"`
}

type plan struct {
	Profile struct {
		Schema   int              `json:"schema"`
		ID       string           `json:"id"`
		Alias    string           `json:"alias"`
		Model    reference        `json:"model"`
		Runtime  reference        `json:"runtime"`
		Settings map[string]int64 `json:"settings"`
	} `json:"profile"`
	Model struct {
		Schema    int       `json:"schema"`
		Reference reference `json:"reference"`
		Format    string    `json:"format"`
		Source    struct {
			Kind   string `json:"kind"`
			Repo   string `json:"repo"`
			Commit string `json:"commit"`
			First  string `json:"first"`
		} `json:"source"`
		Files         []artifact `json:"files"`
		KV            *uint64    `json:"estimated_kv_bytes_per_token"`
		Compatibility []struct {
			Runtime  reference `json:"runtime"`
			Evidence string    `json:"evidence"`
		} `json:"compatibility"`
	} `json:"model"`
	Runtime struct {
		Schema       int                  `json:"schema"`
		Reference    reference            `json:"reference"`
		Image        string               `json:"image"`
		Adapter      string               `json:"adapter"`
		Target       string               `json:"target"`
		Formats      []string             `json:"formats"`
		Capabilities []string             `json:"capabilities"`
		Parameters   map[string]parameter `json:"parameters"`
	} `json:"runtime"`

	digest        string
	modelDigest   string
	runtimeDigest string
	raw           json.RawMessage
	runtimeRaw    json.RawMessage
	required      uint64
}

func hash(data []byte) string {
	sum := sha256.Sum256(data)
	return hex.EncodeToString(sum[:])
}

func decodeStrict(data []byte, value any) error {
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if err := decoder.Decode(value); err != nil {
		return err
	}
	if err := decoder.Decode(new(any)); err != io.EOF {
		return errors.New("unexpected trailing JSON")
	}
	return nil
}

func canonicalPath(path string) bool {
	canonical, err := filepath.EvalSymlinks(path)
	return err == nil && filepath.IsAbs(path) && canonical == path
}

// Require canonical paths and trusted ancestors for the administrator's file.
// Root-owned sticky directories can contain the private fixture directory.
func trustedConfig(path string) error {
	if !canonicalPath(path) {
		return errors.New("approval config path must be absolute and canonical")
	}
	for dir := filepath.Dir(path); ; dir = filepath.Dir(dir) {
		var stat unix.Stat_t
		if unix.Lstat(dir, &stat) != nil || stat.Mode&unix.S_IFMT != unix.S_IFDIR ||
			(stat.Uid != 0 && stat.Uid != uint32(os.Geteuid())) ||
			(stat.Mode&0o022 != 0 && (stat.Uid != 0 || stat.Mode&unix.S_ISVTX == 0)) {
			return errors.New("approval config parent is not trusted")
		}
		if dir == "/" {
			return nil
		}
	}
}

func openRegular(path string) (*os.File, unix.Stat_t, error) {
	var stat unix.Stat_t
	fd, err := unix.Open(path, unix.O_RDONLY|unix.O_CLOEXEC|unix.O_NOFOLLOW|unix.O_NONBLOCK, 0)
	if err != nil {
		return nil, stat, err
	}
	if err := unix.Fstat(fd, &stat); err != nil || stat.Mode&unix.S_IFMT != unix.S_IFREG || stat.Nlink != 1 {
		unix.Close(fd)
		return nil, stat, errors.New("expected a single-link regular file")
	}
	return os.NewFile(uintptr(fd), path), stat, nil
}

func readBounded(r io.Reader, limit int64) ([]byte, error) {
	body, err := io.ReadAll(io.LimitReader(r, limit+1))
	if err == nil && int64(len(body)) > limit {
		return nil, errors.New("response or file exceeds size limit")
	}
	return body, err
}

func loadConfig(path string) (config, map[string]*plan, string, error) {
	var c config
	if err := trustedConfig(path); err != nil {
		return c, nil, "", err
	}
	file, info, err := openRegular(path)
	if err != nil {
		return c, nil, "", err
	}
	defer file.Close()
	if (info.Uid != 0 && info.Uid != uint32(os.Geteuid())) || info.Mode&0o022 != 0 {
		return c, nil, "", errors.New("approval config is not trusted")
	}
	body, err := readBounded(file, maxConfig)
	if err != nil {
		return c, nil, "", err
	}
	// JCS validates duplicate object keys before the typed Go decoder reads them.
	if _, err = jsoncanonicalizer.Transform(body); err != nil {
		return c, nil, "", errors.New("approval config is not canonicalizable JSON")
	}
	if err = decodeStrict(body, &c); err != nil {
		return c, nil, "", err
	}
	if err := c.validate(); err != nil {
		return c, nil, "", err
	}
	plans := make(map[string]*plan, len(c.Plans))
	for _, raw := range c.Plans {
		p, err := parsePlan(raw, c)
		if err != nil {
			return c, nil, "", err
		}
		if !plansCompatible(plans, p) {
			return c, nil, "", errors.New("conflicting approved profile, model or runtime")
		}
		plans[p.Profile.ID] = p
	}
	credential, err := servingToken(c.ServingCredential)
	return c, plans, credential, err
}

func plansCompatible(plans map[string]*plan, candidate *plan) bool {
	if plans[candidate.Profile.ID] != nil {
		return false
	}
	for _, p := range plans {
		if p.Model.Reference == candidate.Model.Reference && p.modelDigest != candidate.modelDigest ||
			p.Runtime.Reference == candidate.Runtime.Reference && p.runtimeDigest != candidate.runtimeDigest {
			return false
		}
	}
	return true
}

func (c config) validate() error {
	if c.APIMode != "rootless" || !idPattern.MatchString(c.Installation) ||
		!canonicalPath(c.Socket) || !canonicalPath(c.Artifacts) || !canonicalPath(c.Journal) ||
		!canonicalPath(c.ServingCredential) || c.Reserve < 2*gib ||
		(c.OfflineSource != "" && !canonicalPath(c.OfflineSource)) ||
		(c.HubCA != nil && !canonicalPath(*c.HubCA)) || (c.OperatorHub && c.HubCA == nil) ||
		len(c.Plans) < 1 || len(c.Plans) > 64 || c.Provider.Port() == 0 ||
		(c.Network != "pasta" && c.Network != "bridge") {
		return errors.New("invalid rootless Podman configuration")
	}
	if c.PrivateNetwork == nil {
		if c.Provider.Addr() != netip.AddrFrom4([4]byte{127, 0, 0, 1}) {
			return errors.New("expected an IPv4 loopback provider")
		}
	} else {
		n := c.PrivateNetwork
		if c.Network != "bridge" || c.Provider.Port() != 8080 || !n.IP.Is4() || !n.IP.IsPrivate() ||
			c.Provider.Addr() != n.IP || !idPattern.MatchString(n.Name) || !digestPattern.MatchString(n.ID) {
			return errors.New("invalid approved private network")
		}
	}
	switch c.GPU.Kind {
	case "direct":
		if !renderPattern.MatchString(c.GPU.Render) || c.GPU.Name != "" {
			return errors.New("invalid render device")
		}
	case "cdi":
		if !cdiPattern.MatchString(c.GPU.Name) || c.GPU.Render != "" {
			return errors.New("invalid AMD CDI selector")
		}
	default:
		return errors.New("invalid GPU mode")
	}
	if c.GPU.SELinuxType != "" && c.GPU.SELinuxType != confinedROCmType {
		return errors.New("unsupported GPU SELinux type")
	}
	return nil
}

func parsePlan(raw []byte, c config) (*plan, error) {
	// Normalize the two fields the Rust catalog can omit while reading older
	// manifests. Preserve every other field in the immutable fingerprint.
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(raw, &fields); err != nil || len(fields) != 3 {
		return nil, errors.New("invalid approved plan fields")
	}
	var model map[string]json.RawMessage
	if err := json.Unmarshal(fields["model"], &model); err != nil || model == nil {
		return nil, errors.New("invalid approved model")
	}
	if model["compatibility"] == nil {
		model["compatibility"] = json.RawMessage(`[]`)
	}
	if model["estimated_kv_bytes_per_token"] == nil {
		model["estimated_kv_bytes_per_token"] = json.RawMessage(`null`)
	}
	modelJSON, err := canonicalValue(model)
	if err != nil {
		return nil, err
	}
	fields["model"] = modelJSON
	canonical, err := canonicalValue(fields)
	if err != nil {
		return nil, err
	}
	runtime, err := jsoncanonicalizer.Transform(fields["runtime"])
	if err != nil {
		return nil, err
	}
	var p plan
	if err := json.Unmarshal(canonical, &p); err != nil {
		return nil, err
	}
	p.digest = hash(canonical)
	p.modelDigest, p.runtimeDigest = hash(modelJSON), hash(runtime)
	p.raw, p.runtimeRaw = canonical, runtime
	if p.Profile.Schema != 1 || p.Model.Schema != 1 || p.Runtime.Schema != 1 ||
		!idPattern.MatchString(p.Profile.ID) || !idPattern.MatchString(p.Profile.Alias) ||
		!p.Profile.Model.valid() || !p.Profile.Runtime.valid() ||
		p.Profile.Model != p.Model.Reference || p.Profile.Runtime != p.Runtime.Reference ||
		!imagePattern.MatchString(p.Runtime.Image) ||
		len(p.Model.Files) < 1 || len(p.Model.Files) > 128 {
		return nil, errors.New("invalid approved plan")
	}
	if p.Model.Source.Kind != "offline" && p.Model.Source.Kind != "hugging_face" {
		return nil, errors.New("invalid approved artifact source")
	}
	if p.Model.KV != nil && (*p.Model.KV == 0 || *p.Model.KV > 4194304) {
		return nil, errors.New("invalid approved KV estimate")
	}
	for _, pair := range p.Model.Compatibility {
		if pair.Runtime == p.Runtime.Reference && pair.Evidence == "incompatible" {
			return nil, errors.New("model marked incompatible by approval policy")
		}
	}
	if len(p.Profile.Settings) != len(p.Runtime.Parameters) || len(p.Runtime.Parameters) > 24 {
		return nil, errors.New("approved settings do not match the runtime parameters")
	}
	for name, param := range p.Runtime.Parameters {
		value, ok := p.Profile.Settings[name]
		if !ok || !idPattern.MatchString(name) || param.Min < 0 || param.Max > 1_000_000 ||
			param.Default < param.Min || param.Default > param.Max || value < param.Min || value > param.Max {
			return nil, errors.New("invalid approved runtime parameter")
		}
	}
	var size uint64
	paths := make(map[string]bool)
	first := false
	for _, f := range p.Model.Files {
		if !fs.ValidPath(f.Path) || f.Path == "." || !filePattern.MatchString(f.Path) ||
			!digestPattern.MatchString(f.Digest) || paths[f.Path] || f.Bytes == 0 || f.Bytes > 160*gib-size {
			return nil, errors.New("invalid approved file manifest")
		}
		size += f.Bytes
		paths[f.Path] = true
		first = first || (f.Role == "weights" && f.Path == p.Model.Source.First)
	}
	if source := p.Model.Source; source.Kind == "hugging_face" &&
		(!fs.ValidPath(source.Repo) || !filePattern.MatchString(source.Repo) ||
			strings.Count(source.Repo, "/") != 1 || !commitPattern.MatchString(source.Commit) || !first) {
		return nil, errors.New("invalid pinned Hub source")
	}
	// A plan without a usable estimate can be listed, but admission must reject it.
	p.required, _ = p.memoryRequired(size, c.Overhead, c.Reserve)
	if _, _, err := p.command(); err != nil {
		return nil, err
	}
	return &p, nil
}

func canonicalValue(v any) ([]byte, error) {
	encoded, err := json.Marshal(v)
	if err != nil {
		return nil, err
	}
	return jsoncanonicalizer.Transform(encoded)
}

func (p *plan) memoryRequired(size, overhead, reserve uint64) (uint64, error) {
	memory, budget := size, uint64(p.Profile.Settings["memory_gib"])*gib
	_, hasBudget := p.Profile.Settings["memory_gib"]
	if budget == 0 && (p.Model.KV == nil || hasBudget) {
		return 0, errors.New("memory_estimate_unavailable")
	}
	if p.Model.KV != nil {
		context := uint64(p.Profile.Settings["context"])
		if context < 1 || *p.Model.KV > (math.MaxUint64-size)/context {
			return 0, errors.New("memory_estimate_unavailable")
		}
		memory += *p.Model.KV * context
	}
	memory = max(memory, budget)
	if p.Runtime.Adapter == "strata_qwen4_hip_v1" {
		// This adapter uses disk-backed experts under the approved cgroup limit.
		memory = budget
	}
	if overhead > math.MaxUint64-memory || reserve > math.MaxUint64-memory-overhead {
		return 0, errors.New("memory_estimate_unavailable")
	}
	return memory + overhead + reserve, nil
}

func servingToken(path string) (string, error) {
	file, info, err := openRegular(path)
	if err != nil {
		return "", err
	}
	defer file.Close()
	if (info.Uid != 0 && info.Uid != uint32(os.Geteuid())) || info.Mode&0o077 != 0 {
		return "", errors.New("provider credential is not private")
	}
	data, err := readBounded(file, 257)
	if err != nil {
		return "", err
	}
	value := strings.TrimSpace(string(data))
	if !credentialPattern.MatchString(value) {
		return "", errors.New("invalid provider credential")
	}
	return value, nil
}

func (c config) modelDir(p *plan) string {
	return filepath.Join(c.Artifacts, "models", p.Model.Reference.ID, p.Model.Reference.Revision)
}

func (c config) verifyFiles(ctx context.Context, p *plan) error {
	dir := c.modelDir(p)
	if !canonicalPath(dir) {
		return errors.New("invalid artifact directory")
	}
	root, err := os.OpenRoot(dir)
	if err != nil {
		return err
	}
	defer root.Close()
	files := make(map[string]artifact, len(p.Model.Files))
	dirs := map[string]bool{".": true}
	for _, f := range p.Model.Files {
		files[f.Path] = f
		for parent := filepath.Dir(f.Path); !dirs[parent]; parent = filepath.Dir(parent) {
			dirs[parent] = true
		}
	}
	err = fs.WalkDir(root.FS(), ".", func(path string, entry fs.DirEntry, err error) error {
		if err != nil {
			return err
		}
		if err := ctx.Err(); err != nil {
			return err
		}
		meta, err := root.Lstat(path)
		if err != nil {
			return err
		}
		stat, ok := meta.Sys().(*syscall.Stat_t)
		if !ok || stat.Uid != c.ArtifactOwner || meta.Mode().Perm()&0o022 != 0 {
			return errors.New("untrusted artifact owner or mode")
		}
		if meta.IsDir() && dirs[path] {
			return nil
		}
		f, ok := files[path]
		if !ok || !meta.Mode().IsRegular() || stat.Nlink != 1 || uint64(meta.Size()) != f.Bytes {
			return errors.New("artifact layout or size differs from approval")
		}
		file, err := root.OpenFile(path, os.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK, 0)
		if err != nil {
			return err
		}
		defer file.Close()
		if opened, err := file.Stat(); err != nil || !sameArtifact(meta, opened) {
			return errors.New("artifact changed during verification")
		}
		capture := p.Model.Format == "hf_snapshot" &&
			(path == "config.json" || path == "tokenizer_config.json" || path == "model.safetensors.index.json")
		if capture && f.Bytes > 4<<20 {
			return errors.New("snapshot metadata exceeds size limit")
		}
		sum := sha256.New()
		var metadata bytes.Buffer
		var total uint64
		buf := make([]byte, 128*1024)
		for {
			if err := ctx.Err(); err != nil {
				return err
			}
			n, err := file.Read(buf)
			total += uint64(n)
			if total > f.Bytes {
				return errors.New("artifact grew during verification")
			}
			sum.Write(buf[:n])
			if capture {
				metadata.Write(buf[:n])
			}
			if err == io.EOF {
				break
			}
			if err != nil {
				return err
			}
		}
		if after, err := file.Stat(); err != nil || !sameArtifact(meta, after) || total != f.Bytes ||
			hex.EncodeToString(sum.Sum(nil)) != f.Digest {
			return fmt.Errorf("artifact digest mismatch for %s", path)
		}
		if capture && !p.verifySnapshotMetadata(path, metadata.Bytes()) {
			return errors.New("invalid snapshot metadata")
		}
		delete(files, path)
		return nil
	})
	if err == nil && len(files) != 0 {
		return errors.New("approved files are missing")
	}
	return err
}

func sameArtifact(before, after fs.FileInfo) bool {
	a, aOK := before.Sys().(*syscall.Stat_t)
	b, bOK := after.Sys().(*syscall.Stat_t)
	return aOK && bOK && os.SameFile(before, after) && a.Uid == b.Uid && b.Nlink == 1 &&
		a.Mode == b.Mode && a.Size == b.Size && a.Mtim == b.Mtim && a.Ctim == b.Ctim
}

func (p *plan) verifySnapshotMetadata(name string, bytes []byte) bool {
	var metadata map[string]json.RawMessage
	if json.Unmarshal(bytes, &metadata) != nil || metadata == nil ||
		metadata["auto_map"] != nil || metadata["custom_pipelines"] != nil {
		return false
	}
	if name != "model.safetensors.index.json" {
		return true
	}
	var mapping map[string]string
	if json.Unmarshal(metadata["weight_map"], &mapping) != nil || mapping == nil {
		return false
	}
	want := make(map[string]bool)
	for _, file := range p.Model.Files {
		if file.Role == "weights" {
			want[file.Path] = false
		}
	}
	for _, file := range mapping {
		if _, ok := want[file]; !ok {
			return false
		}
		want[file] = true
	}
	for _, present := range want {
		if !present {
			return false
		}
	}
	return true
}
