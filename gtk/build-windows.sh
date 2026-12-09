#!/bin/sh
# Cross-builds courier.exe for 64-bit Windows in a Fedora 45 container, with
# Fedora's mingw GTK, and packs it with everything it needs to run into
# target/x86_64-pc-windows-gnu/courier-windows-x86_64.zip. Runs go vet for
# Windows first; the tests need Windows itself (see the windows job in
# .github/workflows/build.yml). Shares build.sh's caches.
set -e
cd "$(dirname "$0")/.."
CACHE="$HOME/.cache/mgc-build"
mkdir -p "$CACHE/cargo" "$CACHE/gomod" "$CACHE/gocache"
docker build -q -t mgc-build-windows -f - . >/dev/null <<'IMAGE'
FROM registry.fedoraproject.org/fedora:45
RUN dnf -y -q install golang cargo rust gcc mingw64-gcc mingw64-pkg-config mingw64-gtk4 rust-std-static-x86_64-pc-windows-gnu \
  mingw64-gstreamer1-plugins-base mingw64-gstreamer1-plugins-good mingw64-gstreamer1-plugins-bad-free glib2 zip && dnf clean all
IMAGE
docker run --rm -u "$(id -u):$(id -g)" -e HOME=/tmp -v "$PWD:/src" -v "$CACHE/cargo:/cargo" -v "$CACHE/gomod:/gomod" -v "$CACHE/gocache:/gocache" \
  -e CARGO_HOME=/cargo -e GOMODCACHE=/gomod -e GOCACHE=/gocache -e GOFLAGS=-modcacherw -e GOTOOLCHAIN=local -e GOEXPERIMENT=jsonv2 \
  -e GOOS=windows -e GOARCH=amd64 -e CGO_ENABLED=1 -e CC=x86_64-w64-mingw32-gcc -e HOST_CC=gcc \
  -e PKG_CONFIG_ALLOW_CROSS=1 -e PKG_CONFIG=x86_64-w64-mingw32-pkg-config \
  -e CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
  mgc-build-windows sh -c "
  cd /src/core && go vet . &&
  cd /src/gtk && cargo build --release --no-default-features --target x86_64-pc-windows-gnu &&
  sh /src/gtk/package-windows.sh"
