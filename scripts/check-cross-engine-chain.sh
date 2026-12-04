#!/usr/bin/env bash
set -euo pipefail
if [[ ${1:-} != --diagnostic-disable-label ]]; then
 printf 'Usage: %s --diagnostic-disable-label [--systemd|--quadlet] PATCHED_HOST_CHECKOUT VLLM_MODEL_DIRECTORY GGUF CONSOLE_OCI BROKER EVIDENCE_DIRECTORY\n' "$0" >&2
 exit 2
fi
shift
systemd=0
if [[ ${1:-} == --systemd ]]; then systemd=1; shift; fi
if [[ ${1:-} == --quadlet ]]; then systemd=quadlet; shift; fi
if [[ $# != 6 ]]; then printf 'Expected six fixture arguments\n' >&2; exit 2; fi
host=$(realpath "$1"); model=$(realpath "$2"); gguf=$(realpath "$3"); archive=$(realpath "$4"); broker=$(realpath "$5"); evidence=$(realpath -m "$6")
cd "$(dirname "$0")/.."
runtime='localhost/strix-manager/vllm-rocm@sha256:ad16d4c13b1a51f0318d7d5133151df865340c8a7e5ffdf64800ee771762ada0'
[[ $(podman image inspect "$runtime" --format '{{.Digest}}') == "${runtime##*@}" ]]
work=$(mktemp -d /tmp/strix-vllm-chain.XXXXXXXX)
fixture="$work/fixture"
console_container=
caddy_container=
controller=
carrier_name="strix-cross-${work##*.}"
cleanup() {
 if [[ "$systemd" != 0 ]]; then systemctl --user stop "$carrier_name-runtime.service" >/dev/null 2>&1 || true; fi
 if [[ "$systemd" == quadlet ]]; then rm -f "${XDG_RUNTIME_DIR:?}/systemd/user/$carrier_name-runtime.service"; systemctl --user daemon-reload >/dev/null 2>&1 || true; fi
 podman rm -f --ignore "$carrier_name-runtime" >/dev/null 2>&1 || true
 podman rm -f --ignore "$carrier_name" >/dev/null 2>&1 || true
 if [[ -n "$controller" ]]; then kill "$controller" 2>/dev/null || true; wait "$controller" 2>/dev/null || true; fi
 if [[ -n "$caddy_container" ]]; then podman rm -f "$caddy_container" >/dev/null 2>&1 || true; fi
 if [[ -n "$console_container" ]]; then podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs rm -f "$console_container" >/dev/null 2>&1 || true; fi
 podman unshare rm -rf -- "$work"
}
trap cleanup EXIT
install -d -m 0755 "$fixture/host/system_files/usr" "$fixture/tls" "$evidence"
cp -R "$host/system_files/usr/share" "$host/system_files/usr/bin" "$fixture/host/system_files/usr/"
cp scripts/check-cross-engine-chain.py "$fixture/check-cross-engine-chain.py"
cp deploy/runtime.example.json "$fixture/llama-runtime.json"
cp "$gguf" "$fixture/model.gguf"
mkdir "$work/llama-model" "$work/control"
chmod 777 "$work/control"
cp "$gguf" "$work/llama-model/model.gguf"
cp -a "$model" "$work/vllm-model"
cp -a "$model" "$fixture/model"
chmod 755 "$work/llama-model" "$work/vllm-model"
openssl rand -hex 32 > "$work/backend-key"
cp "$work/backend-key" "$fixture/backend-key"
python3 - "$work" "$fixture" "$evidence/artifact-inputs.json" <<'PY'
import hashlib, json, sys
from pathlib import Path
if not __debug__:
    raise RuntimeError('Cross-engine diagnostics require Python assertions to be enabled')
work, fixture, report = map(Path, sys.argv[1:])
manifest = json.load(open('deploy/vllm.model.example.json'))
expected = {entry['path'] for entry in manifest['files']}
for root in (work / 'vllm-model', fixture / 'model'):
    assert {path.name for path in root.iterdir()} == expected
    for entry in manifest['files']:
        path = root / entry['path']
        assert not path.is_symlink() and path.is_file() and path.stat().st_size == entry['bytes']
        with path.open('rb') as source:
            assert hashlib.file_digest(source, 'sha256').hexdigest() == entry['digest']
gguf_hash = '2e8040ceae7815abe0dcb3540b9995eaa1fa0d2ca9e797d0a635ae4433c68c2d'
for path in (work / 'llama-model/model.gguf', fixture / 'model.gguf'):
    assert not path.is_symlink() and path.is_file()
    with path.open('rb') as source:
        assert hashlib.file_digest(source, 'sha256').hexdigest() == gguf_hash
report.write_text(json.dumps({'gguf_sha256': gguf_hash,
                              'vllm_file_sha256': {item['path']: item['digest'] for item in manifest['files']}},
                             indent=2) + '\n')
PY
chmod 644 "$work/llama-model/model.gguf" "$work/vllm-model"/*
cp scripts/check-cancel-transport.py scripts/qualify_hardware.py scripts/measure_linux.py "$fixture/"
cp "$broker" "$fixture/strix-host"
cp /usr/libexec/ai-box-bifrost "$fixture/bifrost"
cp deploy/vllm.model.example.json "$fixture/model.json"
cp "$fixture/host/system_files/usr/share/ai-box/bifrost/empty-catalog.json" "$fixture/empty-catalog.json"
python3 - "$fixture" <<'PY'
import hashlib,json,sys
from pathlib import Path
p=Path(sys.argv[1]); runtime=json.load(open('deploy/vllm.runtime.example.json')); profile=json.load(open('deploy/vllm.profile.example.json'))
runtime['image']='localhost/strix-manager/vllm-rocm@sha256:ad16d4c13b1a51f0318d7d5133151df865340c8a7e5ffdf64800ee771762ada0'
runtime['reference']['revision']=hashlib.sha256(runtime['image'].encode()).hexdigest(); profile['runtime']=runtime['reference']
(p/'runtime.json').write_text(json.dumps(runtime)); (p/'profile.json').write_text(json.dumps(profile))
PY
store=(podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs)
digest=$(python3 scripts/oci_manifest.py "$archive" | jq -er .digest)
image=$("${store[@]}" pull --quiet "oci-archive:$archive")
console_container=$("${store[@]}" create --pull=never "$image")
test "$("${store[@]}" inspect "$console_container" --format '{{.ImageDigest}}')" = "$digest"
"${store[@]}" cp "$console_container:/strix-manager" "$fixture/strix-manager"
caddy_container=$(podman create docker.io/library/caddy@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0)
podman cp "$caddy_container:/usr/bin/caddy" "$fixture/caddy"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj '/CN=localhost' -addext 'subjectAltName=DNS:localhost' -keyout "$fixture/tls/key.pem" -out "$fixture/tls/cert.pem" 2>/dev/null
printf 'FROM %s\nUSER 0\nRUN apt-get update && apt-get install -y --no-install-recommends openssh-server passwd && rm -rf /var/lib/apt/lists/*\n' "$runtime" > "$work/Containerfile"
mkdir "$work/build-context"
carrier=$(podman build --quiet --pull=never --format oci --file "$work/Containerfile" "$work/build-context")
printf '%s\n' "$digest" > "$evidence/console-digest.txt"
(cd "$fixture" && sha256sum strix-manager strix-host bifrost) > "$evidence/executables.sha256"
STRIX_FIXTURE_SYSTEMD="$systemd" python3 scripts/cross-engine-fixture-controller.py "$work" "$carrier_name" "$work/control/control.sock" "$evidence" > "$evidence/controller.log" 2>&1 &
controller=$!
for _ in {1..100}; do [[ -S "$work/control/control.sock" ]] && break; sleep .05; done
test -S "$work/control/control.sock"
podman run --name "$carrier_name" --init --pull=never --network none --security-opt label=disable --device /dev/dri/renderD128 --device /dev/kfd --shm-size=1g --memory=12g --memory-swap=12g --pids-limit=512 -e STRIX_FIXTURE_SYSTEMD="$systemd" -v "$fixture:/fixture:ro" -v "$work/control:/controller:rw" -v "$evidence:/evidence:rw" --entrypoint /opt/venv/bin/python "$carrier" /fixture/check-cross-engine-chain.py 2>&1 | tee "$evidence/verification.log"
