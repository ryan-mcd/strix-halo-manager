#!/usr/bin/env bash
# Run only on an isolated qualification host after an administrator installs the reviewed policy.
set -euo pipefail
if [[ $# != 3 ]]; then
    printf 'Usage: %s IMAGE@sha256:DIGEST IMAGE_HIP_LIBRARY EVIDENCE_DIRECTORY\n' "$0" >&2
    exit 2
fi
image=$1
library=$2
evidence=$(realpath -m "$3")
[[ "$image" =~ ^[^[:space:]@]+@sha256:[a-f0-9]{64}$ ]]
[[ "$library" =~ ^/[A-Za-z0-9_./+-]+$ && "$library" != *'..'* ]]
[[ $(getenforce) == Enforcing ]] || { echo 'SELinux must be enforcing' >&2; exit 1; }
[[ $(podman image inspect "$image" --format '{{.Digest}}') == "${image##*@}" ]]
[[ -c /dev/kfd && -c /dev/dri/renderD128 ]]
mkdir -p "$evidence"
work=$(mktemp -d /tmp/strix-confined-hip.XXXXXXXX)
name="strix-confined-hip-${work##*.}"
cleanup() {
    podman rm -f --ignore "$name" >/dev/null 2>&1 || true
    rm -rf -- "$work"
}
trap cleanup EXIT
chmod 755 "$work"
install -m 0644 "$(dirname "$0")/probe-hip-dispatch.py" "$work/probe.py"
podman create --name "$name" --pull=never --network none --userns=keep-id \
    --user "$(id -u):$(id -g)" --read-only --tmpfs /tmp:rw,nodev,nosuid,size=128m \
    --cap-drop=all --security-opt=no-new-privileges --security-opt=label=type:strix_rocm.process \
    --device /dev/kfd --device /dev/dri/renderD128 -e HIP_VISIBLE_DEVICES=0 \
    -v "$work/probe.py:/probe.py:ro,Z" --entrypoint /opt/venv/bin/python \
    "$image" /probe.py "$library" --expected-selinux-type strix_rocm.process > /dev/null
process_label=$(podman inspect "$name" --format '{{.ProcessLabel}}')
[[ "$process_label" == *:strix_rocm.process:* ]] || { echo 'Container did not receive the ROCm SELinux domain' >&2; exit 1; }
actual_digest=$(podman inspect "$name" --format '{{.ImageDigest}}')
actual_id=$(podman inspect "$name" --format '{{.Image}}')
selected_id=$(podman image inspect "$image" --format '{{.Id}}')
[[ "$actual_id" == "$selected_id" ]] || { echo 'Running image configuration differs from selection' >&2; exit 1; }
printf 'enforcing=true\nrequested_digest=%s\ncontainer_digest=%s\nimage_id=%s\nconfigured_process_label=%s\n' \
    "${image##*@}" "$actual_digest" "$actual_id" "$process_label" > "$evidence/identity.txt"
podman start -a "$name" 2>&1 | tee "$evidence/dispatch.txt"
grep -Fx 'Verified all 1024 bytes' "$evidence/dispatch.txt" >/dev/null
printf 'PASS: SELinux-confined HIP memset, synchronization and device-to-host readback\n'
