#!/bin/sh
# Packs courier.exe with the GTK and GStreamer runtime files it needs into a
# folder and a zip next to it. Works both in build-windows.sh's Fedora mingw
# container (defaults) and natively in MSYS2 UCRT64 (MINGW_PREFIX=/ucrt64).
# The usual bin/ lib/ share/ layout: GLib finds its data from bin/'s parent;
# GStreamer is pointed at lib/ by courier.exe itself (windows_env in main.rs).
set -e
M="${MINGW_PREFIX:-/usr/x86_64-w64-mingw32/sys-root/mingw}"
T="${OUT_DIR:-/src/gtk/target/x86_64-pc-windows-gnu}"
BIN="${BIN:-$T/release/courier.exe}"
if [ -z "${OBJDUMP:-}" ]; then
  if command -v x86_64-w64-mingw32-objdump >/dev/null 2>&1; then
    OBJDUMP=x86_64-w64-mingw32-objdump
  else
    OBJDUMP=objdump
  fi
fi

P="$T/courier-windows-x86_64"
rm -rf "$P" "$P.zip"
mkdir -p "$P/bin" "$P/lib/gstreamer-1.0" "$P/libexec/gstreamer-1.0" "$P/share/glib-2.0/schemas" "$P/etc"
cp "$BIN" "$P/bin/"
# GLib starts other programs through these helpers
cp "$M"/bin/gspawn-win64-helper*.exe "$P/bin/"
if [ -f "$M/libexec/gstreamer-1.0/gst-plugin-scanner.exe" ]; then
  cp "$M/libexec/gstreamer-1.0/gst-plugin-scanner.exe" "$P/libexec/gstreamer-1.0/"
fi
# what gtk::Video needs to play Messenger's MP4s (H.264 and AAC through
# Windows' own decoders) and to play sound; GTK hands frames over through
# d3d12 or opengl's glsinkbin and reads the file through gio's giostreamsrc
for p in coreelements typefindfunctions playback isomp4 audioconvert audioresample audioparsers \
    videoconvertscale autodetect volume wasapi wasapi2 directsound mediafoundation d3d11 d3d12 opengl gio videoparsersbad app; do
  if [ -f "$M/lib/gstreamer-1.0/libgst$p.dll" ]; then
    cp "$M/lib/gstreamer-1.0/libgst$p.dll" "$P/lib/gstreamer-1.0/"
  fi
done
cp -r "$M/lib/gdk-pixbuf-2.0" "$P/lib/"
cp -r "$M/etc/fonts" "$P/etc/"
# fontconfig's own list for emoji puts Segoe UI Symbol, which has no color,
# ahead of Segoe UI Emoji
cat > "$P/etc/fonts/conf.d/65-emoji.conf" <<'CONF'
<?xml version="1.0"?>
<!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
<fontconfig>
  <alias binding="strong">
    <family>emoji</family>
    <prefer><family>Segoe UI Emoji</family></prefer>
  </alias>
</fontconfig>
CONF
cp "$M"/share/glib-2.0/schemas/*.xml "$P/share/glib-2.0/schemas/"
glib-compile-schemas "$P/share/glib-2.0/schemas"
# every DLL any of those loads, found by walking their import tables; the
# ones not in mingw's bin are Windows' own
while :; do
  added=0
  for dll in $(find "$P" \( -name '*.exe' -o -name '*.dll' \) -exec "$OBJDUMP" -p {} + 2>/dev/null | sed -n 's/^[[:space:]]*DLL Name: //p' | sort -u); do
    if [ -f "$M/bin/$dll" ] && [ ! -f "$P/bin/$dll" ]; then
      cp "$M/bin/$dll" "$P/bin/"
      added=1
    fi
  done
  [ "$added" = 1 ] || break
done
cd "$T"
if command -v zip >/dev/null 2>&1; then
  zip -qr "courier-windows-x86_64.zip" "courier-windows-x86_64"
else
  powershell.exe -NoProfile -Command "Compress-Archive -Path 'courier-windows-x86_64' -DestinationPath 'courier-windows-x86_64.zip' -Force"
fi
du -sh "$P" "$P.zip"
