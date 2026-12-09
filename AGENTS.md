# Courier

An unofficial Messenger client: a Rust GTK 4 window (`gtk/`) with a Go core (`core/`, on mautrix-meta's messagix) linked in. The README covers building, running, the data folder and offline mode.

## Testing the GUI

Test the GUI off-screen in a container: headless sway with the pixman renderer, a private dbus-daemon, `--network none` and `--cap-add SYS_NICE` (sway has file capabilities). Run Courier with `MGC_OFFLINE=1` and `MGC_DATA` pointing at a copy of a data folder. In that setup:

- wtype drops the first key of each call: send `-k Shift_L` first, then all keys in one call.
- wlrctl clicks and scrolls don't register.
- sway's `move scratchpad` works as minimising: it stops frame callbacks.

Old names (fbm, fbm-native) and what MGC stands for: [trivia.md](trivia.md).

## messagix

`core/go.mod` builds messagix from a fork of mautrix/meta that carries Courier's patches. Go builds need `GOEXPERIMENT=jsonv2`. When Meta breaks something or you update messagix or whatsmeow, follow [docs/messagix.md](docs/messagix.md).
