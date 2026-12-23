# Stock `sbx` output corpus

Test data for the adapter's parsers, error classifiers and the stateful stock
model in `src/tests/stock_model.rs`. Loaded by `src/tests/corpus.rs` and the
`stock_inventory` tests.

## `v0.47.0/` — captured

Captured on 2026-10-11 from the installed stock CLI
(`sbx version: v0.47.0 0411f50ee4700fe7bd37e6e7e3aced563e850ca9`, macOS arm64)
with read-only commands only. All exited 0 except where noted.

| File | Command |
| --- | --- |
| `version.stdout` | `sbx version` |
| `*-help.stdout` | `sbx <verb> --help` for create, exec, rm, stop, cp, mount, umount, inspect, ls, `template ls`, `mcp load` |
| `ls-json.stdout` | `sbx ls --json` |
| `template-ls-json.stdout` | `sbx template ls --json` |
| `inspect-missing.stderr` | `sbx inspect --json marsh-nonexistent-zz9` (exit 1, empty stdout) |

Edits: in `ls-json.stdout` the host user's home directory was replaced by
`/Users/user`; nothing else changed. `template-ls-json.stdout` keeps 6 of the
104 rows, verbatim.

The model takes each verb's accepted flags from these help texts, so a flag
stock does not accept fails in tests as it would for real.

## `v0.50.0/` — captured

`ls-json.stdout` is a trimmed `sbx ls --json` (`sbx version: v0.50.0
30d023cb`, macOS arm64, 2026-10-28): four of 70 rows, namely a running
and a stopped marsh VM, another tool's sandbox, and one with
`workspace_missing`. Their values are placeholders (names, ids, control-directory hashes, temp
paths, the home `/Users/user`); keys, status values, and path shapes are
the real ones. A row the
decoder once rejected as an "unknown row schema" came from a listing with an
extra key; the decoder now ignores extra keys (see `stock_inventory.rs`).

## `v0.56.0/` — captured

Captured on 2026-12-16 from the installed stock CLI
(`sbx version v0.56.0 2b95432640d336c41dba1c8fe465a6d10d05468d (build 48145090917.1)`,
macOS arm64). Unlike the files above, the `.stderr` captures come from
mutating commands, run against a throwaway sandbox: `sbx mount` of a target
nested under, and then over, an existing mount's target, and the `sbx umount`
of the refused spec. Each of those exited 1 with empty stdout.

| File | Command |
| --- | --- |
| `version.stdout` | `sbx version` |
| `mount-overlap-child.stderr` | `sbx mount` of a target below an existing mount's target |
| `mount-overlap-parent.stderr` | `sbx mount` of a target above an existing mount's target |
| `umount-not-bound.stderr` | `sbx umount` of the refused child spec |

Edits: host paths were replaced by placeholders. The refusal names the target
that is already mounted: `/Users/user` in `mount-overlap-child.stderr` (the new
mount was `/Users/user/proj`) and `/Users/user/proj` in
`mount-overlap-parent.stderr` (the new mount was `/Users/user`). `HOST` stands
for the host path in `umount-not-bound.stderr`. Wording is otherwise verbatim,
including each file's trailing newline.

No `ls --json`, `template ls` or help output was captured from 0.56: the
`V056` fixture in `src/tests/corpus.rs` reuses v0.47.0's listings and help
texts and only swaps in this version record.

The refusal is stock sbx's, before any effect, for a live mount only; the
adapter classifies it as `mount_overlap_refused`. The real 0.56 umount wording
is `error: umount: nothing to unmount: "HOST" is not bound at "TARGET" in the
sandbox`; the older guess in `unverified/umount-not-exposed.stderr` differs in
its `Error: ` prefix and in naming no target (`is not exposed`).

## `v0.46.0/` — derived

No 0.46 binary was available. `ls-json.stdout` is the row a human captured
from 0.46 for an earlier fixture (object envelope, upper-case UUID,
`workspace_missing`). `template-ls-json.stdout` is the earlier fixture's object
envelope. `version.stdout` follows the 0.46 format with a placeholder commit.
Help texts are reused from v0.47.0.

## `v0.47-dev/` — derived

Dev builds after v0.47.0, as reported by a human: `sbx ls --json` and
`sbx template ls --json` print bare arrays, some inventory rows carry
`detached`, `sbx version` prints `sbx version vX` (no colon, with a leading
blank line), and `sbx create` no longer accepts `-q/--quiet`.
`version.stdout` is the string a human copied from such a build;
`create-help.stdout` is v0.47.0's with the `--quiet` line removed; the listings
reshape real rows.

## `unverified/` — not captured

Needs a mutating command against a real VM; the v0.56.0 captures above were
made on a throwaway sandbox, these were not:

- `mount-already-mounted.stderr`: what a stock that refuses to re-mount an
  existing target would print. v0.47.0 documents mounts as idempotent; the
  adapter still handles this wording (`stale_shared_mount_error`).
- `umount-not-exposed.stderr`: `sbx umount --help` says unmounting a target
  that is neither mounted nor saved fails. The message is the format string
  found in the v0.47.0 binary
  (`strings $(readlink -f "$(command -v sbx)") | grep 'nothing to unmount'`):
  `nothing to unmount: %q is not exposed in the sandbox`. `HOST` stands for the
  quoted path, and the `Error: ` prefix is cobra's usual one; it has not been
  seen from a real run. The adapter relies only on the `nothing to unmount`
  phrase. (`umount-not-bound` was captured from v0.56.0 and lives there.)

The missing-VM wording for verbs other than `inspect` (exec, cp, mount, rm,
stop) is assumed to match `inspect-missing.stderr`; capturing it needs a
command addressed at a VM name.
