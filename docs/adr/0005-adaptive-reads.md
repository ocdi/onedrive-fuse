# 0005. Size range requests for previews and sequential reads

**Accepted · 2026-12-24**

## Context

Each uncached Graph range involves fetching metadata, reading the bytes
and verifying the version at the path. A second range can be expensive
even if it contains very few bytes. Both a file-type check and the PDF
thumbnailer in [the preview experiment](0004-free-space-previews.md)
started by asking for 16 KiB. The PDF reader then sought to the trailer.

## Decision

- For a read starting at zero on a file smaller than 512 KiB, request
  the whole file as one verified range. Skip this shortcut if a positive
  cache limit cannot hold the file. A zero limit retains only the open
  window. Opening a file alone still downloads nothing.
- Otherwise, serve a short initial read with a 16 KiB header. If reading
  continues past it, extend coverage to 768 KiB, the same point reached
  by the normal first two windows of 256 KiB and 512 KiB.
- Start ordinary seeks on 256 KiB boundaries. Cover the requested bytes
  within a 4 MiB maximum. Double sequential windows and include a final
  tail of up to 256 KiB when the result fits that maximum.
- Clip every miss to the gap between existing ranges of that version.
  Never fetch a cached prefix again just to complete a file. Keep range
  data separate from writable staging files and explicit offline pins.

## Measurements

Before and after on a local-backed Linux FUSE mount, with a cold content
cache for each case. Sequential reads used 128 KiB requests.

| Workload | Previous | New |
| --- | ---: | ---: |
| 300 KiB document, read header then trailer | 2 transfers | 1 transfer |
| Same size, read only the last KiB | 44 KiB | 44 KiB |
| 1 MiB sequential | 3 transfers | 2 transfers |
| 4 MiB sequential | 5 transfers | 4 transfers |
| 32 MiB sequential | 12 transfers | 12 transfers |
| 32 MiB document, four bytes at each end | 512 KiB | 272 KiB |
| Nautilus 51, first visit to the ADR 0004 sample folder | 14 transfers | 12 transfers |
| Same folder with GNOME thumbnails retained and content cleared | 512 KiB | 32 KiB |

The repeat visit still took two transfers. These results measure request
counts and bytes, not elapsed time on OneDrive.

## Alternatives and consequences

Smaller windows everywhere would add round trips to ordinary reads.
Fetching every file in full after a fixed percentage would risk a large
download on a seek and could repeat earlier work. A size threshold limits
that cost, but a header-only probe of a 400 KiB file now fetches all
400 KiB. A reader needing just over 16 KiB of a larger file can trigger
a second request. Revisit the thresholds if real Graph workloads show
more small follow-up requests, higher first-read latency or excess traffic.
