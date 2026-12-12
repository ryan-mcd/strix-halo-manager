package podman

import (
	"encoding/json"
	"math"
	"net/netip"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestQwen4StrataApproval(t *testing.T) {
	model, err := os.ReadFile("../../../fixtures/strata-qwen4.model.json")
	if err != nil {
		t.Fatal(err)
	}
	var p plan
	if err := json.Unmarshal(model, &p.Model); err != nil {
		t.Fatal(err)
	}
	p.Runtime.Adapter, p.Runtime.Target = "strata_qwen4_hip_v1", "gfx1151"
	p.Runtime.Formats = []string{"strata_qwen4_pack_v1"}
	p.Profile.Alias = "qwen4-handoff"
	p.Profile.Settings = map[string]int64{"context": 2048, "parallel": 1, "memory_gib": 36}
	exe, args, err := p.command()
	if err != nil || exe != "/opt/strata/control/python/bin/python3" || !slices.Equal(args,
		[]string{"/opt/strata/launch-qwen4.py", "--credential-file", "/run/strix-api-key", "qwen4-handoff", "2048", "1", "mtp"}) {
		t.Fatalf("unexpected Qwen4 launch: %s %v %v", exe, args, err)
	}
	c := config{
		Provider: netip.MustParseAddrPort("127.0.0.1:18080"),
		GPU:      gpuConfig{Kind: "cdi", Name: "amd.com/gpu=0", SELinuxType: confinedROCmType},
	}
	spec, err := c.launchSpec(&p, "test")
	if err != nil || spec.User != "0:0" || !slices.Equal(spec.SELinuxOptions, []string{"type:strix_rocm.process"}) ||
		spec.ResourceLimits == nil || spec.ResourceLimits.Memory.Limit != 36*gib || !spec.NoNewPrivileges {
		t.Fatalf("unexpected Qwen4 workload constraints: %+v %v", spec, err)
	}
	if spec.Mounts[1].Destination != "/run/strix-api-key" || !slices.Contains(spec.Mounts[1].Options, "ro") {
		t.Fatalf("unexpected Qwen4 credential mount: %+v", spec.Mounts[1])
	}
	p.Profile.Settings["mtp"] = 0
	_, args, err = p.command()
	if err != nil || args[len(args)-1] != "off" {
		t.Fatalf("explicit MTP off with a complete pack: %v %v", args, err)
	}
	files := p.Model.Files
	p.Model.Files = slices.DeleteFunc(slices.Clone(files), func(f artifact) bool { return f.Path == "draft/experts.txt" })
	if _, _, err := p.command(); err == nil {
		t.Fatal("accepted partial MTP pack")
	}
	p.Model.Files = slices.DeleteFunc(slices.Clone(files), func(f artifact) bool { return f.Role == "draft" })
	p.Profile.Settings["mtp"] = 1
	if _, _, err := p.command(); err == nil {
		t.Fatal("accepted MTP on without a draft pack")
	}
	delete(p.Profile.Settings, "mtp")
	_, args, err = p.command()
	if err != nil || args[len(args)-1] != "off" {
		t.Fatalf("unexpected Qwen4 launch without MTP: %v %v", args, err)
	}
	p.Model.Files = files
	if required, err := p.memoryRequired(60*gib, gib, 2*gib); err != nil || required != 39*gib {
		t.Fatalf("disk-backed memory budget: %d %v", required, err)
	}
	p.Runtime.Adapter = "strata_hip_v1"
	if _, _, err := p.command(); err == nil {
		t.Fatal("accepted Qwen4 pack for Flash Next engine")
	}
}

func TestFlashNextStrataApproval(t *testing.T) {
	var p plan
	for name, destination := range map[string]any{
		"strata-qwen4.model.json":        &p.Model,
		"strata-flash-next.runtime.json": &p.Runtime,
	} {
		data, err := os.ReadFile("../../../fixtures/" + name)
		if err != nil {
			t.Fatal(err)
		}
		if err := json.Unmarshal(data, destination); err != nil {
			t.Fatal(err)
		}
	}
	p.Model.Format = "strata_flash_next_pack_v1"
	p.Model.Files = slices.DeleteFunc(p.Model.Files, func(file artifact) bool {
		return !strings.HasPrefix(file.Path, "pack/")
	})
	for _, path := range []string{
		"Flash-Next-Finetune-IQ2-00001-of-00003.gguf",
		"Flash-Next-Finetune-IQ2-00002-of-00003.gguf",
		"Flash-Next-Finetune-IQ2-00003-of-00003.gguf",
	} {
		p.Model.Files = append(p.Model.Files, artifact{Path: path, Role: "weights"})
	}
	p.Profile.Alias = "flash-next-test"
	p.Profile.Settings = make(map[string]int64, len(p.Runtime.Parameters))
	for name, bounds := range p.Runtime.Parameters {
		p.Profile.Settings[name] = bounds.Default
	}
	p.Profile.Settings["prefill_chunk"] = 512
	entry, args, err := p.command()
	if err != nil || entry != "/opt/strata/control/python/bin/python3" || len(args) < 7 || !slices.Equal(args[:7],
		[]string{"/opt/strata/launch-flash-next.py", "--credential-file", "/run/strix-api-key", "flash-next-test", "2048", "1", "off"}) {
		t.Fatalf("unexpected Flash Next launch: %s %v %v", entry, args, err)
	}
	i := slices.Index(args, "--prefill")
	if i == -1 || i+1 >= len(args) || args[i+1] != "512" {
		t.Fatalf("prefill tuning did not reach the Flash Next launcher: %v", args)
	}
	i = slices.Index(args, "--weights")
	if i == -1 || i+1 >= len(args) || args[i+1] != "Flash-Next-Finetune-IQ2-00001-of-00003.gguf" {
		t.Fatalf("approved GGUF basename did not reach the Flash Next launcher: %v", args)
	}
	p.Profile.Settings["mtp"] = 1
	if _, _, err := p.command(); err == nil {
		t.Fatal("accepted MTP without a draft pack")
	}
	withDraft := p
	withDraft.Model.Files = append(slices.Clone(p.Model.Files),
		artifact{Path: "draft/dense.bin", Role: "draft"},
		artifact{Path: "draft/dense.txt", Role: "draft"},
		artifact{Path: "draft/experts.bin", Role: "draft"},
	)
	p.Profile.Settings["mtp_draft_tokens"] = 1
	if _, _, err := withDraft.command(); err == nil {
		t.Fatal("accepted a one-token verify window for a native IQ pack")
	}
	p.Profile.Settings["mtp_draft_tokens"] = 2
	if _, draftArgs, err := withDraft.command(); err != nil || !slices.Contains(draftArgs, "mtp") {
		t.Fatalf("rejected the complete Flash Next draft pack: %v %v", draftArgs, err)
	}
	delete(p.Profile.Settings, "mtp_draft_tokens")
	delete(p.Profile.Settings, "mtp")
	p.Model.Files = p.Model.Files[:len(p.Model.Files)-1]
	if _, _, err := p.command(); err == nil {
		t.Fatal("accepted Flash Next without the PLE shard")
	}
}

func TestMemoryAdmissionEstimate(t *testing.T) {
	kv := uint64(1024 * 1024)
	for _, test := range []struct {
		name       string
		kv         *uint64
		budget     int64
		configured bool
		want       uint64
	}{
		{name: "artifact plus KV", kv: &kv, want: 6 * gib},
		{name: "approved larger budget", kv: &kv, budget: 5, configured: true, want: 8 * gib},
		{name: "artifact floor without KV", budget: 1, configured: true, want: 5 * gib},
		{name: "unavailable estimate"},
		{name: "invalid configured zero", kv: &kv, configured: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			p := new(plan)
			p.Model.KV = test.kv
			p.Profile.Settings = map[string]int64{"context": 1024}
			if test.configured {
				p.Profile.Settings["memory_gib"] = test.budget
			}
			got, err := p.memoryRequired(2*gib, gib, 2*gib)
			if got != test.want || (err != nil) != (test.want == 0) {
				t.Fatalf("got %d, %v, want %d", got, err, test.want)
			}
			if test.want > 0 {
				if _, err := p.memoryRequired(2*gib, math.MaxUint64, 2*gib); err == nil {
					t.Fatal("accepted overflowing requirement")
				}
			}
		})
	}
	total, available := memoryInfo([]byte("MemTotal: 32 kB\nMemAvailable: 0 kB\n"))
	if total == nil || *total != 32<<10 || available == nil || *available != 0 {
		t.Fatalf("invalid memory fields %v, %v", total, available)
	}
	for _, untrusted := range []string{"MemAvailable: 2 MB", "MemAvailable: 1 kB\nMemAvailable: 2 kB",
		"MemAvailable: 18446744073709551615 kB"} {
		_, available := memoryInfo([]byte(untrusted))
		if available != nil {
			t.Fatalf("accepted invalid memory sample %q", untrusted)
		}
	}
}

func TestVllmUsesConfiguredROCmLabel(t *testing.T) {
	var p plan
	for name, destination := range map[string]any{"model": &p.Model, "runtime": &p.Runtime, "profile": &p.Profile} {
		data, err := os.ReadFile("../../../deploy/vllm." + name + ".example.json")
		if err != nil {
			t.Fatal(err)
		}
		if err := json.Unmarshal(data, destination); err != nil {
			t.Fatal(err)
		}
	}
	c := config{
		Provider: netip.MustParseAddrPort("127.0.0.1:18080"),
		GPU:      gpuConfig{Kind: "cdi", Name: "amd.com/gpu=0", SELinuxType: confinedROCmType},
	}
	spec, err := c.launchSpec(&p, "test")
	if err != nil || !slices.Equal(spec.SELinuxOptions, []string{"type:" + confinedROCmType}) || !spec.NoNewPrivileges {
		t.Fatalf("unexpected vLLM workload constraints: %v %v", spec.SELinuxOptions, err)
	}
	if !slices.Equal(spec.Entrypoint, []string{"/opt/venv/bin/python"}) {
		t.Fatalf("unexpected legacy vLLM interpreter: %v", spec.Entrypoint)
	}
	p.Runtime.Capabilities = append(p.Runtime.Capabilities, "vllm_python314")
	spec, err = c.launchSpec(&p, "test")
	if err != nil || !slices.Equal(spec.Entrypoint, []string{"/usr/bin/python3.14"}) {
		t.Fatalf("unexpected project vLLM interpreter: %v %v", spec.Entrypoint, err)
	}
}

func TestBackendLockAndLegacyIntent(t *testing.T) {
	root := t.TempDir()
	if err := os.Chmod(root, 0o700); err != nil {
		t.Fatal(err)
	}
	j, err := openJournal(root)
	if err != nil {
		t.Fatal(err)
	}
	if second, err := openJournal(root); err == nil {
		second.lock.Close()
		t.Fatal("two driver writers acquired the shared backend lock")
	}
	if err := j.lock.Close(); err != nil {
		t.Fatal(err)
	}
	for _, file := range []string{"podman-ownership.json", "podman-intent.json"} {
		file := filepath.Join(root, file)
		writePrivate(t, file, []byte("{}"))
		if next, err := openJournal(root); err == nil {
			next.lock.Close()
			t.Fatalf("adopted a Rust journal marker: %s", file)
		}
		if err := os.Remove(file); err != nil {
			t.Fatal(err)
		}
	}
}

func TestRuntimeLaunchersMatchReviewedTemplates(t *testing.T) {
	for _, test := range []struct{ file, name, launcher string }{
		{"../../../src/orchestration.rs", "CREDENTIAL_LAUNCHER", vllmLauncher},
		{"../../../src/podman.rs", "STRATA_LAUNCHER", strataLauncher},
	} {
		data, err := os.ReadFile(test.file)
		if err != nil {
			t.Fatal(err)
		}
		_, rest, found := strings.Cut(string(data), "const "+test.name+": &str = r#\"")
		source, _, end := strings.Cut(rest, "\"#;")
		if !found || !end || source != test.launcher {
			t.Fatalf("%s differs from the reviewed Rust launcher", test.name)
		}
	}
}

func TestSnapshotMetadataRejectsRemoteCodeAndForeignShard(t *testing.T) {
	p := new(plan)
	p.Model.Files = []artifact{{Path: "model-1.safetensors", Role: "weights"}, {Path: "model-2.safetensors", Role: "weights"}}
	for _, invalid := range []string{
		`{"auto_map":{"loader":"arbitrary"}}`,
		`{"custom_pipelines":{}}`,
		`{"weight_map":{"weight":"../../foreign.safetensors"}}`,
		`{"weight_map":{"first":"model-1.safetensors"}}`,
	} {
		if p.verifySnapshotMetadata("model.safetensors.index.json", []byte(invalid)) {
			t.Fatalf("accepted unsafe snapshot metadata %q", invalid)
		}
	}
	if !p.verifySnapshotMetadata("model.safetensors.index.json", []byte(
		`{"weight_map":{"first":"model-1.safetensors","second":"model-2.safetensors"}}`)) {
		t.Fatal("rejected the exact approved snapshot index")
	}
}
