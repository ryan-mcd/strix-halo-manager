#!/usr/bin/env bash
# Scan the repository history and the current tracked/untracked worktree.
set -euo pipefail
cd "$(dirname "$0")/.."
engine=${STRIX_CONTAINER_ENGINE:-docker}
image=ghcr.io/gitleaks/gitleaks@sha256:507de9682470025fb3e7f57fe4c4ca8263d81369e027b6538b8a252a9c0371d4
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/tree"
# Avoid scanning build artifacts and local ignored data, while including new
# files that would be included in a commit. Preserve exact paths for review.
git ls-files -z --cached --others --exclude-standard --deduplicate |
    python3 -c 'import os,sys; paths=sys.stdin.buffer.read().split(b"\0"); sys.stdout.buffer.write(b"".join(path+b"\0" for path in paths if path and os.path.lexists(path)))' |
    tar --null --no-recursion -T - -cf - | tar -xf - -C "$work/tree"

"$engine" run --rm --network none --security-opt label=disable \
    -v "$work/tree:/source:ro" "$image" dir /source --redact=100 --no-banner --verbose \
    --config=/source/.gitleaks.toml --gitleaks-ignore-path=/source/.gitleaksignore

"$engine" run --rm --network none --security-opt label=disable \
    -v "$PWD:/source:ro" \
    -e GIT_CONFIG_COUNT=1 -e GIT_CONFIG_KEY_0=safe.directory -e GIT_CONFIG_VALUE_0=/source \
    "$image" git /source --log-opts=--all --redact=100 --no-banner --verbose \
    --config=/source/.gitleaks.toml --gitleaks-ignore-path=/source/.gitleaksignore
