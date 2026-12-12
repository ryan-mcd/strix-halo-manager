FROM docker.io/library/rust:1.100.1-alpine3.24@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915 AS builder
# Pin the signed Alpine musl update separately from the immutable builder image.
RUN set -eu; \
    for package in musl musl-dev musl-utils; do \
      wget -q "https://dl-cdn.alpinelinux.org/alpine/v3.24/main/x86_64/${package}-1.2.6-r3.apk" -O "/tmp/${package}.apk"; \
    done; \
    printf '%s  %s\n' \
      e142255d0fa397f14318996bc10378093dcc069dc3dd1b6818c8f28a789c21da /tmp/musl.apk \
      310b51cff12e1d5ce5f135c558a82e2550427da5465bbd16c9ff9b05e63ee3d9 /tmp/musl-dev.apk \
      47263d05842c5e12d01e0369e5b5bea51733323501c00ca21968a5102de137ca /tmp/musl-utils.apk | sha256sum -c -; \
    apk add --no-cache --no-network /tmp/musl.apk /tmp/musl-dev.apk /tmp/musl-utils.apk; \
    rm /tmp/musl.apk /tmp/musl-dev.apk /tmp/musl-utils.apk
# Pin signed builder updates separately from the immutable base image.
RUN set -eu; \
    for package in busybox-1.37.0-r32 busybox-binsh-1.37.0-r32 ssl_client-1.37.0-r32 \
      libcrypto3-3.5.10-r0 libssl3-3.5.10-r0 zlib-1.4-r0; do \
      wget -q "https://dl-cdn.alpinelinux.org/alpine/v3.24/main/x86_64/${package}.apk" -O "/tmp/${package}.apk"; \
    done; \
    printf '%s  %s\n' \
      5aa726009dd00e4b0f07cc78b8ed7310c02dd628e2cc093cd8d2af577538b88b /tmp/busybox-1.37.0-r32.apk \
      d07c503fd58968b3246c37a03084f053e58aaa81e7317a89983e603e93c30b8b /tmp/busybox-binsh-1.37.0-r32.apk \
      4e3079af6bfb7ff406283fca446100744543defdbae4baa61b1787028e4d7739 /tmp/ssl_client-1.37.0-r32.apk \
      4d83ddbbfb98473a7a203abcef0388a1ded210d9e08d9605cc3efb1f5904c817 /tmp/libcrypto3-3.5.10-r0.apk \
      f854b75592662f5cf4057386deda2af70b88cf24c688ab516c45bb08039534a4 /tmp/libssl3-3.5.10-r0.apk \
      7b05bc778b8b25cd880835b40114182bd4d1581717504d0129c810c0a14291cb /tmp/zlib-1.4-r0.apk | sha256sum -c -; \
    apk add --no-cache --no-network /tmp/busybox-1.37.0-r32.apk /tmp/busybox-binsh-1.37.0-r32.apk \
      /tmp/ssl_client-1.37.0-r32.apk /tmp/libcrypto3-3.5.10-r0.apk /tmp/libssl3-3.5.10-r0.apk /tmp/zlib-1.4-r0.apk; \
    rm /tmp/busybox-1.37.0-r32.apk /tmp/busybox-binsh-1.37.0-r32.apk /tmp/ssl_client-1.37.0-r32.apk \
      /tmp/libcrypto3-3.5.10-r0.apk /tmp/libssl3-3.5.10-r0.apk /tmp/zlib-1.4-r0.apk
WORKDIR /source
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src
COPY web ./web
COPY fixtures ./fixtures
COPY deploy/runtime.example.json deploy/vllm.model.example.json deploy/vllm.runtime.example.json ./deploy/
# Compile the shared option schema. Mounted deployment profiles supply the selected values.
COPY driver/internal/runtimeoptions/options.json ./driver/internal/runtimeoptions/options.json
ARG STRIX_IMAGE_REPOSITORY=ghcr.io/ryan-mcd/strix-halo-manager
RUN --mount=type=cache,target=/usr/local/cargo/registry cargo fetch --locked && \
    cargo build --locked --offline --release --bins

FROM scratch AS helper
COPY --from=builder /source/target/release/strix-host /strix-host

FROM builder AS go-driver-builder
RUN set -eu; \
    wget -q https://go.dev/dl/go1.26.11.linux-amd64.tar.gz -O /tmp/go.tar.gz; \
    printf '%s  %s\n' 9849f4e04ee35303714e34fbc3ac8ab44ea3e448a95aa182f91e3b9b79c710ec /tmp/go.tar.gz | sha256sum -c -; \
    tar -C /usr/local -xzf /tmp/go.tar.gz; \
    rm /tmp/go.tar.gz
WORKDIR /driver
COPY driver/go.mod driver/go.sum ./
COPY driver/internal ./internal

FROM go-driver-builder AS podman-driver-builder
COPY driver/cmd/podman-driver ./cmd/podman-driver
RUN --mount=type=cache,target=/root/go/pkg/mod \
    CGO_ENABLED=0 GOTOOLCHAIN=local /usr/local/go/bin/go build -mod=readonly -trimpath -o /strix-podman-driver ./cmd/podman-driver

FROM go-driver-builder AS kubernetes-driver-builder
COPY driver/cmd/kubernetes-driver ./cmd/kubernetes-driver
RUN --mount=type=cache,target=/root/go/pkg/mod \
    CGO_ENABLED=0 GOTOOLCHAIN=local /usr/local/go/bin/go build -mod=readonly -trimpath -o /strix-kubernetes-driver ./cmd/kubernetes-driver

FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5 AS podman-driver
ARG SOURCE_REVISION=uncommitted
LABEL org.opencontainers.image.title="Strix Podman driver" org.opencontainers.image.version="0.5.0" org.opencontainers.image.revision=$SOURCE_REVISION
COPY --from=podman-driver-builder /strix-podman-driver /strix-podman-driver
COPY --from=builder /source/target/release/strix-manager /strix-manager
USER 65532:65532
ENTRYPOINT ["/strix-podman-driver"]

FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5 AS kubernetes-driver
ARG SOURCE_REVISION=uncommitted
LABEL org.opencontainers.image.title="Strix Kubernetes driver" org.opencontainers.image.version="0.5.0" org.opencontainers.image.revision=$SOURCE_REVISION
COPY --from=kubernetes-driver-builder /strix-kubernetes-driver /strix-kubernetes-driver
COPY --from=builder /source/target/release/strix-kube-templates /strix-kube-templates
USER 65532:65532
ENTRYPOINT ["/strix-kubernetes-driver"]

FROM gcr.io/distroless/static-debian13:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5 AS console
ARG SOURCE_REVISION=uncommitted
LABEL org.opencontainers.image.title="Strix Manager" org.opencontainers.image.version="0.5.0" org.opencontainers.image.revision=$SOURCE_REVISION
COPY --from=builder /source/target/release/strix-manager /strix-manager
COPY --from=builder /source/target/release/strix-gateway /strix-gateway
COPY --from=builder /source/target/release/strix-admission /strix-admission
USER 65532:65532
# Set STRIX_HEALTHCHECK_MODE=controller when running /strix-manager controller.
HEALTHCHECK --interval=30s --timeout=3s CMD ["/strix-manager", "healthcheck"]
ENTRYPOINT ["/strix-manager"]
