#!/bin/sh
# Builds Courier as a Debian 13 (Trixie) .deb in a debian:trixie container
# (linking against Trixie's GTK 4.18, WebKitGTK 6.0 and dav1d). Shares
# build.sh's caches and writes into gtk/target-deb/ + deb/.
set -e
cd "$(dirname "$0")/.."
CACHE="$HOME/.cache/mgc-build"
mkdir -p "$CACHE/cargo" "$CACHE/gomod" "$CACHE/gocache"
docker build -q -t mgc-build-deb:trixie -f - . >/dev/null <<'IMAGE'
FROM debian:trixie
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
    ca-certificates curl gcc libc6-dev pkg-config dpkg-dev \
    libgtk-4-dev libwebkitgtk-6.0-dev libdav1d-dev \
  && rm -rf /var/lib/apt/lists/*
RUN GO_VER=$(curl -fsSL 'https://go.dev/VERSION?m=text' | head -1) \
  && curl -fsSL "https://go.dev/dl/${GO_VER}.linux-amd64.tar.gz" | tar -C /usr/local -xzf -
ENV PATH="/usr/local/go/bin:/usr/local/cargo/bin:${PATH}"
ENV RUSTUP_HOME="/usr/local/rustup" CARGO_HOME="/usr/local/cargo"
RUN curl -fsSL https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable --no-modify-path \
  && chmod -R a+rX /usr/local/rustup /usr/local/cargo
IMAGE
docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -v "$PWD:/src" \
  -v "$CACHE/cargo:/cargo" -v "$CACHE/gomod:/gomod" -v "$CACHE/gocache:/gocache" \
  -e CARGO_HOME=/cargo -e GOMODCACHE=/gomod -e GOCACHE=/gocache \
  -e CARGO_TARGET_DIR=/src/gtk/target-deb \
  -e GOFLAGS=-modcacherw -e GOTOOLCHAIN=local -e GOEXPERIMENT=jsonv2 \
  -e VERSION="${VERSION:-}" \
  mgc-build-deb:trixie sh -c '
    cd /src/core && go vet . && go test . &&
    cd /src/gtk && cargo test --release --locked -q && cargo build --release --locked &&
    BIN_DIR=/src/gtk/target-deb/release OUT_DIR=/src/deb sh /src/gtk/package-deb.sh
  '
