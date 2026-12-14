# Keeping messagix current

Meta changes its endpoints and protocol without notice, and the upstreams
usually fix such breaks within days. Courier follows them in whole syncs, and
syncs only when an upstream change is one Courier needs, so the dependencies
don't churn every day.

The upstreams, all checked daily:

- mautrix/meta (messagix). `core/go.mod` replaces `go.mau.fi/mautrix-meta`
  with branch `courier` of github.com/zakius/meta: upstream main plus
  Courier's own patches, currently LSUpdateThreadCustomEmoji
  (mautrix/meta#723). Drop a patch once upstream has it.
- tulir/whatsmeow (`go.mau.fi/whatsmeow`), the E2EE protocol. Courier requires
  it directly.
- beeper/req, which replaces `github.com/imroc/req/v3` and makes Courier's
  HTTP requests look like a browser's. Meta can start rejecting a fingerprint.
  Replaces in a dependency's `go.mod` don't reach Courier, so Courier copies
  this one from mautrix/meta's `go.mod`.
- tulir/libsignal-protocol-go (`go.mau.fi/libsignal`), the E2EE crypto under
  whatsmeow.

mautrix-go and go.mau.fi/util come along at the versions mautrix/meta
requires and aren't checked: neither talks to Meta. Courier's Rust crates
aren't checked either, for the same reason.

messagix needs `GOEXPERIMENT=jsonv2` to build: `gtk/build.rs`, both build
scripts and CI set it.

## Checking

The last commit reviewed in each upstream is kept in
`~/.local/state/courier-upkeep/reviewed`, one `<repo> <sha>` line per
upstream. When the file or a line is missing, start from the version in
`core/go.mod`. Keep clones in `~/.cache/mautrix-meta-src` (remotes `origin`,
https://github.com/mautrix/meta, and the fork, pushed over SSH as
`git@github.com:zakius/meta.git`), `~/.cache/whatsmeow-src`,
`~/.cache/req-src` (https://github.com/beeper/req) and
`~/.cache/libsignal-src` (https://github.com/tulir/libsignal-protocol-go, where
`go.mau.fi/libsignal` points; there is no mautrix/go-libsignal, and cloning a
missing repo over https hangs on a password prompt).

1. List the commits after the reviewed one: in mautrix/meta those touching
   `pkg/messagix`, in the others all of them.
2. Decide whether any is needed: a fix for Facebook or Messenger behavior that
   Courier uses, such as endpoints, login and cookies, the Lightspeed socket,
   E2EE registration, connection and message handling, media upload and
   download, sync tables, doc_ids and app versions. Grep `core/` for the
   symbols a commit touches when in doubt. New features, refactors,
   Instagram-only code (`instameow`, `ig*`, Instagram `bloks` flows) and bridge
   code are not needed.
3. Nothing needed: record the newest commit of each upstream as reviewed and
   stop.

## Syncing

1. Rebase Courier's patches onto mautrix/meta main as a fresh `courier`
   branch and force-push it to the fork. The old commit stays reachable for
   builds through the Go module proxy.
2. In `core/`, point the replace at it. A replace needs the commit's
   pseudo-version, not its SHA: get it with
   `go list -m -f '{{.Version}}' github.com/zakius/meta@<sha>`, then run
   `go mod edit -replace go.mau.fi/mautrix-meta=github.com/zakius/meta@<version>`.
   Copy the `github.com/imroc/req/v3` replace from mautrix/meta's `go.mod`,
   and run `go mod tidy`. When a needed fix is in whatsmeow or libsignal,
   also `go get` that module at its main; when it is in beeper/req, point the
   req replace at req's main instead. Otherwise keep the versions
   mautrix/meta uses.
3. Fix Courier for upstream API changes. When upstream now handles something
   Courier worked around, remove the workaround.
4. Run `gofmt -l core` (CI rejects unformatted code), then `gtk/build.sh`,
   which runs `go vet`, `go test` and the full app build.
5. Land it through a PR named after the needed fixes. List each needed
   upstream PR with what it fixes, and any Courier code changed for API
   changes.
6. Record the commits you synced to as reviewed.

A sync that fails to build or test leaves the reviewed marks where they were,
so the next check sees the needed fix again.

## Landing

The owner wants to hear about a sync only when it needs their decision. Merge
the PR yourself once CI passes on it, rebased on current main, and publish a
release with the next patch version, unless the sync needs a decision:

- Courier code changes beyond adapting to renamed or reshaped APIs, unless
  their worst failure is extra work, such as an extra fetch. Anything that
  could lose, hide, duplicate or wrongly mark messages, change what the UI
  shows or does, or change login and session handling needs a decision.
- Upstream removed or changed behavior that Courier relies on.
- A Courier patch on the fork conflicts, or a new build flag or toolchain is
  needed.
- A failure you couldn't fix.

Write release notes for users, as earlier releases do: what works again or
better, not which dependencies moved.
