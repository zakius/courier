#!/bin/sh
# Packs courier.exe with the parts of Fedora's mingw GTK and GStreamer it
# needs into a folder and a zip next to it. Runs inside build-windows.sh's
# container, after the build. The usual bin/ lib/ share/ layout: GLib finds
# its data from bin/'s parent; GStreamer is pointed at lib/ by courier.exe
# itself (windows_env in main.rs).
set -e
M=/usr/x86_64-w64-mingw32/sys-root/mingw
T=/src/gtk/target/x86_64-pc-windows-gnu
P=$T/courier-windows-x86_64
rm -rf "$P" "$P.zip"
mkdir -p "$P/bin" "$P/lib/gstreamer-1.0" "$P/libexec/gstreamer-1.0" "$P/share/glib-2.0/schemas" "$P/etc"
cp "$T/release/courier.exe" "$P/bin/"
# GLib starts other programs through these helpers
cp "$M"/bin/gspawn-win64-helper*.exe "$P/bin/"
cp "$M/libexec/gstreamer-1.0/gst-plugin-scanner.exe" "$P/libexec/gstreamer-1.0/"
# what gtk::Video needs to play Messenger's MP4s (H.264 and AAC through
# Windows' own decoders) and to play sound; GTK hands frames over through
# d3d12 or opengl's glsinkbin and reads the file through gio's giostreamsrc
for p in coreelements typefindfunctions playback isomp4 audioconvert audioresample audioparsers \
    videoconvertscale autodetect volume wasapi directsound mediafoundation d3d11 d3d12 opengl gio videoparsersbad app; do
  cp "$M/lib/gstreamer-1.0/libgst$p.dll" "$P/lib/gstreamer-1.0/"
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
  for dll in $(find "$P" -name '*.exe' -o -name '*.dll' | xargs -n1 x86_64-w64-mingw32-objdump -p 2>/dev/null | sed -n 's/^\s*DLL Name: //p' | sort -u); do
    if [ -f "$M/bin/$dll" ] && [ ! -f "$P/bin/$dll" ]; then
      cp "$M/bin/$dll" "$P/bin/"
      added=1
    fi
  done
  [ $added = 1 ] || break
done
cd "$T" && zip -qr "courier-windows-x86_64.zip" "courier-windows-x86_64"
du -sh "$P" "$P.zip"
