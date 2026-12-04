FROM docker.io/library/rust:1.96.0-alpine3.24@sha256:42cc159f02dd5f56e62f5131c54fb3c321050ba5660b04e54d348f3e21ac1dbf AS builder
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
WORKDIR /source
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src
COPY web ./web
COPY fixtures ./fixtures
RUN --mount=type=cache,target=/usr/local/cargo/registry cargo fetch --locked && \
    cargo build --locked --offline --release --bins

FROM scratch AS helper
COPY --from=builder /source/target/release/strix-host /strix-host

FROM gcr.io/distroless/static-debian13:nonroot@sha256:89e00a7e78df216bcbf495e7f43135f03ddbd3e98024a4104731872d6c8cf3c6 AS console
ARG SOURCE_REVISION=uncommitted
LABEL org.opencontainers.image.title="Strix Manager" org.opencontainers.image.version="0.5.0" org.opencontainers.image.revision=$SOURCE_REVISION
COPY --from=builder /source/target/release/strix-manager /strix-manager
USER 65532:65532
HEALTHCHECK --interval=30s --timeout=3s CMD ["/strix-manager", "healthcheck"]
ENTRYPOINT ["/strix-manager"]
