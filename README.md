# Mask Grimoire Courier

Mask Grimoire Courier (Courier for short) is an unofficial Messenger client
for the Linux desktop. It is one program: a GTK 4 window written in Rust
(`gtk/`) with a Go core linked into it (`core/`). The core uses [messagix](https://github.com/mautrix/meta), the library of the
mautrix-meta bridge, to talk to Meta: Lightspeed for regular chats, the
WhatsApp-based protocol for end-to-end encrypted ones. It keeps the chats in
SQLite.

Courier is not affiliated with, endorsed by or supported by Meta.
"Messenger" and "Facebook" are trademarks of Meta Platforms, Inc.

## The name

The name stands in for "Facebook Messenger", word for word: mask for face,
grimoire for book, courier for messenger. Courier is unofficial, and
"Facebook" and "Messenger" are trademarks of Meta, so it does not use them.

## Status and risks

Courier is a personal project. It is unofficial and has no connection to Meta.

- **Your account.** Courier logs in as you, with your own Facebook session, the
  way the website does. Meta does not allow unofficial clients and may ask for
  extra checks, log you out, or restrict or lock an account that uses one.
  Use Courier at your own risk.
- **It can break.** Meta has no public API for this. Courier can stop working
  whenever Meta changes something, and a fix can take time.
- **What is on your disk.** The data folder holds your session cookies, the
  keys of your encrypted chats, and a database with your messages. None of it
  is encrypted. Anyone who can read the folder can read your chats and act as
  you. Keep it out of backups and synced folders that other people can read.
- **Log in on each computer; don't copy the data folder.** Courier on several
  computers is fine when each one logged in by itself: each is then its own
  device, like two browsers. A copied data folder is the same device twice,
  with the same encryption keys, and two copies online put that encryption
  out of step. To look at a copy, use offline mode (see below).
- **What it does.** Text, replies, reactions, mentions, attachments, read
  receipts, encrypted chats and their history.
- **What it does not do.** Calls, stories, polls, view-once media, starting
  a new chat, notifications, editing or unsending a message.
- It is tested only on Fedora with KDE.

## Install

From the repository at <https://repo.zakius.xyz>, which brings updates and
lists Courier in Discover and GNOME Software:

On Fedora:

    sudo curl -fsSLo /etc/yum.repos.d/zakius.repo https://repo.zakius.xyz/zakius.repo
    sudo dnf install courier

On Debian 13 (Trixie), Debian testing, or Ubuntu 25.10+:

    sudo curl -fsSLo /usr/share/keyrings/zakius.gpg https://repo.zakius.xyz/zakius.gpg
    echo "deb [signed-by=/usr/share/keyrings/zakius.gpg] https://repo.zakius.xyz/deb stable main" \
      | sudo tee /etc/apt/sources.list.d/zakius.list
    sudo apt update && sudo apt install courier

Each release also has the `.rpm`, `.deb`, Linux tarball and experimental Windows zip.

## Build

The build script needs docker and a Fedora host (it reads the installed GTK
version with `rpm`). It builds in a Fedora 45 container that has the same GTK
version as your system, so nothing is installed on the host.

    gtk/build.sh

The script runs `go vet`, `go test` and `cargo test`, then builds two
programs in `gtk/target/release/`:

- `courier`: the app.
- `courier-login`: the login window. The app starts it only when you log in.

The first build takes a few minutes. Later builds use the caches in
`~/.cache/mgc-build`.

GitHub Actions runs the same checks and build on every push: Linux in a
Debian 13 (Trixie) container (producing the tarball, `.deb`, and a Fedora 45
`.rpm`), and Windows in MSYS2 UCRT64 (`.github/workflows/build.yml`).

On another distribution, install Go 1.26 or later, Rust with cargo, a C
compiler and the development packages of GTK 4 (4.18 or later), WebKitGTK 6.0
and dav1d. Then run `cargo build --release` in `gtk/`. This path is not
tested.

`gtk/build-windows.sh` makes an experimental Windows build, not yet tested
on Windows. `docs/windows.md` describes its state.

## Run

    gtk/target/release/courier

The program needs GTK 4. The login window also needs WebKitGTK for GTK 4:

    sudo dnf install webkitgtk6.0

Keep `courier-login` in the same folder as `courier`. `style.css` is built
into the binary.

Closing the window quits Courier. When Courier is not running, messages wait on
Meta's side until the next start.

### Data

Courier keeps its data in `~/.local/share/mgc`:

| File | Contents |
| --- | --- |
| `mgc.db` | Chats, and the keys of this device for encrypted chats. |
| `cookies.json` | Your Facebook session. |
| `media/` | Downloaded pictures and attachments. |
| `lock` | Stops a second Courier from using the same folder. |

Pictures that you paste wait in `~/.cache/mgc/pasted` until they are sent.
Files that you save from a chat go to your Downloads folder.

Do not delete `mgc.db`. If you do, Courier registers a new device for encrypted
chats on your account.

The folder does not depend on the application ID (`io.github.zakius.courier`; the
login window is `io.github.zakius.courier.login`).

To use another folder, set `MGC_DATA=/path/to/folder`.

To remove Courier's access, delete the data folder and log the session out in
Facebook's settings.

## Log in

When there is no saved session, or Facebook ends it (also while Courier runs),
Courier shows a login page instead of the chats. While Courier connects, the stored
chats already show. Anything that needs Meta, such as sending, waits up to 30
seconds for the connection.

1. Click **Log in with Facebook**. A separate window opens facebook.com.
2. Log in there. Facebook's own pages handle two-factor codes and security
   checks.
3. When facebook.com shows your feed or inbox, the window closes and Courier
   continues with your chats.

Courier checks the session with Facebook before it saves it to
`cookies.json`. The login window keeps nothing on disk. It hands the session
to Courier through a file in `$XDG_RUNTIME_DIR` that only you can read, and Courier
deletes that file at once.

A data folder belongs to one account: the first login records it. If you log
in as another account, Courier refuses. Use another folder with `MGC_DATA` for the
other account.

You can also log in by putting a `cookies.json` with your `c_user`, `xs` and
`datr` cookies from facebook.com into the data folder:

    {"c_user": "1000…", "xs": "…", "datr": "…"}

### Encrypted history

If your account has a Messenger PIN for encrypted chat history, Courier asks for
it above the chat list. Enter the 6-digit PIN to load older encrypted
messages. Meta allows only a few wrong attempts.

## Offline mode

For testing, `MGC_OFFLINE=1` opens a data folder without connecting to Meta.
Chats, messages and downloaded media show. Everything that would reach Meta
fails: sending, reactions, read receipts, the PIN, logging in and downloads.
It never opens facebook.com: a folder without an account shows only a
message. Offline mode needs `MGC_DATA`, and you should point it at a copy:

    mkdir /tmp/mgc-copy
    cp -a ~/.local/share/mgc/mgc.db* ~/.local/share/mgc/media /tmp/mgc-copy/
    MGC_OFFLINE=1 MGC_DATA=/tmp/mgc-copy gtk/target/release/courier

## Other settings

| Variable | Effect |
| --- | --- |
| `MGC_DEBUG=1` | More detailed logs on stderr. |
| `MGC_DUMP=<dir>` | Writes everything Meta sends to `<dir>` as JSON. The folder must exist. The files contain your messages. |
| `GSK_RENDERER` | GTK's renderer. Courier uses `gl` when this is not set. |

## How it fits together

GTK runs on the main thread. The Go runtime runs on its own threads. The
window calls the core from worker threads through a small C API (see
`core/api.go`) and gets live events through a callback.

## License

AGPL-3.0-or-later; see `LICENSE`. Courier must use this license because the core
links mautrix-meta (AGPL) and libsignal (GPL).
