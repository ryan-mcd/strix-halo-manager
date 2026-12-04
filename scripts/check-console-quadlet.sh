#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    printf 'Usage: %s CONSOLE_OCI REPORT_JSON\n' "$0" >&2
    exit 2
fi
archive="$(realpath "$1")"
report="$(realpath -m "$2")"
cd "$(dirname "$0")/.."
test "$(id -u)" != 0
test "$(getenforce)" = Enforcing
systemctl --user show -p Version >/dev/null
umask 077
work="$(mktemp -d /tmp/strix-quadlet.XXXXXXXX)"
suffix="${work##*.}"
name="strix-proof-${suffix,,}"
unit="$name.service"
volume_unit="$name-volume.service"
unit_dir="${XDG_RUNTIME_DIR:?}/systemd/user"
linked=false

podman_test() {
    podman --root "$work/storage" --runroot "$work/runroot" --storage-driver vfs "$@"
}
cleanup() {
    if "$linked"; then
        systemctl --user stop "$unit" "$volume_unit" >/dev/null 2>&1 || true
        systemctl --user reset-failed "$unit" "$volume_unit" >/dev/null 2>&1 || true
        rm -f -- "$unit_dir/$unit" "$unit_dir/$volume_unit"
        systemctl --user daemon-reload >/dev/null 2>&1 || true
    fi
    podman_test rm --force --ignore "$name" >/dev/null 2>&1 || true
    podman unshare rm -rf -- "$work"
}
trap cleanup EXIT

mkdir -p "$work/quadlet" "$work/generated" "$work/runtime/strix-host" "$work/home/.config/strix-manager" "$unit_dir" "$(dirname "$report")"
cp deploy/catalog.example.json "$work/home/.config/strix-manager/catalog.json"
python3 - "$work/runtime/strix-host/control.sock" <<'PY'
import socket
import sys

with socket.socket(socket.AF_UNIX) as listener:
    listener.bind(sys.argv[1])
PY
for role in operator viewer broker; do
    openssl rand -hex 32 > "$work/$role"
done
port="$(python3 - <<'PY'
import socket

with socket.socket() as listener:
    listener.bind(('127.0.0.1', 0))
    print(listener.getsockname()[1])
PY
)"
origin=https://console-qualification.invalid
printf 'STRIX_ORIGIN=%s\n' "$origin" > "$work/console.env"
digest="$(python3 scripts/oci_manifest.py "$archive" | jq -er .digest)"
image="$(podman_test pull --quiet "oci-archive:$archive")"
podman_test tag "$image" "localhost/$name:candidate"
podman_test image exists "localhost/$name@$digest"
for role in operator viewer broker; do
    podman_test secret create "strix-$role" "$work/$role" >/dev/null
done

# Preserve the packaged security settings and scope all host resources to this run.
global="GlobalArgs=--root=$work/storage --runroot=$work/runroot --storage-driver=vfs"
sed -e "/^\[Container\]$/a $global" \
    -e '/^Wants=strix-host\.service$/d' -e '/^After=strix-host\.service$/d' \
    -e "s|^Image=.*|Image=localhost/$name@$digest|" \
    -e "s|^ContainerName=.*|ContainerName=$name|" \
    -e "s|strix-manager.volume:/state|$name.volume:/state|" \
    -e "s|%t/strix-host:/host|$work/runtime/strix-host:/host|" \
    -e "s|%h/.config/strix-manager/catalog.json|$work/home/.config/strix-manager/catalog.json|" \
    -e "s|%h/.config/strix-manager/console.env|$work/console.env|" \
    -e "s|127.0.0.1:8090:8090|127.0.0.1:$port:8090|" \
    deploy/strix-manager.container > "$work/quadlet/$name.container"
sed -e "/^\[Volume\]$/a $global" -e "s|^VolumeName=.*|VolumeName=$name-state|" \
    deploy/strix-manager.volume > "$work/quadlet/$name.volume"
QUADLET_UNIT_DIRS="$work/quadlet" /usr/libexec/podman/quadlet -user "$work/generated"

ready() {
    for _ in {1..50}; do
        if curl --noproxy '*' -fsS --max-time 1 "http://127.0.0.1:$port/healthz" 2>/dev/null; then
            podman_test healthcheck run "$name" >/dev/null
            return
        fi
        sleep .2
    done
    return 1
}
start() {
    if ! systemctl --user start "$unit" || ! ready; then
        journalctl --user --no-pager -n 40 "_SYSTEMD_USER_UNIT=$unit" + "_SYSTEMD_USER_UNIT=$volume_unit" >&2
        local mount
        mount="$(podman_test volume inspect "$name-state" --format '{{.Mountpoint}}')"
        podman unshare stat -c 'State volume namespace owner %u:%g, mode %a' "$mount" >&2
        return 1
    fi
}
identity() {
    podman_test inspect "$name" > "$work/inspect.json"
    jq -e --arg digest "$digest" --arg port "$port" '
        .[0] | .ImageDigest == $digest and .Config.User == "65532:65532"
        and .HostConfig.ReadonlyRootfs and (.HostConfig.Privileged == false)
        and ((.HostConfig.Devices // []) | length == 0) and has("EffectiveCaps") and (.EffectiveCaps | length == 0)
        and (.HostConfig.SecurityOpt | any(startswith("no-new-privileges")))
        and (.ProcessLabel | length > 0)
        and (.HostConfig.PortBindings == {"8090/tcp":[{"HostIp":"127.0.0.1","HostPort":$port}]})
        and (.Mounts | map({key:.Destination,value:.RW}) | from_entries
            | (.["/state"] == true and .["/host"] == false and .["/catalog.json"] == false))
    ' "$work/inspect.json" >/dev/null || {
        printf 'Console OCI identity or confinement check failed\n' >&2
        return 1
    }
    PYTHONPATH=scripts python3 - "$work" "$digest" "$port" <<'PY'
import json
from pathlib import Path
import sys
from qualify_hardware import checked_container_identity

work, digest, port = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
with (work / 'inspect.json').open() as source:
    [container] = json.load(source)
assert checked_container_identity(container, work / 'runtime', work / 'home', port) == digest
PY
    systemctl --user is-active --quiet "$unit"
    systemctl --user is-active --quiet "$volume_unit"
    test "$(systemctl --user show "$unit" -p MemoryMax --value)" = 134217728
    test "$(systemctl --user show "$unit" -p CPUQuotaPerSecUSec --value)" = 250ms
}

[[ ! -e "$unit_dir/$unit" && ! -L "$unit_dir/$unit" ]]
[[ ! -e "$unit_dir/$volume_unit" && ! -L "$unit_dir/$volume_unit" ]]
linked=true
systemctl --user link --runtime "$work/generated/$volume_unit" "$work/generated/$unit"
start
identity
first="$(jq -er '.[0].Id' "$work/inspect.json")"
state="$(podman_test volume inspect "$name-state" --format '{{.Mountpoint}}')/console.sqlite"
inode="$(podman unshare stat -c '%i' "$state")"
systemctl --user stop "$unit"
if [[ "$(systemctl --user show "$unit" -p ActiveState --value)" != inactive ||
      "$(systemctl --user show "$unit" -p Result --value)" != success ]]; then
    journalctl --user --no-pager -n 15 --unit "$unit" >&2
    exit 1
fi
if podman_test container exists "$name"; then
    printf 'Quadlet left its container behind after systemd stop\n' >&2
    exit 1
fi
start
identity
second="$(jq -er '.[0].Id' "$work/inspect.json")"
test "$first" != "$second"
test "$inode" = "$(podman unshare stat -c '%i' "$state")"
podman_test kill --signal KILL "$name" >/dev/null
for _ in {1..50}; do
    current="$(podman_test inspect "$name" --format '{{.Id}}' 2>/dev/null || true)"
    [[ -n "$current" && "$current" != "$second" ]] && break
    sleep .2
done
ready
identity
test "$second" != "$(jq -er '.[0].Id' "$work/inspect.json")"
test "$inode" = "$(podman unshare stat -c '%i' "$state")"
podman unshare python3 - "$state" <<'PY'
import sqlite3
import sys

with sqlite3.connect(f'file:{sys.argv[1]}?mode=ro', uri=True) as db:
    assert db.execute('PRAGMA quick_check').fetchone() == ('ok',)
PY
jq -n --arg digest "$digest" --arg kernel "$(uname -r)" --arg systemd "$(systemctl --user show -p Version --value)" \
    --arg podman "$(podman_test version --format '{{.Client.Version}}')" \
    --arg timestamp "$(date -u +%FT%TZ)" '{
    console_oci_digest:$digest, kernel:$kernel, systemd:$systemd, podman:$podman, timestamp:$timestamp,
    scope:"isolated rootless console and state Quadlets on the uCore user manager",
    selinux:"Enforcing", verified:["digest_pinned_start","liveness","systemd_resource_limits",
        "rootless_container_restrictions","qualification_collector_inspection","systemd_clean_stop_removes_container","systemd_recovers_sigkill",
        "state_file_survives_new_container","sqlite_quick_check"]
}' > "$report"
printf 'PASS: the deployed console Quadlet starts, stops and reuses SQLite state under uCore systemd\n'
