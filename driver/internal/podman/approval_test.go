package podman

import (
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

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
