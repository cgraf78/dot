# Overlays

Overlay descriptors live under `${resolved_config_home}/dot/overlays.d/`.
Git-backed and filesystem-backed overlays contribute a `home/` tree over the
base client repository. Descriptor filenames use an optional numeric ordering
prefix, such as `10-private.conf`; the remaining name selects the default
checkout `${HOME}/.dotfiles-private`.

Git-backed descriptors require `url=` and may use `platforms=`, `hosts=`, and
`optional=true|false`. Filesystem-backed descriptors use `sync=none` plus one
normalized absolute `path=` (or `~/...`) and may also use the platform and host
filters. They do not accept a URL or optional flag. Filtering is exact and
case-sensitive for platforms, case-insensitive for normalized hostnames, and
exclusions win. A selected descriptor, or any `sync=none` descriptor, that
holds a key this Dot does not know is validated and then skipped instead of
activated (lifecycle state `selected-unsupported`), and `dot update` holds the
installed overlay set until a Dot that knows the key runs; see
[Held overlay sets](configuration.md#held-overlay-sets).

A Git-backed overlay publishes the files its index tracks under `home/`:
committed and staged files are linked, while untracked and ignored files in
the checkout (bytecode caches, editor swap files, scratch notes) never are, so
`git add` a new file before `dot update` to try it. A filesystem-backed overlay
has no index and publishes every file under `home/`. A link to a file the
overlay no longer provides is removed like any other stale link.

A selected Git-backed overlay that is installed here but unavailable is
different. That is one whose checkout is gone and cannot be cloned, whose
`home/` directory is missing or without any file while its index still tracks
linked ones, or that has a linked file Dot is not allowed to look at. `dot
update` then keeps its links, names it (`warning: <name> overlay ...; its links
are kept`, under `--cron` only once until it is back), and exits 1. The run is
degraded (`degraded update repos:<name>`): everything that can be read converges
as usual, but `Prune` and the config hooks are skipped, because both would act
on what the overlay only seems to lack. A run whose repository pull fails keeps
all links and converges nothing, as before; an overlay that is not
`optional=true` and cannot be cloned fails it, and so does a checkout with
another origin than its descriptor names. Where an unavailable overlay covered a
base path, the base version returns in the meantime.

When an overlay of the `base` profile is affected, its personal selectors cannot
be read either, so the whole [overlay set is
held](configuration.md#held-overlay-sets). A dependency file (`*.conf`) that
only the unavailable overlay provides cannot be read either: Shdeps names it,
updates the other tools, and leaves the `Tools` stage failed until it is back
(older Shdeps releases update no tool at all). To give the overlay up, deselect
it; one with a `profile-deactivate` hook has to be restored first, because that
hook runs then. Deleting its links works too, unless all of them covered base
paths. To drop the last file of an overlay by hand, use `git rm`, so that its
index agrees. An optional overlay that was never installed here stays a quiet
skip.

## Known limits of keeping links

Some losses still look like a deletion. The update then does not name the
overlay that lost something, links go, and config hooks and `Prune` may act on
what is left, so a tool declared only there can be uninstalled:

- A single file or subdirectory is missing from a checkout that otherwise can be
  read. Run `git restore home` in the checkout and update again.
- A filesystem-backed (`sync=none`) overlay has an empty `home/`, for example
  because the volume that belongs there is not mounted. Dot has no index that
  says what should be there. If `home/` itself is missing, the update stops and
  keeps the links.
- The unavailable overlay ships the descriptor of another overlay. The
  unavailable one is named and `Prune` is skipped, but the other counts as
  deselected until its descriptor is back.
- An overlay has no file below `home/` and only brings selectors: the overlays
  they chose lose their links.

The links return with the first update after the files are back, and that update
installs removed tools again.

An overlay that only covered paths which the base has deleted or another overlay
has taken over since loses nothing, but is no longer reported as unavailable.

## Link ownership and replacement

Dot records each directory it creates under `$HOME` to hold a link, beside its
private link manifest. Removing a stale link also removes those recorded
parents once they are empty; a directory that existed before Dot linked into
it is never removed, and one removed and recreated since is kept because Dot
compares the directory's identity, not just its name. The Overlays stage
reports removed links as a change (`N stale links removed`).

Active overlays are synchronized in descriptor order. Their `home/` entries
are inventoried before mutation, the complete prospective ownership manifest
is published first, and later overlays win same-relative-path collisions:
only the last overlay that ships a path links and records it, so a steady
state relinks nothing. Tracked base paths receive `skip-worktree` only while
an exact managed symlink is live. Stale links are removed only when their
literal target matches durable authority, and the base path is then restored.

Dependencies install after linking, so a tool can replace a path an overlay
owns (for example, by relinking its own binary over an overlay launcher). After
the `Tools` stage, `dot update` reads every recorded link back and, only when
one no longer matches, reruns the link phase under the same ownership and
conflict rules. A removed link, or one a tool retargeted where the link phase
may replace a symlink, is restored in the same run and reported under the
`Tools` row as `restored overlay link replaced during Tools: <path>`. Whatever
the link phase refuses to replace (content, or a foreign symlink on a tracked
or `sync=none` path) is kept, with the same warning the next update would
print. A repair that fails makes the update exit 1 and skips `Prune`, config
hooks, and the profile lifecycle commit.

Link replacement parks the exact authorized generation in a private sibling
transaction, publishes without following a late directory, revalidates the
physical parent identity, and either commits or restores the parked object.
An absent destination is always no-clobber. Recovery runs before both pre-pull
restoration and normal relinking, independent of the current descriptor set.

The generic engine does not write SSH configuration or interpret deploy-key
policy. A client that needs host aliases, keys, or other transport setup owns
that behavior in its extensions or environment before repository sync.

## Profile-aware lifecycle

When profiles are configured, profile membership is evaluated before descriptor
contents. Dot first enumerates safe descriptor filenames, maps them to logical
overlay names, and rejects ambiguous names. It opens and validates only
descriptors selected by the flattened profile; malformed unselected descriptor
contents and their transport companions are not consulted.

If no selector matches, Dot selects the client configuration's
`default_profile`; that setting defaults to `base` when omitted. A tracked root
selector with no user or host may provide a compatibility default, and any
more-specific selector overrides it. Changing either the fallback or the
winning selector takes effect on the next successful convergence: newly
selected overlays are activated, deselected managed links are removed, and
cached checkouts and installed packages remain available for a later upgrade.

The lifecycle uses three distinct sets:

- **selected** names come from the flattened profile;
- **eligible** records have valid selected descriptors and match the current
  platform and host, before source availability;
- **active** records have a validated synchronized Git checkout or a validated
  `sync=none` source.

Profile membership never strengthens `optional=true`. A missing key,
unreachable remote, failed optional clone, or failed optional pull remains an
advisory skip as long as the overlay has no links here, and a later update can
activate the same profile without changing configuration. Once it has links, a
failed pull is no longer silent, because the overlay would get no more updates:
the run names it and the cause, exits 1, and is recorded as `degraded update
repos:<name>`. Everything else still converges. Under `--cron` it is printed once
a day, when it has lasted for two hours, and not at all while the remote cannot be
reached, which usually ends by itself. Platform/host-ineligible records expose neither component files
nor transport companions.

Convergence is two-phase. Dot reloads root configuration after pulling the base
repository, expands `base`, and passes its eligible records to pre-sync
extensions with `DOT_PRE_SYNC_STAGE=prepare`. That stage may add or refresh
supplied transport state but must preserve unmentioned managed entries. After
active phase-one overlays contribute repository-only selectors, Dot resolves
the final profile, validates all selected descriptors, and passes the final
eligible set with `DOT_PRE_SYNC_STAGE=reconcile`. Only this validated final
stage may prune entries that are no longer eligible. Merge and component-doctor
extensions receive final active records only.

Each extension worker receives its exact eligible or active records through a
private, one-use, versioned context. The worker validates and consumes that
context before client code runs; it never rediscovers descriptors, selectors,
or membership from an old installed manifest.

Command side effects are explicit:

- `init` and `update` converge both phases and may clone or pull selected
  overlays;
- `status`, `diff`, `doctor`, and `test` inspect validated existing state only;
- `fetch` fetches the root and selected existing Git checkouts without cloning
  or updating a worktree;
- `push` performs no preparatory clone, pull, or fetch and pushes only the root
  plus selected existing Git checkouts.

For each cloned Git overlay, `dot doctor` reports the same repository state
it reports for the root client, from one `git --no-optional-locks status
--porcelain=v2 --branch --untracked-files=no` per repository (run
concurrently for overlays): unmerged paths fail when `dot update` would
refuse to pull over them (on a branch with an upstream, outside a merge or
rebase) and warn otherwise; tracked changes, a detached HEAD, a missing or
gone upstream (update skips pulling that overlay), and upstream distance
warn. A HEAD on no branch is classified as `dot update` classifies it: dot's
own interrupted rebase fails while the checkout has uncommitted changes and
warns otherwise, and a user's merge or rebase warns. A rebase that update
froze after it conflicted fails until it is rebased by hand (a warning for an
optional overlay, whose frozen pull only degrades the update). A clean overlay on
its current upstream reads as one `<name> (<path>, <branch>, current with
<upstream>)` row; any problem expands it to every row.

Changing profiles removes exact managed links during the next convergence.
Git-backed overlays may additionally provide an idempotent
`dot/profile-deactivate` hook for persistent generated state that cannot be
removed with the links themselves. Dot keeps a private lifecycle ledger so a
failed cleanup is diagnosed and retried; it validates the saved repository
identity before changing the installed link generation. Cached checkouts,
native packages, credentials, and unmanaged files are retained.

## Moving paths between repositories

Tracked paths may move from the base repository to an overlay, from an overlay
to the base, or between overlays. A successful `dot update` converges the live
path to its new owner, removes stale managed links, and retains old overlay
checkouts as caches. When the base starts tracking an exact installed overlay
link, Dot recognizes that link from its private ownership manifest and adopts
the path without creating a conflict-backup copy. Unrelated untracked files
remain user-owned and are backed up normally.

A file may also stay in both: the overlay's version is linked, and the base's
version is still updated underneath. If an update changes the base's version,
the link is away while the base is pulled, and set again right after it. If
the base puts a directory or a link of its own in that place, that stays.

For the strongest failure isolation across independently published
repositories, use a two-release handoff:

1. add the path to the destination while the source still provides it;
2. after that generation has converged on every intended client, remove it
   from the source.

Overlay precedence keeps one owner live during the overlap. A one-release
transfer converges when every required repository is available, but repository
pulls are independent synchronization units rather than one cross-repository
Git transaction. Do not retire the source until every intended client has
successfully converged the overlap release. In particular, an optional overlay
must not become the sole owner merely because its destination commit has been
published.

If synchronization, policy resolution, or later convergence fails, Dot first
restores the exact previous managed link when its source still exists. If an
independently updated source has already removed that path, Dot preserves a
currently available active-overlay fallback or a clean tracked base version
instead of publishing a dangling link. The update still reports failure, and
the next successful update retries the transfer.
