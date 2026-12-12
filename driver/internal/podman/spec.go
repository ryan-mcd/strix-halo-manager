package podman

import (
	_ "embed"
	"encoding/json"
	"errors"
	"fmt"
	"net/netip"
	"os"
	"path"
	"slices"
	"strconv"
	"strings"

	"github.com/ryan-mcd/strix-halo-manager/driver/internal/runtimeoptions"
	"golang.org/x/sys/unix"
)

const (
	installationLabel = "io.strix-manager.installation"
	operationLabel    = "io.strix-manager.operation"
	networkLabel      = "io.strix-manager.network-id"
	providerKey       = "/run/secrets/ai-box-api-key"
	qwen4ProviderKey  = "/run/strix-api-key"
	confinedROCmType  = "strix_rocm.process"
)

// These reviewed launchers mirror the existing Rust direct Podman backend.
//
//go:embed vllm.py
var vllmLauncher string

//go:embed strata.py
var strataLauncher string

func (p *plan) command() (string, []string, error) {
	context := p.Profile.Settings["context"]
	if context < 512 || context > 131072 || !slices.Contains(p.Runtime.Formats, p.Model.Format) {
		return "", nil, errors.New("unsupported approved runtime settings")
	}
	ctx, alias := strconv.FormatInt(context, 10), p.Profile.Alias
	if _, hasMTP := p.Profile.Settings["mtp"]; hasMTP &&
		p.Runtime.Adapter != "strata_hip_v1" && p.Runtime.Adapter != "strata_qwen4_hip_v1" &&
		p.Runtime.Adapter != "strata_flash_next_hip_v1" {
		return "", nil, errors.New("MTP setting is unsupported by the runtime")
	}
	switch p.Runtime.Adapter {
	case "ai_box_gguf_v1", "llama_cpp_local_v1":
		return p.ggufCommand(ctx, alias)
	case "vllm_rocm_v1":
		if p.Model.Format != "hf_snapshot" || !p.snapshotLayout() {
			return "", nil, errors.New("unsupported snapshot layout")
		}
		parallel, gpu := p.Profile.Settings["parallel"], p.Profile.Settings["gpu_memory_percent"]
		if parallel < 1 || parallel > 16 || gpu < 5 || gpu > 95 {
			return "", nil, errors.New("unsupported vLLM settings")
		}
		args, err := p.tune([]string{"-c", vllmLauncher, "vllm_rocm_v1",
			"--model", "/models", "--tokenizer", "/models", "--served-model-name", alias,
			"--host", "0.0.0.0", "--port", "8080", "--max-model-len", ctx,
			"--max-num-seqs", strconv.FormatInt(parallel, 10), "--tensor-parallel-size", "1",
			"--gpu-memory-utilization", fmt.Sprintf("0.%02d", gpu), "--load-format", "safetensors"}, false)
		entry := "/opt/venv/bin/python"
		if slices.Contains(p.Runtime.Capabilities, "vllm_python314") {
			entry = "/usr/bin/python3.14"
		}
		return entry, args, err
	case "strata_hip_v1":
		return p.strataCommand(ctx, alias)
	case "strata_flash_next_hip_v1":
		return p.strataFlashNextCommand(ctx, alias)
	case "strata_qwen4_hip_v1":
		return p.strataQwen4Command(ctx, alias)
	case "strata_inkling_hip_v1":
		if context > 32_768 || p.Runtime.Target != "gfx1151" || p.Model.Format != "gguf" ||
			len(p.Model.Files) != 1 || p.Model.Files[0].Role != "weights" ||
			p.Profile.Settings["memory_gib"] < 36 || p.Profile.Settings["memory_gib"] > 124 {
			return "", nil, errors.New("unsupported Inkling Strata settings")
		}
		weights := p.Model.Files[0].Path
		if strings.Contains(weights, "/") || strings.Contains(weights, "-of-") || !strings.HasSuffix(weights, ".gguf") ||
			p.Model.Source.Kind == "hugging_face" && p.Model.Source.First != weights {
			return "", nil, errors.New("unsupported Inkling Strata layout")
		}
		args := []string{
			"/opt/strata/launch-inkling.py", "--credential-file", qwen4ProviderKey, alias, ctx,
		}
		if weights != "Inkling-2-Mini-UD-Q8_K_XL.gguf" ||
			p.Model.Files[0].Digest != "2da51788d43a17e1f033bec420fa83ba9cb87ac1f0130dc9135a4d2ed2678b68" {
			args = append(args, "--weights", weights)
		}
		args, err := p.tune(args, false)
		return "/opt/strata/control/python/bin/python3", args, err
	default:
		return "", nil, errors.New("unsupported Podman runtime adapter")
	}
}

func (p *plan) tune(args []string, draft bool) ([]string, error) {
	return runtimeoptions.Apply(p.Runtime.Adapter, p.Runtime.Capabilities, p.Profile.Settings, draft, args)
}

func (p *plan) ggufCommand(ctx, alias string) (string, []string, error) {
	if p.Model.Format != "gguf" {
		return "", nil, errors.New("expected a GGUF plan")
	}
	var weights []string
	sidecars := map[string]string{}
	for _, f := range p.Model.Files {
		if !strings.HasSuffix(f.Path, ".gguf") {
			return "", nil, errors.New("unexpected GGUF artifact")
		}
		switch f.Role {
		case "weights":
			weights = append(weights, f.Path)
		case "draft", "vision":
			if p.Model.Source.Kind != "offline" || sidecars[f.Role] != "" {
				return "", nil, errors.New("unsupported GGUF sidecar")
			}
			sidecars[f.Role] = "/models/" + f.Path
		default:
			return "", nil, errors.New("unsupported GGUF artifact role")
		}
	}
	if len(weights) == 0 {
		return "", nil, errors.New("missing GGUF weights")
	}
	if len(weights) > 1 {
		first := fmt.Sprintf("-00001-of-%05d.gguf", len(weights))
		stem, ok := strings.CutSuffix(weights[0], first)
		for index, name := range weights {
			if !ok || name != fmt.Sprintf("%s-%05d-of-%05d.gguf", stem, index+1, len(weights)) {
				return "", nil, errors.New("incomplete or unordered GGUF shards")
			}
		}
	}
	entry := "/usr/bin/llama-server"
	if p.Runtime.Adapter == "llama_cpp_local_v1" {
		entry = "/usr/local/bin/llama-server"
	}
	args := []string{"--model", "/models/" + weights[0], "--alias", alias, "--metrics",
		"--host", "0.0.0.0", "--port", "8080", "--ctx-size", ctx, "--parallel", "1",
		"--n-gpu-layers", "999", "--flash-attn", "on", "--load-mode", "none",
		"--api-key-file", providerKey, "--no-webui", "--no-slots"}
	switch p.Profile.Settings["speculation"] {
	case 1:
		args = append(args, "--spec-type", "none")
	case 2:
		args = append(args, "--spec-type", "ngram-simple")
	default:
		if draft := sidecars["draft"]; draft != "" {
			args = append(args, "--spec-type", "draft-simple", "--model-draft", draft)
		}
	}
	if vision := sidecars["vision"]; vision != "" {
		args = append(args, "--mmproj", vision)
	}
	args, err := p.tune(args, false)
	return entry, args, err
}

func (p *plan) snapshotLayout() bool {
	names := map[string]bool{}
	weights := 0
	for _, f := range p.Model.Files {
		if strings.Contains(f.Path, "/") {
			return false
		}
		switch f.Role {
		case "weights":
			if path.Ext(f.Path) != ".safetensors" {
				return false
			}
			weights++
		case "config", "tokenizer", "vision":
			if !slices.Contains([]string{".json", ".txt", ".model", ".tiktoken"}, path.Ext(f.Path)) {
				return false
			}
		default:
			return false
		}
		names[f.Path] = true
	}
	return weights > 0 && (weights == 1 || names["model.safetensors.index.json"]) &&
		names["config.json"] && names["tokenizer_config.json"] &&
		(names["tokenizer.json"] || names["tokenizer.model"] || (names["vocab.json"] && names["merges.txt"]))
}

func (p *plan) strataCommand(ctx, alias string) (string, []string, error) {
	parallel := p.Profile.Settings["parallel"]
	if p.Model.Format != "strata_pack" || parallel < 1 || parallel > 8 {
		return "", nil, errors.New("unsupported Strata settings")
	}
	required := []string{"dense.gguf", "ple.gguf", "pack/dense.bin", "pack/index.txt",
		"pack/experts.bin", "pack/native_experts.txt", "pack/tokenizer/vocab.json",
		"pack/tokenizer/merges.txt", "pack/tokenizer/token_type.json", "pack/tokenizer/tokenizer.json"}
	names := map[string]bool{}
	draft := false
	for _, f := range p.Model.Files {
		regular := (slices.Contains(required, f.Path) || slices.Contains([]string{
			"embd.gguf", "pack/tokenizer/chat_template.jinja", "pack/hadamard.txt",
		}, f.Path)) && slices.Contains([]string{"weights", "config", "tokenizer"}, f.Role)
		isDraft := f.Role == "draft" && strings.HasPrefix(f.Path, "draft/") &&
			slices.Contains([]string{".bin", ".txt", ".json"}, path.Ext(f.Path))
		if !regular && !isDraft {
			return "", nil, errors.New("unsupported Strata artifact")
		}
		draft = draft || isDraft
		names[f.Path] = true
	}
	for _, name := range required {
		if !names[name] {
			return "", nil, errors.New("incomplete Strata layout")
		}
	}
	args := []string{"--pack", "/models/pack", "--native", "/models/dense.gguf",
		"--native-dense-gguf", "/models/dense.gguf", "--ple-gguf", "/models/ple.gguf",
		"--max-context", ctx, "--prefill", "auto"}
	if names["embd.gguf"] {
		args = append(args, "--embd-gguf", "/models/embd.gguf")
	}
	if draft && (!names["draft/index.txt"] || !names["draft/experts.bin"]) {
		return "", nil, errors.New("incomplete Strata draft layout")
	}
	drafting, err := p.strataDrafting(draft)
	if err != nil {
		return "", nil, err
	}
	if drafting == "mtp" {
		args = append(args, "--mtp", "/models/draft", "--spec", "4")
	}
	args, err = p.tune(args, drafting == "mtp")
	if err != nil {
		return "", nil, err
	}
	binDir := "/opt/strata/components/engine/0.1.72-linux-x86_64-hip-halo"
	value, err := json.Marshal(map[string]any{"exe": binDir + "/strata", "args": args,
		"cwd": "/tmp", "tokenizer": "/models/pack/tokenizer", "model_name": alias,
		"lib_dirs": []string{binDir}, "family": "qwen", "backend": "hip", "drafting": drafting,
		"api_monitor": false, "parallel": parallel, "max_queue": 16, "queue_timeout": 30})
	return "/opt/strata/terminal/python/bin/python3", []string{"-c", strataLauncher, string(value)}, err
}

func (p *plan) strataFlashNextCommand(ctx, alias string) (string, []string, error) {
	parallel, memory, context := p.Profile.Settings["parallel"], p.Profile.Settings["memory_gib"], p.Profile.Settings["context"]
	if p.Model.Format != "strata_flash_next_pack_v1" || p.Model.Source.Kind != "offline" ||
		p.Runtime.Target != "gfx1151" || parallel < 1 || parallel > 8 ||
		memory < 36 || memory > 124 || context < 512 || context > 131072 {
		return "", nil, errors.New("unsupported Flash Next Strata settings")
	}
	required := map[string]string{
		"pack/dense.bin": "weights", "pack/index.txt": "config", "pack/native_experts.txt": "config",
		"pack/tokenizer/vocab.json": "tokenizer", "pack/tokenizer/merges.txt": "tokenizer",
		"pack/tokenizer/token_type.json": "tokenizer", "pack/tokenizer/tokenizer.json": "tokenizer",
		"pack/tokenizer/chat_template.jinja": "tokenizer",
	}
	draft := map[string]struct{}{"draft/dense.bin": {}, "draft/dense.txt": {}, "draft/experts.bin": {}}
	hasDraft := false
	var ggufs []string
	for _, file := range p.Model.Files {
		if role, expected := required[file.Path]; expected && role == file.Role {
			delete(required, file.Path)
			continue
		}
		if _, expected := draft[file.Path]; expected && file.Role == "draft" {
			delete(draft, file.Path)
			hasDraft = true
			continue
		}
		switch {
		case file.Role == "weights" && !strings.Contains(file.Path, "/") && strings.HasSuffix(file.Path, ".gguf"):
			ggufs = append(ggufs, file.Path)
		case file.Path == "pack/hadamard.txt" && file.Role == "config":
		case (file.Path == "draft/draft_vocab.bin" || file.Path == "draft/experts.txt") && file.Role == "draft":
			hasDraft = true
		default:
			return "", nil, errors.New("unsupported Flash Next Strata layout")
		}
	}
	if len(required) != 0 || hasDraft && len(draft) != 0 || len(ggufs) == 0 || len(ggufs) > 128 {
		return "", nil, errors.New("incomplete Flash Next Strata layout")
	}
	slices.Sort(ggufs)
	if len(ggufs) == 1 {
		if strings.Contains(ggufs[0], "-of-") {
			return "", nil, errors.New("incomplete Flash Next GGUF shards")
		}
	} else {
		first := fmt.Sprintf("-00001-of-%05d.gguf", len(ggufs))
		stem, ok := strings.CutSuffix(ggufs[0], first)
		for index, name := range ggufs {
			if !ok || stem == "" || name != fmt.Sprintf("%s-%05d-of-%05d.gguf", stem, index+1, len(ggufs)) {
				return "", nil, errors.New("incomplete Flash Next GGUF shards")
			}
		}
	}
	drafting, err := p.strataDrafting(hasDraft)
	if err != nil {
		return "", nil, err
	}
	args := []string{"/opt/strata/launch-flash-next.py", "--credential-file", qwen4ProviderKey,
		alias, ctx, strconv.FormatInt(parallel, 10), drafting}
	if ggufs[0] != "Qwen3.8-Flash-Next-UD-IQ2_XS-00001-of-00003.gguf" {
		args = append(args, "--weights", ggufs[0])
	}
	args, err = p.tune(args, drafting == "mtp")
	return "/opt/strata/control/python/bin/python3", args, err
}

func (p *plan) strataQwen4Command(ctx, alias string) (string, []string, error) {
	parallel := p.Profile.Settings["parallel"]
	memory := p.Profile.Settings["memory_gib"]
	if p.Model.Format != "strata_qwen4_pack_v1" || p.Model.Source.Kind != "offline" ||
		p.Runtime.Target != "gfx1151" || parallel < 1 || parallel > 8 || memory < 36 || memory > 124 {
		return "", nil, errors.New("unsupported Qwen4 Strata settings")
	}
	expected := map[string]string{
		"dense.gguf": "weights", "ple.gguf": "weights", "expert-profile.bin": "config",
		"pack/dense.bin": "weights", "pack/index.txt": "config", "pack/native_experts.txt": "config",
		"pack/tokenizer/vocab.json": "tokenizer", "pack/tokenizer/merges.txt": "tokenizer",
		"pack/tokenizer/token_type.json": "tokenizer", "pack/tokenizer/tokenizer.json": "tokenizer",
		"pack/tokenizer/chat_template.jinja": "tokenizer",
	}
	hasDraft := false
	for _, file := range p.Model.Files {
		if file.Role == "draft" {
			hasDraft = true
			for _, name := range []string{"dense.bin", "dense.txt", "experts.bin", "experts.txt"} {
				expected["draft/"+name] = "draft"
			}
			break
		}
	}
	for _, file := range p.Model.Files {
		if role, exists := expected[file.Path]; !exists || role != file.Role {
			return "", nil, errors.New("unsupported Qwen4 Strata layout")
		}
		delete(expected, file.Path)
	}
	if len(expected) != 0 {
		return "", nil, errors.New("incomplete Qwen4 Strata layout")
	}
	drafting, err := p.strataDrafting(hasDraft)
	if err != nil {
		return "", nil, err
	}
	args, err := p.tune([]string{
		"/opt/strata/launch-qwen4.py", "--credential-file", qwen4ProviderKey,
		alias, ctx, strconv.FormatInt(parallel, 10), drafting,
	}, drafting == "mtp")
	return "/opt/strata/control/python/bin/python3", args, err
}

func (p *plan) strataDrafting(hasDraft bool) (string, error) {
	if value, declared := p.Profile.Settings["mtp"]; declared {
		switch value {
		case 0:
			return "off", nil
		case 1:
			if !hasDraft {
				return "", errors.New("MTP requires a Strata draft pack")
			}
		default:
			return "", errors.New("invalid MTP value")
		}
	}
	if hasDraft {
		return "mtp", nil
	}
	return "off", nil
}

type mount struct {
	Type        string   `json:"type"`
	Source      string   `json:"source"`
	Destination string   `json:"destination"`
	Options     []string `json:"options"`
}

type portMapping struct {
	HostIP        string `json:"host_ip"`
	HostPort      uint16 `json:"host_port"`
	ContainerPort int    `json:"container_port"`
	Range         int    `json:"range"`
	Protocol      string `json:"protocol"`
}

type device struct {
	Path     string `json:"path"`
	Type     string `json:"type"`
	Major    uint32 `json:"major"`
	Minor    uint32 `json:"minor"`
	FileMode uint32 `json:"fileMode"`
}

type resourceLimits struct {
	Memory struct {
		Limit int64 `json:"limit"`
	} `json:"memory"`
}

type spec struct {
	Name            string                 `json:"name"`
	Image           string                 `json:"image"`
	User            string                 `json:"user,omitempty"`
	Entrypoint      []string               `json:"entrypoint"`
	Command         []string               `json:"command"`
	Labels          map[string]string      `json:"labels"`
	NoNewPrivileges bool                   `json:"no_new_privileges"`
	CapDrop         []string               `json:"cap_drop"`
	ReadOnly        bool                   `json:"read_only_filesystem"`
	WritableTmpfs   bool                   `json:"read_write_tmpfs"`
	NetNS           map[string]string      `json:"netns"`
	Ports           []portMapping          `json:"portmappings,omitempty"`
	Networks        map[string]networkSpec `json:"networks,omitempty"`
	Env             map[string]string      `json:"env"`
	ShmSize         int64                  `json:"shm_size"`
	Mounts          []mount                `json:"mounts"`
	Devices         []device               `json:"devices,omitempty"`
	GPUs            []string               `json:"gpus,omitempty"`
	ResourceLimits  *resourceLimits        `json:"resource_limits,omitempty"`
	SELinuxOptions  []string               `json:"selinux_opts,omitempty"`
}

type networkSpec struct {
	IPs []netip.Addr `json:"static_ips"`
	MAC string       `json:"static_mac"`
}

func (n privateNetwork) mac() string {
	ip := n.IP.As4()
	return fmt.Sprintf("02:53:%02x:%02x:%02x:%02x", ip[0], ip[1], ip[2], ip[3])
}

func (c config) launchSpec(p *plan, nonce string) (spec, error) {
	entrypoint, args, err := p.command()
	if err != nil {
		return spec{}, err
	}
	packagedStrata := p.Runtime.Adapter == "strata_qwen4_hip_v1" || p.Runtime.Adapter == "strata_inkling_hip_v1" ||
		p.Runtime.Adapter == "strata_flash_next_hip_v1"
	credentialPath := providerKey
	if packagedStrata {
		// Distro-managed mounts can make /run/secrets read-only before crun binds a file there.
		credentialPath = qwen4ProviderKey
	}
	s := spec{
		Name: "strix-" + c.Installation, Image: p.Runtime.Image, Entrypoint: []string{entrypoint}, Command: args,
		Labels:          map[string]string{installationLabel: c.Installation, operationLabel: nonce},
		NoNewPrivileges: true, CapDrop: []string{"ALL"}, ReadOnly: true, WritableTmpfs: true,
		NetNS: map[string]string{"nsmode": c.Network}, ShmSize: gib,
		Env: map[string]string{"HOME": "/tmp", "HF_HUB_OFFLINE": "1", "TRANSFORMERS_OFFLINE": "1",
			"PYTHONNOUSERSITE": "1"},
		Mounts: []mount{
			{Type: "bind", Source: c.modelDir(p), Destination: "/models", Options: []string{"rbind", "ro", "nosuid", "nodev"}},
			{Type: "bind", Source: c.ServingCredential, Destination: credentialPath, Options: []string{"bind", "ro", "nosuid", "nodev"}},
		},
	}
	if c.Relabel {
		for i := range s.Mounts {
			s.Mounts[i].Options = append(s.Mounts[i].Options, "z")
		}
	}
	if packagedStrata {
		// Container root maps to the unprivileged service account that owns the private store.
		s.User = "0:0"
		s.ResourceLimits = &resourceLimits{}
		s.ResourceLimits.Memory.Limit = p.Profile.Settings["memory_gib"] * gib
	}
	if c.GPU.SELinuxType != "" && (packagedStrata || p.Runtime.Adapter == "vllm_rocm_v1") {
		s.SELinuxOptions = []string{"type:" + c.GPU.SELinuxType}
	}
	if n := c.PrivateNetwork; n != nil {
		s.Labels[networkLabel] = n.ID
		s.Networks = map[string]networkSpec{n.Name: {IPs: []netip.Addr{n.IP}, MAC: n.mac()}}
	} else {
		s.Ports = []portMapping{{HostIP: "127.0.0.1", HostPort: c.Provider.Port(), ContainerPort: 8080, Range: 1, Protocol: "tcp"}}
	}
	if c.GPU.Kind == "cdi" {
		s.GPUs = []string{c.GPU.Name}
		return s, nil
	}
	for _, path := range []string{"/dev/kfd", c.GPU.Render} {
		var stat unix.Stat_t
		if unix.Lstat(path, &stat) != nil || stat.Mode&unix.S_IFMT != unix.S_IFCHR {
			return spec{}, errors.New("podman_gpu_unavailable")
		}
		s.Devices = append(s.Devices, device{Path: path, Type: "c", Major: unix.Major(uint64(stat.Rdev)), Minor: unix.Minor(uint64(stat.Rdev)), FileMode: stat.Mode & 0o777})
	}
	return s, nil
}

func hostMemInfo() ([]byte, error) { return os.ReadFile("/proc/meminfo") }
