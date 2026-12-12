// Package runtimeoptions translates reviewed numeric tuning values into fixed
// launcher arguments. The controller uses the same definitions for Kubernetes.
package runtimeoptions

import (
	_ "embed"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strconv"
)

//go:embed options.json
var inventory []byte

type definition struct {
	Key        string
	Adapters   []string
	Capability string
	Parameter  *struct{ Min, Max int64 }
	Choices    []choice
	Wire       *struct {
		Flag, Encoding string
		OmitZero       bool `json:"omit_zero"`
	}
}

type choice struct {
	Value    int64
	Argument *string
}

var definitions = func() []definition {
	var data struct{ Options []definition }
	if err := json.Unmarshal(inventory, &data); err != nil {
		panic(err)
	}
	return data.Options
}()

// Apply validates the approved values and merges options with existing defaults.
func Apply(adapter string, capabilities []string, settings map[string]int64, draft bool, args []string) ([]string, error) {
	recognized := make(map[string]bool)
	for _, entry := range definitions {
		value, configured := settings[entry.Key]
		if !configured || !slices.Contains(entry.Adapters, adapter) ||
			entry.Capability != "" && !slices.Contains(capabilities, entry.Capability) {
			continue
		}
		recognized[entry.Key] = true
		if bounds := entry.Parameter; bounds != nil && (value < bounds.Min || value > bounds.Max) {
			return nil, errors.New("invalid runtime tuning value")
		}
		var argument *string
		if len(entry.Choices) > 0 {
			index := slices.IndexFunc(entry.Choices, func(item choice) bool { return item.Value == value })
			if index < 0 {
				return nil, errors.New("invalid runtime tuning choice")
			}
			argument = entry.Choices[index].Argument
		}
		if entry.Wire == nil || entry.Wire.OmitZero && value == 0 || entry.Key == "mtp_draft_tokens" && !draft {
			continue
		}
		rendered := strconv.FormatInt(value, 10)
		switch {
		case len(entry.Choices) > 0:
			if argument == nil {
				continue
			}
			rendered = *argument
		case entry.Wire.Encoding == "auto_zero" && value == 0:
			rendered = "auto"
		case entry.Wire.Encoding == "ngram":
			rendered = fmt.Sprintf(`{"method":"ngram","num_speculative_tokens":%d,"prompt_lookup_min":2,"prompt_lookup_max":5}`, value)
		}
		flag := entry.Wire.Flag
		if flag == "" {
			args = append(args, rendered)
		} else if i := slices.Index(args, flag); i >= 0 {
			args[i+1] = rendered
		} else {
			args = append(args, flag, rendered)
		}
	}
	for _, entry := range definitions {
		if _, configured := settings[entry.Key]; configured && entry.Parameter != nil && !recognized[entry.Key] {
			return nil, errors.New("unsupported runtime tuning option")
		}
	}
	if adapter == "ai_box_gguf_v1" || adapter == "llama_cpp_local_v1" {
		if flash, declared := settings["flash_attention"]; declared && flash != 1 && settings["cache_type_v"] > 0 {
			return nil, errors.New("quantized value cache requires Flash Attention On")
		}
		if batch := settings["batch_size"]; batch > 0 && settings["micro_batch_size"] > batch {
			return nil, errors.New("microbatch size exceeds batch size")
		}
	}
	return args, nil
}
