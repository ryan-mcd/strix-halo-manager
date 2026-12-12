// Package provider reads health, identity and counters from an approved runtime.
package provider

import (
	"context"
	"encoding/json"
	"math"
	"strconv"
	"strings"
	"unicode/utf8"
)

// Fetch reads one fixed endpoint from the configured provider.
type Fetch func(context.Context, string, int64) ([]byte, error)

// Probe verifies the adapter's health and its sole advertised model alias.
func Probe(ctx context.Context, fetch Fetch, adapter, alias string) string {
	switch adapter {
	case "strata_hip_v1", "strata_flash_next_hip_v1", "strata_qwen4_hip_v1", "strata_inkling_hip_v1":
		body, err := fetch(ctx, "/metrics/prometheus", 1<<20)
		if err != nil || !strataHealthy(body) {
			return "provider_unhealthy"
		}
	default:
		body, err := fetch(ctx, "/health", 64<<10)
		if err != nil {
			return "provider_unhealthy"
		}
		if adapter != "vllm_rocm_v1" {
			var health struct{ Status string }
			if json.Unmarshal(body, &health) != nil || health.Status != "ok" {
				return "provider_unhealthy"
			}
		}
	}
	body, err := fetch(ctx, "/v1/models", 64<<10)
	if err != nil {
		return "provider_unavailable"
	}
	var models struct{ Data []struct{ ID string } }
	if json.Unmarshal(body, &models) != nil || len(models.Data) != 1 || models.Data[0].ID != alias {
		return "provider_identity_mismatch"
	}
	return ""
}

func strataHealthy(body []byte) bool {
	if !utf8.Valid(body) {
		return false
	}
	found := false
	for line := range strings.Lines(string(body)) {
		name, value, ok := strings.Cut(line, " ")
		metric, _, _ := strings.Cut(name, "{")
		if !ok || metric != "strata:model_loaded" {
			continue
		}
		number, err := strconv.ParseFloat(strings.TrimSpace(value), 64)
		if found || err != nil || number != 1 {
			return false
		}
		found = true
	}
	return found
}

// Metrics returns bounded optional counters for the selected adapter.
func Metrics(ctx context.Context, fetch Fetch, adapter string) [4]*uint64 {
	path := "/metrics"
	names := [4]string{"llamacpp:requests_processing", "llamacpp:requests_deferred",
		"llamacpp:prompt_tokens_total", "llamacpp:tokens_predicted_total"}
	switch adapter {
	case "strata_hip_v1", "strata_flash_next_hip_v1", "strata_qwen4_hip_v1", "strata_inkling_hip_v1":
		path = "/metrics/prometheus"
	case "vllm_rocm_v1":
		names = [4]string{"vllm:num_requests_running", "vllm:num_requests_waiting",
			"vllm:prompt_tokens_total", "vllm:generation_tokens_total"}
	}
	var counters [4]*uint64
	body, err := fetch(ctx, path, 1<<20)
	if err != nil || !utf8.Valid(body) {
		return counters
	}
	for line := range strings.Lines(string(body)) {
		line = strings.TrimRight(line, "\r\n")
		if strings.HasPrefix(line, "#") {
			continue
		}
		cut := strings.LastIndexAny(line, " \t")
		if cut < 0 {
			continue
		}
		metric, _, _ := strings.Cut(line[:cut], "{")
		for index, name := range names {
			if metric != name {
				continue
			}
			value, err := strconv.ParseFloat(line[cut+1:], 64)
			if counters[index] != nil || err != nil || math.IsNaN(value) || value < 0 ||
				value >= 1<<53 || math.Trunc(value) != value {
				return [4]*uint64{}
			}
			counter := uint64(value)
			counters[index] = &counter
		}
	}
	return counters
}
