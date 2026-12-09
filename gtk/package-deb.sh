#!/bin/sh
# Packs the release binaries (courier and courier-login) into a Debian .deb
# package with automatic shared-library Depends from dpkg-shlibdeps.
#   VERSION=0.1.8 BIN_DIR=gtk/target/release OUT_DIR=deb sh gtk/package-deb.sh
set -e
ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC="$ROOT/gtk"
VERSION="${VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' "$SRC/Cargo.toml" | head -1)}"
BIN_DIR="${BIN_DIR:-$SRC/target/release}"
OUT_DIR="${OUT_DIR:-$ROOT/deb}"
ARCH="$(dpkg --print-architecture)"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# dpkg-shlibdeps expects debian/control and binaries directly under debian/<pkg>/
PKG="$WORK/shlibs/debian/courier"
install -Dm755 "$BIN_DIR/courier" "$PKG/usr/bin/courier"
install -Dm755 "$BIN_DIR/courier-login" "$PKG/usr/bin/courier-login"
install -Dm644 "$SRC/data/io.github.zakius.courier.desktop" "$PKG/usr/share/applications/io.github.zakius.courier.desktop"
install -Dm644 "$SRC/data/io.github.zakius.courier.login.desktop" "$PKG/usr/share/applications/io.github.zakius.courier.login.desktop"
install -Dm644 "$SRC/data/io.github.zakius.courier.svg" "$PKG/usr/share/icons/hicolor/scalable/apps/io.github.zakius.courier.svg"
mkdir -p "$PKG/usr/share/metainfo"
sed -e "s/@VERSION@/$VERSION/" -e "s/@DATE@/$(date -u +%F)/" \
  "$SRC/data/io.github.zakius.courier.metainfo.xml" > "$PKG/usr/share/metainfo/io.github.zakius.courier.metainfo.xml"
install -Dm644 "$ROOT/LICENSE" "$PKG/usr/share/doc/courier/copyright"
install -Dm644 "$ROOT/README.md" "$PKG/usr/share/doc/courier/README.md"

# dpkg-shlibdeps expects debian/control and a DEBIAN/ dir inside the package root
mkdir -p "$PKG/DEBIAN"
cat > "$WORK/shlibs/debian/control" <<'STUB'
Source: courier

Package: courier
Architecture: any
STUB
DEPS=$(cd "$WORK/shlibs" && dpkg-shlibdeps -O "debian/courier/usr/bin/courier" "debian/courier/usr/bin/courier-login" | sed -n 's/^shlibs:Depends=//p')
# Courier relies on GTK 4.18+ behavior even if linked symbols exist in older GTK 4
DEPS=$(printf '%s\n' "$DEPS" | sed 's/libgtk-4-1 ([^)]*)/libgtk-4-1 (>= 4.18)/')
case "$DEPS" in
  *"libgtk-4-1 ("*) ;;
  *) DEPS="${DEPS:+$DEPS, }libgtk-4-1 (>= 4.18)" ;;
esac

SIZE=$(du -sk "$PKG" | awk '{print $1}')
cat > "$PKG/DEBIAN/control" <<CONTROL
Package: courier
Version: ${VERSION}-1
Architecture: ${ARCH}
Section: net
Priority: optional
Maintainer: zakius <2071503+zakius@users.noreply.github.com>
Homepage: https://github.com/zakius/courier
Installed-Size: ${SIZE}
Depends: ${DEPS}
Recommends: libgtk-4-media-gstreamer, librsvg2-common
Description: Unofficial Messenger client for the Linux desktop
 Mask Grimoire Courier is an unofficial Messenger client for the Linux
 desktop, built with GTK 4.
CONTROL
(cd "$PKG" && find usr -type f -print0 | sort -z | xargs -0 md5sum) > "$PKG/DEBIAN/md5sums"

mkdir -p "$OUT_DIR"
OUT="$OUT_DIR/courier_${VERSION}-1_${ARCH}.deb"
dpkg-deb --root-owner-group --build "$PKG" "$OUT" >/dev/null
echo "Built $OUT"
dpkg-deb -I "$OUT" | grep -E '^( Package:| Version:| Architecture:| Depends:)'
