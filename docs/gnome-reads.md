# GNOME preview and indexing reads

For [#39](https://github.com/ocdi/onedrive-fuse/issues/39), we tested
Nautilus 51.0.1 and LocalSearch 3.11.2 on Linux at `40e6107`. This is a
short local experiment. It measures file data, excluding Graph metadata,
HTTP overhead, retries and network latency.

## What reached the mount

Every row started with an empty OneDrive content cache. FUSE bytes count
requested ranges clipped to EOF; unique bytes merge overlaps per file.
Backend bytes count successful `Local::read_range` calls, including read-ahead.
No full-download API calls occurred. Several ranges can cover an entire file.

| Scenario | FUSE reads | FUSE bytes | Unique bytes | Backend reads | Backend bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| Mount alone, 5 s | 0 | 0 | 0 | 0 | 0 |
| Files, first visit | 173 | 8,148,911 | 6,546,768 | 17 | 8,064,591 |
| Files, six thumbnails retained | 8 | 131,072 | 65,536 | 4 | 832,368 |
| Files, thumbnails disabled | 4 | 65,536 | 65,536 | 4 | 832,368 |
| LocalSearch, recursive home | 0 | 0 | 0 | 0 | 0 |
| LocalSearch, explicit mount root | 905 | 11,000,537 | 7,812,469 | 13 | 8,217,000 |

The home crawl reported two folders and zero files. Explicit indexing
reported all 11 files and found a unique phrase in both text files. Both
reported idle. Check the configured roots before assuming that a mount
under the home directory will be indexed.

| File | First visit, unique bytes | Explicit indexing, unique bytes |
| --- | ---: | ---: |
| JPEGs, PNGs and PDF | Entire files | Entire files except larger JPEG (1 MiB) |
| WebM | 525,108 | 1,114,112 |
| Text, 400 KiB and 3 MiB | 0 | 400 KiB and 1 MiB |
| Two binary files | 16 KiB each | 16 KiB each |
| ZIP | 0 | 0 |

With thumbnails disabled or retained, only the PNGs and binary files
were read. Each required 16 KiB at offset zero. The small PNG and binary
file triggered the [small-file shortcut](adr/0005-adaptive-reads.md).
The same PNG needed every byte when generating its thumbnail.

## Testing a smaller first read

In a temporary build, we applied the whole-file shortcut only when
`requested > HEADER` in `Window::plan`. Short initial requests still
fetched up to 16 KiB. FUSE demand was unchanged, six thumbnails were
created and both text files remained searchable.

| Scenario | Backend bytes, current → experiment | Backend reads |
| --- | ---: | ---: |
| Files, first visit | 8,064,591 → 7,671,375 | 17 → 20 |
| Files, thumbnails retained or disabled | 832,368 → 65,536 | 4 → 4 |
| Explicit indexing | 8,217,000 → 7,823,784 | 13 → 14 |

On a first visit, the PDF took three ranges instead of one and the
small PNG took two. All 384 KiB saved came from the small binary file.
Test keeping the PDF shortcut under realistic latency before adopting
an extension rule. The WebM also deserves a separate seek experiment:
Files requested 525,108 distinct bytes but the mount fetched 1,649,715.

Windows supports [service-provided placeholder thumbnails](https://learn.microsoft.com/en-us/windows/win32/cfapi/build-a-cloud-file-sync-engine#shell-integration).
For Linux, [Graph thumbnails](https://learn.microsoft.com/en-us/graph/api/driveitem-list-thumbnails?view=graph-rest-1.0)
could supply images without fetching originals. The warm run estimates
residual file reads if GNOME already has valid thumbnails. It excludes
the cost of obtaining the thumbnails and does not test cache integration.

## Can Files follow a thumbnail symlink into FUSE?

Yes, on Nautilus 51.0.1 with GLib 2.90.0. In a second experiment we
opened a subfolder in an already running Files process on a private Xvfb
display. The original images were green. We staged magenta 256×256 PNGs
with `Thumb::URI`, `Thumb::MTime` and `Thumb::Size` for the originals.
Each private `thumbnails/large/<MD5 of file URI>.png` entry was either
a regular PNG or a symlink to a PNG inside the test mount's `.thumbnails`
directory. Screenshots confirmed which images appeared. We recorded
backend reads separately for original and thumbnail paths.

| Eight originals | Cache at listing | Added delay per target read | Magenta displayed | Original bytes fetched |
| --- | --- | ---: | ---: | ---: |
| Six JPEGs, two PNGs | Empty | — | 0 | 11,575,359 |
| Same | Links, list view | 100 ms | 8 | 32,768 |
| Same | Links, icon view | 250 ms | 8 | 32,768 |
| Same | Links, previews disabled | 100 ms | 0 | 32,768 |
| Eight JPEGs | Links, list view | 500 ms | 8 | 0 |

Files read two 16 KiB PNG headers even with previews disabled, but opened
no thumbnail targets in that case. With previews enabled and 100 JPEGs,
it fetched **all 100 targets without scrolling** within five seconds.
Only 14 magenta thumbnails were visible. A cache lookup is a poor signal
of viewport visibility.

### Does Files need both `large` and `x-large`?

In a private Xvfb session we prepared three JPEGs with valid thumbnail
symlinks pointing to distinct PNG targets: `large` only (256 px),
`x-large` only (512 px), and both. `gio info -a 'thumbnail::*'` reported
both entries valid for the third JPEG and chose `x-large` for its generic
thumbnail path. Monitoring opens with inotify showed Files opened the
sole target for each of the first two images and only the `x-large`
target for the third. The experiment used the default view.

### Does Files thumbnail all 10,000 photos?

Two further runs used 10,000 numbered local JPEGs in a fresh Files window
on a 1280×900 Xvfb display, with a disposable home, private D-Bus, local
GIO backend and default view. No scrolling or selection changes. We counted
unique filenames opened with inotify (`IN_OPEN`) and newly written PNGs.

| Cache at launch | 1 s | 5 s | 10 s | 60 s |
| --- | ---: | ---: | ---: | ---: |
| Valid symlinks, distinct PNG targets opened | 641 | 641 | 641 | 641 |
| Empty, distinct JPEG originals opened | 0 | 502 | 641 | 641 |
| Empty, thumbnails generated | 0 | 491 | 641 | 641 |

Both runs stopped at 641 during the observation window. This is a
measurement for this view and Files version, not a fixed Nautilus limit.
The test used local files without network delays. A limit on cloud
previews bounds the client's work but leaves other files eligible for
native thumbnail generation, which may download original data.

### What do the temporary links cost?

Five runs in a disposable directory on local XFS, with precomputed names
and short runtime targets, took a median 46 ms to create 10,000 symlinks
and 47 ms to unlink them. The targets used no separate data blocks. At
512 bytes per inode, 10,000 links represent about 4.9 MiB of inode space
plus about 620 KiB of directory blocks. Actual additional disk allocation
depends on inode reuse. These timings exclude durable flushes.

Using the actual provider with a test-only 10,000-entry ceiling and
`opt-level=2` for the client and `md-5`, the median of five runs was:

| Eligible files | Offer links | Recheck existing links | Check ownership and remove | Approx. heap increase |
| ---: | ---: | ---: | ---: | ---: |
| 256 | 1.3 ms | 0.33 ms | 1.2 ms | 192 KiB |
| 1,024 | 5.6 ms | 1.35 ms | 5.5 ms | 802 KiB |
| 10,000 | 69 ms | 15 ms | 62 ms | 7.8 MiB |

This measured the earlier implementation at `b3999e3`,
before moving link creation to file lookups. We passed a prebuilt
synthetic listing to `Provider::offer` twice, then
unlinked owned entries and cleared the registry. Heap estimates use
`mallinfo2` allocated-byte differences with the provider already running.
No preview targets were opened. The first column of timings is synchronous
work before the directory reply. It excludes Graph requests, listing
construction, thumbnail image processing and desktop activity.

### Why can `ls -l` show a link without a target?

In a disposable cache directory, `ls` (uutils 0.12.0) reproduced the
`unknown io error` message with code 22. We delayed `readlink` entry
with `strace -e inject=readlink:delay_enter=500ms`, then renamed a regular
file over the link after `statx` reported `S_IFLNK`. `readlink` returned
`EINVAL` because the name now referred to a regular file. `ls -ltr
--color=always` printed the link mode without `-> target` and exited 1.
Repeating the listing succeeded. Atomic replacement keeps the name present
but cannot give two separate system calls a consistent snapshot.

### When must the entry exist?

We timestamped the first FUSE `readdir` reply containing the photos and
renamed eight staged links into the private cache at different offsets.
Targets had 100 ms of artificial latency. Each row was a separate cold
run with eight JPEGs. These timings illustrate the race; they are not a
deadline guaranteed by Files.

| Link publication after listing | Links used | Original bytes fetched |
| --- | ---: | ---: |
| 0.30–0.62 ms | 8 | 0 |
| 5.06–5.36 ms | 7 | 923,819 |
| 25, 100 or 250 ms | 0 | 7,388,822 |

Regular cache files showed the same race. In the JPEG-only folder,
publication at 10 ms already missed all eight. In the mixed folder,
publication at 100 ms worked for all eight and 250 ms missed all eight.
Those runs included two original PNG probes during enumeration. A
one-second arrival did not update the open view in either folder by
the three-second screenshot. Two test mounts failed to start during
parallel runs; we reran those cases separately from the original batch.

The relevant point is the **cache lookup**, which can precede the first
original read by tens or hundreds of milliseconds. In upstream 51.0.1:

- [List cells](https://gitlab.gnome.org/GNOME/nautilus/-/blob/51.0.1/src/nautilus-name-cell.c#L159)
  check preview preferences before setting the image source.
  [NautilusImage](https://gitlab.gnome.org/GNOME/nautilus/-/blob/51.0.1/src/nautilus-image.c#L655)
  queries type, time and thumbnail attributes together. Its callback
  checks memory and disk caches before scheduling generation.
- [GLib](https://gitlab.gnome.org/GNOME/glib/-/blob/2.90.0/gio/thumbnail-verify.c#L244)
  maps the cache file to validate PNG metadata. Following the link can
  therefore fetch data during validation, before display.
- [The generation queue](https://gitlab.gnome.org/GNOME/nautilus/-/blob/51.0.1/src/nautilus-thumbnails.c#L690)
  defers recently modified files for up to three seconds. It has no
  general grace period or final cache recheck before calling the generator.
  [Extension work](https://gitlab.gnome.org/GNOME/nautilus/-/blob/51.0.1/src/nautilus-directory-async.c#L3977)
  runs after higher-priority metadata work; an extension callback cannot
  reliably install a link before the first lookup.

This tested real files of known size on a disposable read-only mount.
A virtual implementation still needs to handle unknown encoded lengths,
mapping, missing previews, failure during reads, version changes and
unmounts. Avoid exposing a real cloud folder as a trusted cache target.
Any prototype should bound requests, keep synthetic paths out of sync
and directory listings, and preserve existing desktop cache entries.

### Prototype checks

The [opt-in implementation](nautilus.md#experimental-onedrive-thumbnails)
uses a separate private FUSE mount. A `stat` sees a zero-byte target
before first open; after open, `fstat` reports the encoded PNG length
for mapping. The first successful request replaces the symlink with a
regular PNG in the desktop cache.

`cargo test --locked --lib thumbnail -- --include-ignored` exercises
the two mounts with a synthetic drive and GLib's `gio info`. It checks
a PDF with an advertised preview, an extensionless file, a JPEG without
a preview, cache validity, fetch count and cleanup after unmount.
An additional FUSE test restores a directory listing without the preview
field. Before the fix, its first `readdir` left no link for `one.JPG`.
The test checks that `.JPG`, `.jpg` and `.JpEg` now get links before
refresh, while an explicit negative result and an unknown text file do
not. No original file reads are permitted by the synthetic drive.
Loopback HTTP tests exercise reuse and renewal of listing URLs, version
changes, credential separation and throttling. A separate listing test
checks pagination and fallback when expansion is rejected. These checks
do not measure live Microsoft responses or establish how other desktop
implementations handle the temporary links.

### Can counting subfolders displace previews?

Yes. The ignored `nautilus_folder_counts_leave_parent_thumbnails_available`
test needs Nautilus, `xvfb-run` and `dbus-run-session`. It opens a
synthetic folder of 900 JPEGs with a child containing another 1,800,
using a private desktop cache with a 1,000-link budget. Files requested
attributes for child files even though nobody opened that folder.
Moving link creation from `readdir` to individual file metadata lookups
alone left only 641 completed previews and no remaining parent links.

The provider now gives parent links priority over descendant scans during
the kernel attribute lifetime and for 30 seconds after the last preview
open in that parent. Opening a preview in a different folder moves that
priority. With this policy, all 900 parent files retained a cache entry
(641 PNGs and 259 pending links). A later metadata lookup can also
recreate a missing link without requiring a new directory listing.
In a separate run, sending End and Home to the private Xvfb session
increased the preview count to 900 with no original reads. These tests
do not measure live Graph latency or the time spent listing subfolders.

## Reproduction conditions

- Use a disposable home, private D-Bus session, isolated XDG directories,
  keyfile GSettings backend and GTK 4 Broadway display with a private
  Unix socket. Mount a separate synthetic directory read-only via
  `mount --read-only --local` at `Drive` in the disposable home. Put
  `--state` outside that home. Never use a real profile or desktop cache.
- The 18,943,695-byte fixture contained 360² and 1024² random RGB images
  in PNG and JPEG (quality 92), a Cairo PDF embedding the small PNG,
  a ten-second 720p VP9 WebM (FFmpeg `testsrc2`, 24 fps, 3 Mbit/s target),
  text and random `.bin` pairs at 400 KiB and 3 MiB, and a ZIP storing
  the large binary. Encoders and desktop thumbnailers can change results.
- In a disposable build record inode, offset and size in `Mount::read`,
  and backend offsets and lengths in `Local::read_range`. Check
  `Local::download` separately. Map inodes with `stat` after each run.
- For Files, empty the private LocalSearch recursive roots, use list
  view and open the folder for eight seconds with `local-only` or `never`
  thumbnails. For the repeat, remount at the same URI with fresh mount
  state and retain the private thumbnail cache.
- For indexing alone, set the private miner's `initial-sleep` to zero,
  leave recursive roots at `['$HOME']` or set only the absolute mount
  root. Start `localsearch-3`, check `localsearch status` after 13 seconds
  and verify content search. No long idle or combined workload was tested.
