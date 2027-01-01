# Standalone builds use the attested base from main candidate ab0f887. Image
# CI overrides it with the base built from the same checkout as this image.
ARG WORKSPACE_BASE_IMAGE=ghcr.io/memeloop-online/memeloop-workspace-control-workspace@sha256:536d04b4472db07142ad412b7ca5cc349103800660248694d36d99c5e6137eb4
FROM ${WORKSPACE_BASE_IMAGE} AS workspace-base

FROM workspace-base AS toolchain
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl xz-utils \
    && rm -rf /var/lib/apt/lists/*
COPY rust.sha256 /tmp/rust.sha256
RUN set -eu; \
    mkdir /tmp/rust; cd /tmp/rust; \
    while read -r checksum archive; do \
      curl --fail --silent --show-error --location --retry 3 \
        --output "$archive" "https://static.rust-lang.org/dist/2026-08-20/$archive"; \
    done </tmp/rust.sha256; \
    sha256sum --strict --check /tmp/rust.sha256; \
    for archive in *.tar.xz; do \
      tar -xJf "$archive"; \
      "./${archive%.tar.xz}/install.sh" --prefix=/opt/mwc-rust --disable-ldconfig; \
    done

FROM workspace-base
RUN apt-get update \
    && apt-get install -y --no-install-recommends gcc libc6-dev git libssl-dev make pkg-config \
    && rm -rf /var/lib/apt/lists/*
COPY --from=toolchain /opt/mwc-rust/ /opt/mwc-rust/
ENV PATH="/opt/mwc-rust/bin:${PATH}"

RUN set -eu; \
    test -x /usr/local/bin/mwc-workspace-bootstrap; \
    test -x /usr/sbin/sshd; \
    test -x /usr/bin/ssh-keygen; \
    command -v jq; command -v install; \
    rustc --version | grep -F 'rustc 1.98.0 '; \
    cargo --version | grep -F 'cargo 1.98.0 '; \
    rustfmt --version; cargo clippy --version; \
    project="$(mktemp -d)"; trap 'rm -rf "$project"' EXIT; \
    chown workspace:workspace "$project"; \
    runuser -u workspace -- cargo new --quiet --vcs none --name mwc_smoke "$project/smoke"; \
    runuser -u workspace -- cargo run --quiet --offline --manifest-path "$project/smoke/Cargo.toml"
