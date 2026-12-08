# A Windows build

## Status

Done, but not tested on Windows yet:

- `gtk/build-windows.sh` cross-builds `courier.exe` on Linux, in a Fedora 45
  container with Fedora's mingw GTK, and packs it with the DLLs, GStreamer
  plugins, schemas and fontconfig files it needs into
  `gtk/target/x86_64-pc-windows-gnu/courier-windows-x86_64.zip`. Start
  `bin\courier.exe` from the unpacked folder.
- The data folder lock uses `LockFileEx`. The Unix-only code (`mallopt`,
  signals, the FIFO test) builds only on Unix.
- A release build opens no console window.
- Videos play through Windows' own H.264 and AAC decoders (Media Foundation),
  so the Windows "N" editions, which lack Media Foundation, can't play them.
- The GitHub Actions `windows` job builds with MSYS2 and runs the Go and
  Rust tests on Windows.

Not done:

- `courier-login` (the WebView2 login window). Until then, log in with a
  `cookies.json` in `%LOCALAPPDATA%\mgc`.
- AVIF pictures: Fedora has no mingw dav1d, so the cross build leaves them
  out.

The rest of this file is the assessment that came before the work.

## Summary

A Windows build is possible. The chat window and the Go core need small
changes. The login window needs a rewrite, because WebKitGTK does not exist
on Windows. The largest part of the work is the build and the packaging, not
the code. A rough estimate is one to two weeks for someone who knows the
code, most of it spent on packaging and on testing media playback.

## Toolchain

Use MSYS2 with the UCRT64 environment and the Rust target
`x86_64-pc-windows-gnu`.

- Go builds a `c-archive` on Windows only with a MinGW-w64 gcc. The archive
  links with the GNU toolchain, not with MSVC. `go-sqlite3` also needs cgo and
  gcc.
- MSYS2 has GTK 4, GLib, Pango, GStreamer and dav1d as packages
  (`mingw-w64-ucrt-x86_64-gtk4`, `-gstreamer`, `-gst-plugins-good`,
  `-gst-libav`, `-dav1d`, `-go`, `-rust`, `-pkgconf`).
- gvsbuild builds GTK with MSVC. That would need the MSVC Rust target, and
  then the Go core cannot be a static archive. It would have to become a DLL
  (`-buildmode=c-shared`) with an import library. This is more work for no
  gain, so MSYS2 is the better choice.

`gtk/build.rs` needs one change: a Go archive on Windows needs some system
libraries that Rust does not link by itself (at least `ws2_32`, `winmm`,
`ntdll` and `bcrypt`; the linker errors show the exact list).

`gtk/build.sh` is for a Fedora host with docker. A Windows build needs its
own script, or a GitHub Actions job with `msys2/setup-msys2`.

## Code that is Linux-only today

| Where | What | Change |
| --- | --- | --- |
| `core/main.go`, `start` | `syscall.Flock` locks the data folder | `LockFileEx` from `golang.org/x/sys/windows` (already a dependency), in a file with a build tag |
| `core/upload_test.go` | `syscall.Mkfifo` in `TestReadUploads` | Move the FIFO case into a test file with a `!windows` build tag |
| `gtk/src/main.rs`, `early` and `tune_malloc` | `mallopt` and the `.init_array` section, behind `cfg(target_env = "gnu")` | The Windows GNU target also has `target_env = "gnu"`, so the condition must also ask for `target_os = "linux"`. Windows then gets GTK's default renderer |
| `gtk/src/main.rs`, `main` | `glib_unix` signal handlers for SIGINT and SIGTERM | `cfg(unix)`; make the `glib-unix` dependency Unix-only in `Cargo.toml` |
| `gtk/src/bin/courier-login.rs` | WebKitGTK, and `OpenOptionsExt::mode(0o600)` | See "The login window" |

File modes (`0o600`, `0o700`) do nothing on Windows. The files are still
private, because they are in the user's profile folder, which other users
cannot read.

There is no D-Bus, portal or KDE call in Courier's own code. GTK does that work:

- `gtk::FileDialog`, `gtk::UriLauncher` and `gio::Subprocess` have Windows
  implementations.
- `gtk::FileLauncher::open_containing_folder` (after "Save to Downloads")
  must be tested. If it fails, the notice with the saved path still shows.
- `gtk::Application` uses D-Bus to hand a second launch to the running
  window. On Windows GLib starts its own bus, which is less reliable. The
  lock on the data folder is the real guard, so port the lock first.
- `load_style` in `gtk/src/app/window.rs` reads the dark or light preference
  from GTK's settings, with a workaround for KDE. Check that GTK reports the
  Windows setting; if not, read `AppsUseLightTheme` from the registry.
- `gio::content_type_guess` returns file extensions on Windows, not MIME
  types. `local_media` in `gtk/src/mgccore.rs` converts them with
  `content_type_get_mime_type`, which reads the registry and can fail for
  some types. The effect is small: a picture that is being sent shows as a
  file name until the send is confirmed.

## The login window

`courier-login` is a separate program on purpose, so the web engine runs only
during a login. That makes it easy to replace on one platform. Its contract
is small: it gets the login parameters as JSON and an output path, and it
writes the session cookies to that path when the page reaches the inbox.

On Windows, use WebView2. It is part of Windows 11 and of current Windows 10.
Two ways:

- The `wry` crate, which uses WebView2 on Windows and can set the user agent
  and read the cookies of a URL, including HttpOnly ones (`xs` is HttpOnly).
- The `webview2-com` crate directly, with `ICoreWebView2CookieManager`.

WebView2 always keeps a profile folder. To keep the promise that the login
leaves nothing on disk, give it a new temporary folder and delete it when the
window closes.

The app passes the hand-off file's path from `glib::user_runtime_dir()`. On
Windows that is a folder in the user's profile, which is private enough. The
`.mode(0o600)` call must go behind `cfg(unix)`.

Without any of this, a Windows build can still log in: put a `cookies.json`
into the data folder, as the README describes. That is enough for a first
test build without `courier-login`.

## Paths

The code asks GLib for its folders, so it needs no change:

| Use | Linux | Windows |
| --- | --- | --- |
| Data (`glib::user_data_dir()/mgc`) | `~/.local/share/mgc` | `%LOCALAPPDATA%\mgc` |
| Pasted pictures (`glib::user_cache_dir()/mgc/pasted`) | `~/.cache/mgc/pasted` | `%LOCALAPPDATA%\Microsoft\Windows\INetCache\mgc\pasted` |
| Saved files | Downloads | Downloads |

The data folder's path goes to the Go core as bytes. Rust gives UTF-8 for
every valid Windows path, and Go expects UTF-8, so this works.

## Media

- Pictures are decoded by the `image` crate, which works the same on
  Windows. The `avif-native` feature needs dav1d at build time.
- Videos, GIFs and voice clips use `gtk::Video`, which needs GTK's GStreamer
  backend and the GStreamer plugins for MP4, H.264 and AAC. They must be
  shipped with the app. This is the part most likely to cause trouble.
- Emoji use the system font (Segoe UI Emoji).

## Notifications

Courier has none on any platform, so there is nothing to port. If they are added
later with `gio::Notification`, note that GLib's Windows backend does very
little; Windows toasts would need the WinRT API.

## Packaging

A GTK app on Windows ships its own libraries: the GTK, GLib, Pango, Cairo and
GStreamer DLLs, the GStreamer plugins, GLib's schemas and the icon theme.
Expect a folder of 100 MB or more. The usual way is to copy the DLLs that
`ldd` lists from MSYS2 next to the two programs and to make an installer or a
zip from that folder.

## Suggested order

1. Build the core alone on MSYS2 (`go build -buildmode=c-archive`), with the
   lock ported.
2. Build `courier` without `courier-login`, and test it in offline mode on a copy
   of a data folder.
3. Test online with a `cookies.json` from a browser.
4. Write the WebView2 login window.
5. Package, and test media playback on a clean Windows install.
