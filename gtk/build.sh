#!/bin/sh
# Builds Courier in a Fedora 45 container against the host's exact GTK version:
# the Go core as a static library (from build.rs), the app that links it
# (target/release/courier) and the login window (target/release/courier-login).
# Runs go vet, go test and cargo test first. The image, the cargo and Go
# caches (~/.cache/mgc-build) and target/ stay between builds.
set -e
cd "$(dirname "$0")/.."
GTK=$(rpm -q --qf '%{VERSION}-%{RELEASE}' gtk4)
CACHE="$HOME/.cache/mgc-build"
mkdir -p "$CACHE/cargo" "$CACHE/gomod" "$CACHE/gocache"
docker build -q -t "mgc-build:$GTK" -f - . >/dev/null <<IMAGE
FROM registry.fedoraproject.org/fedora:45
RUN dnf -y -q install golang cargo rust gcc libdav1d-devel gtk4-devel-$GTK webkitgtk6.0-devel && dnf clean all
IMAGE
docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -v "$PWD:/src" -v "$CACHE/cargo:/cargo" -v "$CACHE/gomod:/gomod" -v "$CACHE/gocache:/gocache" \
  -e CARGO_HOME=/cargo -e GOMODCACHE=/gomod -e GOCACHE=/gocache -e GOFLAGS=-modcacherw -e GOTOOLCHAIN=local -e GOEXPERIMENT=jsonv2 \
  "mgc-build:$GTK" sh -c "
  cd /src/core && go vet . && go test . &&
  cd /src/gtk && cargo test --release -q && cargo build --release"
