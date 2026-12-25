# 0015. Check incoming folders with separate delta cursors and cache visited listings

**Accepted · 2026-12-25**

## Context

[Microsoft's sharing guide](https://learn.microsoft.com/en-us/onedrive/developer/rest-api/concepts/using-sharing-links?view=odsp-graph-online#using-delta-with-remote-items)
requires a separate delta token per remote folder. The Graph v1.0 HTTP
reference lists drive roots. In a read-only test, eight personal shortcuts
accepted `GET /drives/{drive}/items/{folder}/delta?token=latest` and
returned usable folder-scoped delta links. The entry returning
`400 invalidResourceId` for metadata, children and delta was the
[Personal Vault placeholder](https://github.com/ocdi/onedrive-fuse/issues/2).
It lacked a `specialFolder` marker. Requesting
`Prefer: Include-Feature=AddToOneDrive` on the personal root listing
excluded only the vault in a comparison with the default response.
All eight incoming destinations then completed a scoped round trip.
The preference is a compatibility measure; avoid guessing from names.

With a five-minute cutoff, Files waited 18 seconds to count eight cached
destinations after seven minutes of inactivity. All eight checks found
no changes. The cutoff made returning to a cached folder as dependent on
network latency as a first visit.

## Decision

- With background refresh enabled, verify the alias and obtain a baseline
  before listing. Share a cursor across aliases and descendants of the same
  destination key. Accept continuation tokens only at the expected Graph
  host, API version, owner drive and exact folder ID. Never ask for the
  owner's root feed.
- On access, check at most once per destination per TTL (capped at 15
  seconds) under normal conditions. An empty reply renews matching
  snapshots. Any change, lost cursor or paged reply requires new listings.
  For large batches take a fresh baseline and re-list visited directories
  on demand. This avoids crawling the whole tree. Re-list at least hourly
  on continued use to reconcile incomplete enumerations.
- Store cursor and generation separately from the drive cursor. In one
  transaction advance the generation on changes and discard the previous
  disk listings for that destination. Require generation, key, relative
  path and nested folder ID to match. Preserve existing directory streams
  through refresh. Discard affected snapshots after mutations and reject
  late publications after access failures or alias changes.
- Reuse a matching snapshot while its check is queued or running, including
  after a remount. Age determines when to check, without forcing a wait.
  Fall back to a foreground check for future timestamps or a full queue.
  Prune listings older than a day at shared mount startup. If scoped delta
  is unsupported, keep only in-memory listings and repeat the verified
  children request.
  Briefly remember invalid root listing errors to avoid serial retries.

## Consequences and checks

Cached names can remain visible until a check detects revocation, even
after a long idle period. The private profile contains owner metadata
for visited directories. File bytes, write
authorization, offline access and recovery rules remain as described in
[0011](0011-shared-reads.md) and [0013](0013-shared-writes.md).
The first listing can cost an additional request. A busy destination can
need more listings than an implementation that merges individual changes.

`tests/shared.rs` exercises blocked checks across remounts, serial counts
of eight idle shares, nested counts, changed folders, duplicate aliases,
retention, failed checks and writes.
The [live test](../development.md#live-graph-delta-test) checks token
round trips. Confirm change propagation and revocation with two accounts
and a disposable folder before treating those behaviors as verified live.
