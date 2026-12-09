#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
protoc --proto_path=src/driver \
    --go_out=driver --go_opt=module=github.com/ryan-mcd/strix-halo-manager/driver \
    --go-grpc_out=driver --go-grpc_opt=module=github.com/ryan-mcd/strix-halo-manager/driver \
    src/driver/driver.proto
