package runtimeoptions

import (
	"slices"
	"testing"
)

func TestAdvancedTuning(t *testing.T) {
	llama := map[string]int64{
		"batch_size": 256, "micro_batch_size": 128, "cache_type_v": 1,
		"flash_attention": 1, "gpu_layers": 0,
	}
	args, err := Apply("llama_cpp_local_v1", nil, llama, false, []string{"--n-gpu-layers", "999", "--flash-attn", "on"})
	if want := []string{"--n-gpu-layers", "0", "--flash-attn", "on", "--batch-size", "256",
		"--ubatch-size", "128", "--cache-type-v", "q8_0"}; err != nil || !slices.Equal(args, want) {
		t.Fatalf("llama.cpp args %v, error %v", args, err)
	}
	llama["flash_attention"] = 0
	if _, err = Apply("llama_cpp_local_v1", nil, llama, false, nil); err == nil {
		t.Fatal("accepted quantized value cache with Flash Attention Off")
	}
	vllm := map[string]int64{"chunked_prefill": 1, "prefix_caching": 2, "attention_backend": 2, "batched_tokens": 4096}
	args, err = Apply("vllm_rocm_v1", nil, vllm, false, nil)
	if want := []string{"--max-num-batched-tokens", "4096", "--enable-chunked-prefill",
		"--disable-prefix-caching", "--attention-backend", "ROCM_AITER_FA"}; err != nil || !slices.Equal(args, want) {
		t.Fatalf("vLLM args %v, error %v", args, err)
	}
	qwen := map[string]int64{"prefill_chunk": 0, "mtp_draft_tokens": 2}
	if _, err = Apply("strata_qwen4_hip_v1", nil, qwen, true, nil); err == nil {
		t.Fatal("accepted tuning with the earlier provider launcher")
	}
	args, err = Apply("strata_qwen4_hip_v1", []string{"runtime_tuning_v1"}, qwen, false, nil)
	if err != nil || !slices.Equal(args, []string{"--prefill", "auto"}) {
		t.Fatalf("Qwen4 args with MTP off %v, error %v", args, err)
	}
}
