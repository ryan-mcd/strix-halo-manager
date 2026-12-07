#!/usr/bin/env bash
# Run a direct vLLM diagnostic. This deliberately disables SELinux labeling for
# this one container and is not a qualification of the deployed policy.
set -euo pipefail
if [[ ( $# != 4 && $# != 5 ) || $1 != --diagnostic-disable-label ]]; then
    printf 'Usage: %s --diagnostic-disable-label IMAGE@sha256:DIGEST MODEL_DIRECTORY EVIDENCE_DIRECTORY [PATCHED_HOST_CHECKOUT]\n' "$0" >&2
    exit 2
fi
image=$2
model=$(realpath "$3")
evidence=$(realpath -m "$4")
host_source=${5:+$(realpath "$5")}
cd "$(dirname "$0")/.."
[[ "$image" =~ ^[^[:space:]@]+@sha256:[a-f0-9]{64}$ ]]
expected="${image##*@}"
[[ $(podman image inspect "$image" --format '{{.Digest}}') == "$expected" ]]
work=$(mktemp -d /tmp/strix-vllm-diagnostic.XXXXXXXX)
name="strix-vllm-diagnostic-${work##*.}"
mkdir -p "$evidence"
cleanup() {
    podman logs "$name" > "$evidence/runtime.log" 2>&1 || true
    podman rm -f --ignore "$name" >/dev/null 2>&1 || true
    rm -rf -- "$work"
}
trap cleanup EXIT
verify_model() {
    python3 - "$1" <<'PY'
import hashlib, json, sys
from pathlib import Path
model = Path(sys.argv[1])
manifest = json.load(open('deploy/vllm.model.example.json'))
expected = {entry['path'] for entry in manifest['files']}
if not all('/' not in name and name not in ('.', '..') for name in expected):
    raise SystemExit('Model manifest contains an invalid file path')
if {entry.name for entry in model.iterdir()} != expected:
    raise SystemExit('Model directory does not match the approved file inventory')
for entry in manifest['files']:
    path = model / entry['path']
    if path.is_symlink() or not path.is_file() or path.stat().st_size != entry['bytes']:
        raise SystemExit(f'Model file has the wrong type or size: {entry["path"]}')
    with path.open('rb') as source:
        if hashlib.file_digest(source, 'sha256').hexdigest() != entry['digest']:
            raise SystemExit(f'Model file has the wrong SHA-256: {entry["path"]}')
PY
}
verify_model "$model"
cp -a "$model" "$work/model"
verify_model "$work/model"
chmod 755 "$work" "$work/model"
port=$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')
printf '%s\n' "$expected" > "$evidence/image-digest.txt"
diagnostic_key=$(python3 -c 'import secrets; print(secrets.token_hex(32))')
podman run -d --name "$name" --pull=never --read-only --tmpfs /tmp:rw,size=1g --shm-size=1g \
    --memory=10g --memory-swap=10g --pids-limit=512 --cap-drop all --security-opt no-new-privileges \
    --security-opt label=disable --device /dev/kfd --device /dev/dri/renderD128 -p "127.0.0.1:$port:8080" \
    -e HF_HUB_OFFLINE=1 -e TRANSFORMERS_OFFLINE=1 -e HIP_VISIBLE_DEVICES=0 -e HOME=/tmp \
    -v "$work/model:/models:ro" "$image" --host 0.0.0.0 --port 8080 --model /models --tokenizer /models \
    --load-format safetensors --served-model-name strix-diagnostic --max-model-len 512 \
    --gpu-memory-utilization 0.05 --max-num-seqs 1 --enforce-eager --api-key "$diagnostic_key" >/dev/null
ready=false
for _ in {1..180}; do
    if curl -fsS --max-time 2 -H "Authorization: Bearer $diagnostic_key" \
        "http://127.0.0.1:$port/v1/models" > "$work/models.json" 2>/dev/null; then ready=true; break; fi
    [[ $(podman inspect "$name" --format '{{.State.Running}}') == true ]] || break
    sleep 2
done
if ! "$ready"; then printf 'FAIL: vLLM did not become ready\n' > "$evidence/result.txt"; exit 1; fi
curl -fsS --max-time 120 -H "Authorization: Bearer $diagnostic_key" -H 'Content-Type: application/json' \
    -d '{"model":"strix-diagnostic","messages":[{"role":"user","content":"Reply with OK."}],"max_tokens":16,"temperature":0}' \
    "http://127.0.0.1:$port/v1/chat/completions" > "$work/completion.json"
python3 - "$work/models.json" "$work/completion.json" <<'PY'
import json, sys
models = json.load(open(sys.argv[1]))
answer = json.load(open(sys.argv[2]))
assert any(item['id'] == 'strix-diagnostic' for item in models['data'])
assert answer['choices'][0]['message']['content'].strip()
PY
if [[ -n "$host_source" ]]; then
    python3 scripts/check-vllm-benchmark.py "$host_source" "$port" "$evidence/benchmark.json"
    python3 scripts/check-vllm-gateway.py "$host_source" "$port" | tee "$evidence/bifrost-result.txt"
fi
printf 'PASS: authenticated completion; SELinux labeling disabled for diagnostic container\n' | tee "$evidence/result.txt"
