# folknor/iced

A patch carrier, not a place for general iced development. `master` is
squidowl's iced plus our own commits on top. squidowl/iced is in turn a fork
of iced-rs/iced.

## Layout

- Base: `upstream/widget-impl` (remote `upstream` = squidowl/iced). squidowl
  moves between branches when they rebase (previously `arboard-full-patch`),
  so check which branch they are actually using before rebasing:
  `gh api repos/squidowl/iced/branches --jq ".[].name"`.
- On top: our commits only. Keep them few and self-contained so catch-ups
  stay mechanical: the sluggrs text renderer replacing cryoglyph
  (`Cargo.toml` `sluggrs` dep, `wgpu/src`), and this repo's tooling
  (`brokkr.toml`, `AGENTS.md`).
- Remotes in this clone: `origin` = folknor/iced (ours), `upstream` =
  squidowl/iced. Older checkouts had them the other way round.
- Work happens on `master` and is published to `master` on `origin`, which
  downstream apps (e.g. ratatoskr) point their iced dependency at. Push with
  `git push --force-with-lease origin master`. Other branches on `origin`
  are historical; `sluggrs` is the old publish branch, kept until every
  downstream app has moved off it.

## Moving to a new squidowl base

1. `git fetch upstream`, then confirm the tracking ref is live:
   `git ls-remote upstream <base>` must match `upstream/<base>`. A clone
   whose `remote.upstream.fetch` covers only `master` leaves other branches'
   tracking refs frozen, which once sent a whole catch-up astray.
2. Note our commits: `git log --oneline upstream/<old-base>..master`
3. `git reset --hard upstream/<new-base>`, then cherry-pick those commits.
   squidowl rebases and rewords, so `git cherry` won't match their commits
   by patch-id; compare by subject. Their ports of shared behavior are
   canonical: drop ours rather than carry both.
4. `Cargo.lock` conflicts: take the base's lockfile
   (`git checkout --ours Cargo.lock`) and run `cargo update --workspace`.
5. If the base moved its cosmic-text rev or wgpu major, update sluggrs
   first (see below).
6. `brokkr check`, then push as above. Never `git pull` (merge) after a
   rebase.

## sluggrs

Pinned by git rev to https://github.com/folknor/sluggrs (local checkout at
`../sluggrs`). iced depends on its private `sluggrs-cosmic` workspace
package, the cosmic-text facade, under the local name `sluggrs`; the
published `sluggrs` crate is the neutral core it builds on. The contract
iced's `wgpu/src/text.rs` follows is sluggrs's `reference/wgpu-renderer.md`.
Its `wgpu` and `cosmic-text` must match iced's exactly (same
major, same cosmic-text git rev). A mismatch shows up in `cargo update` as a
second wgpu or cosmic-text being locked. Fix it in sluggrs, push, then bump
the rev here. To try unpushed sluggrs work, use
`[patch."https://github.com/folknor/sluggrs.git"]` in the downstream app's
root workspace, not here.

## Checks

`brokkr check` is the gate. `brokkr.toml` turns off the gremlins check
(upstream's Unicode is not ours to rewrite) and suppresses upstream lints
per file with `allow_exact`. Prefer adding an `allow_exact` entry over
editing upstream files: every local edit to their code is a conflict on the
next rebase.

Known gap: without `[[check]]` sweeps, brokkr runs one all-features sweep
that only exercises the root package's tests, not the workspace crates'.
