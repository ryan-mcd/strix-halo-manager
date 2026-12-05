#!/usr/bin/env bash
set -euo pipefail
if [[ $# != 6 || $1 != --diagnostic-disable-label ]]; then
 printf 'Usage: %s --diagnostic-disable-label PATCHED_HOST_CHECKOUT MODEL_DIRECTORY CONSOLE_OCI BROKER EVIDENCE_DIRECTORY\n' "$0" >&2
 exit 2
fi
shift
host=$(realpath "$1"); model=$(realpath "$2"); archive=$(realpath "$3"); broker=$(realpath "$4"); evidence=$(realpath -m "$5")
cd "$(dirname "$0")/.."
runtime='localhost/strix-manager/vllm-rocm@sha256:ad16d4c13b1a51f0318d7d5133151df865340c8a7e5ffdf64800ee771762ada0'
[[ $(podman image inspect "$runtime" --format '{{.Digest}}') == "${runtime##*@}" ]]
work=$(mktemp -d /tmp/strix-vllm-chain.XXXXXXXX)
fixture="$work/fixture"
console_container=
caddy_container=
cleanup() {
 if [[ -n "$caddy_container" ]]; then podman rm -f "$caddy_container" >/dev/null 2>&1 || true; fi
 if [[ -n "$console_container" ]]; then podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs rm -f "$console_container" >/dev/null 2>&1 || true; fi
 podman unshare rm -rf -- "$work"
}
trap cleanup EXIT
install -d -m 0755 "$fixture/host/system_files/usr" "$fixture/tls" "$evidence"
cp -R "$host/system_files/usr/share" "$host/system_files/usr/bin" "$fixture/host/system_files/usr/"
cp scripts/check-vllm-chain.py "$fixture/"
cp scripts/check-cancel-transport.py scripts/qualify_hardware.py scripts/measure_linux.py "$fixture/"
cp -a "$model" "$fixture/model"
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
podman run --rm --init --pull=never --network none --security-opt label=disable --device /dev/dri/renderD128 --device /dev/kfd --shm-size=1g --memory=12g --memory-swap=12g --pids-limit=512 -v "$fixture:/fixture:ro" -v "$evidence:/evidence:rw" --entrypoint /opt/venv/bin/python "$carrier" /fixture/check-vllm-chain.py 2>&1 | tee "$evidence/verification.log"
