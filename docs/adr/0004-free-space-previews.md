# 0004. Keep desktop thumbnails separate when freeing OneDrive space

**Accepted · 2026-12-24**

## Context

Browsing a folder can download whole documents, photos and videos to
generate previews. Will freeing those files cause the next visit to
download them again?

We tested Nautilus 51.0.1 in list view on a local-backed FUSE mount with
a private desktop cache. Between passes we closed Files, unmounted, ran
`cache clear` against the test state, then remounted at the same path and
reopened Files. We measured bytes fetched from the local backend. Actual
Graph traffic and other thumbnailers may differ.

| Sample | First visit | Revisit with thumbnails | After changing modification time |
| --- | ---: | ---: | ---: |
| Two PDFs | 330,089 | 0 | 330,089 |
| JPEG | 3,632,159 | 0 | 3,632,159 |
| WebM | 604,210 | 0 | 604,210 |
| PNG | 1,148,303 | 262,144 | 1,148,303 |

All five thumbnails remained visible on the second visit. With thumbnails
disabled and the private thumbnail cache removed, the PNG still fetched
256 KiB. A `.bin` control also fetched 256 KiB on every pass; plain text
fetched nothing. Separately, querying `standard::content-type` with GIO
read 16 KiB from this PNG. The initial window was 256 KiB for these tests.
[ADR 0005](0005-adaptive-reads.md) records the follow-up measurements
and the new read policy.

## Decision

- **Free up space** should release eligible clean data in the selection
  regardless of file extension. Leave GNOME's thumbnails and the mount's
  directory metadata intact. Never promise that browsing will use no data.
- Recheck the active mount, open handles, pins and pending changes at
  execution time. Preserve edits, move data, local-only content and pins.
  Keep removing a pin an explicit action. The [status socket](0001-nautilus-status.md)
  stays read-only. [ADR 0006](0006-nautilus-actions.md) requires a fresh
  online version check before manual eviction.
- Treat small file-type probes as a read-performance issue. Measure a
  smaller first window for short reads at offset zero before changing
  sequential read behavior.

## Alternatives and consequences

Excluding all PDFs, images and videos could retain most of the selected
bytes even when GNOME already has a usable preview. Inspecting GNOME's
thumbnail cache would tie eviction to a particular desktop, preview size
and cache lifetime. A user who needs the original available offline can
pin it instead.

Revisit this decision if repeated browsing of unchanged files routinely
causes full downloads. Check other thumbnailers, larger videos, changed
paths and live OneDrive transfers. Compare request counts and latency for
file-type checks, random reads and sequential reads before tuning ranges.
