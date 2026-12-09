# Keeping messagix current

Meta changes its endpoints and protocol without notice. mautrix/meta, where
messagix lives, usually fixes such breaks within days. Courier does not build
upstream main: `core/go.mod` replaces `go.mau.fi/mautrix-meta` with branch
`courier` of github.com/zakius/meta. That branch is an older upstream commit
plus Courier's own patches and fixes backported from upstream. Upstream main
needs `GOEXPERIMENT=jsonv2` to build; issue #12 tracks moving to it.

Branch `upstream-reviewed` of the fork points at the newest upstream commit
whose history has been checked for fixes Courier needs.

## Checking upstream

Keep a clone with both remotes in `~/.cache/mautrix-meta-src`: `origin` is
https://github.com/mautrix/meta and the fork is pushed over SSH as
`git@github.com:zakius/meta.git`.

1. Fetch both. List upstream commits after `upstream-reviewed` that touch
   `pkg/messagix`: `git log --reverse <reviewed>..origin/main -- pkg/messagix`.
2. Pick the ones Courier needs: fixes for Facebook or Messenger behavior that
   Courier uses, such as endpoints, login and cookies, the Lightspeed socket,
   E2EE registration and connection, media upload and download, sync tables,
   doc_ids and app versions. Grep `core/` for the symbols a commit touches when
   in doubt. Skip new features, refactors, Instagram-only paths (`instameow`,
   `ig*`, `bloks` Instagram flows) and anything outside `pkg/messagix`. Skip
   commits whose subject is already on `courier`.
3. Cherry-pick them onto `courier` with `-x`, oldest first. In a conflict
   outside `pkg/messagix` (the bridge's `pkg/connector` and the like), keep
   the `courier` side. A fix that needs `encoding/json/v2` or a large
   prerequisite can't be backported: report it on issue #12.
4. Test Courier against the result before pushing: in `golang:1.26`, copy
   `core/`, run `go mod edit -replace go.mau.fi/mautrix-meta=<clone>`, then
   `go build ./... && go vet . && go test .`.
5. Push `courier` to the fork and move `upstream-reviewed` to the commit you
   reviewed up to. Move it also when nothing was needed, but not past a
   needed fix you couldn't apply.
6. In Courier, point the replace at the new commit with
   `go mod edit -replace go.mau.fi/mautrix-meta=github.com/zakius/meta@<sha>`
   and `go mod tidy`, then land it through a PR that lists the backported
   upstream PRs and what each fixes.
