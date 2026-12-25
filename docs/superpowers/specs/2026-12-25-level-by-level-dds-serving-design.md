# Serving ortho textures part by part

Date: 2026-12-25. Base: `develop/0.5.2` (`eed3a956`). Linux only.

## Intent

Loading a flight with XEarthLayer running takes about five minutes longer than
it should. At LSZH, X-Plane opens about 2,900 ortho textures while it loads and
wants the sharpest level of 17 of them. XEarthLayer builds every one of them in
full: 256 downloads and an 11 MB file per texture, about 740,000 downloads in
all, while X-Plane sits on the loading screen.

XEarthLayer should fetch and build only what X-Plane reads. A cold load should
cost seconds of texture waiting, not minutes, and the background work
(prefetch, prewarm) should stop downloading whole tiles nobody has asked for.

## What was measured (2026-12-25)

X-Plane 12.4.4, Linux 7.3, cold load at LSZH, texture setting 4 (full), Bing,
caches off. Every read of a virtual DDS was logged by a throwaway spike.

1. **X-Plane maps each texture privately (`mmap`, `MAP_PRIVATE`).** XEarthLayer
   never sees "read the 128-byte header". It sees the kernel's page-fault
   reads, each up to 128 KiB placed around the page X-Plane touched.
2. **The first read of every open is `offset 0, size 131072`** (3,230 of 3,230
   opens). It holds the header and the first 130,944 bytes of level 0, which is
   the top 64 pixel rows of the 4096 px image. Today that read alone triggers a
   full build.
3. **Then X-Plane touches the start of the level it wants**, and the kernel
   reads from 64 KiB before that point. A touch at level 4 arrives as
   `offset 11075584, size 110592`: the last 65,664 bytes of level 3, then
   levels 4 to 12.
4. **What X-Plane wanted, per open** (3,230 opens, 2,892 distinct tiles):

   | Wanted | Opens | Share |
   |---|---|---|
   | Level 4 and below (256 px) | 2,892 | 89.5% |
   | Level 3 and below (512 px) | 243 | 7.5% |
   | Level 2 and below (1024 px) | 61 | 1.9% |
   | Level 1 and below (2048 px) | 17 | 0.5% |
   | Whole file | 17 | 0.5% |

   Every tile is opened first for level 4 only. The sharper opens are X-Plane
   coming back to the same tile later. Each open starts again at offset 0: the
   file opens with `FOPEN_DIRECT_IO` and without `FOPEN_KEEP_CACHE`, so the
   kernel keeps nothing between opens.
5. **Bing's zoom 12 is a different image set from zoom 13 and up.** For
   `23104_34576_ZL16` the zoom 12 chunk is snow-free summer imagery; zoom 13,
   14, 15 and 16 are one consistent (snowy) set. One tile was checked.
6. **The spike's result.** Answering read 2 from the tile's top chunk row and
   read 3 from lower-zoom imagery:

   | | Whole tiles (today) | Parts (spike) |
   |---|---|---|
   | Full tiles built during the load | 2,670 | 34 |
   | Downloads | about 810,000 | about 80,000 |
   | Wait per read, median | 2.2 s | 54 ms (head), 64 ms (small levels) |
   | First texture read to last level-0 read | 330 s | 89 s, mostly X-Plane's own work |
   | Failed builds, timeouts, placeholders | 0 | 0 |

## Goals

- **G1.** A cold load builds a whole tile only for an open that reads level 0
  beyond the first 128 KiB. At LSZH that is tens of tiles, not thousands.
- **G2.** Every byte served is real imagery of that ground. No zeros, no
  stand-ins, no upscaled filler, including in the bytes the kernel reads around
  what X-Plane touched.
- **G3.** Small levels never come from an image set that differs from the
  tile's own (fact 5).
- **G4.** Anything not recognised falls back to the whole-tile path that exists
  today, with today's bytes.
- **G5.** Prefetch and prewarm fetch what a tile's first open needs and nothing
  more.

## Non-goals

- macOS. It serves these files through the page cache and cannot see
  individual reads; it keeps the whole-tile behaviour.
- A configuration key to turn this off. G4 is the safety net.
- Changing the kernel's read-ahead size. fuse3 echoes the kernel's
  `max_readahead` back unchanged (`raw/session.rs`), so it would mean changing
  the fork. See "Later".
- A disk tier for built parts, or the GPU for building them.
- Changing how a whole tile is built, cached or validated.
- Rebalancing `cache.dds_disk_ratio`, although far fewer whole tiles will be
  written.

## Anti-goals

- A strip of wrong or blurry pixels on a sharp tile because the read-around
  bytes were answered with something cheap.
- Distant ground in a different season from near ground.
- A slower path to the sharpest level near the aircraft than today's on-demand
  build.
- Prefetch downloading whole tiles again by another route.

## Approaches

**A. Serve each part of the file from its own source (chosen).** A read is
mapped to the part of the file it touches, and each part is built from the
fewest chunks that give real pixels for it. Chosen because it is the only one
that follows what X-Plane reads at every level, and the spike showed it works.

**B. Two versions only: a 256 px preview and the whole tile.** Simpler, but
about a tenth of opens want 512 px or more and would each still cost 256
downloads, and fact 2 breaks it outright: the first read of every open reaches
into level 0.

**C. Serve a blurry whole file first and swap in the sharp one later
(dropped).** X-Plane does not re-read a level it has, so near tiles could stay
blurry, and every tile would still be built in full in the background.

Within A, three ways to answer the first 128 KiB read were considered:

- **Real pixels from the tile's top chunk row (chosen).** 16 downloads at the
  tile's own zoom. What AutoOrtho does. Costs about two thirds of all downloads
  in a load, and keeps G2.
- **A cheap stand-in upscaled from the small levels.** 4 downloads a tile, but
  the 17 sharp tiles would keep a blurry 64-row band, because the kernel does
  not re-read pages it already has in that open. Breaks G2.
- **Shrink the kernel's read-ahead.** Would cut the head to 8 chunks and remove
  the read-around before each level, at the price of thousands of 4 KiB
  requests per whole-file read and a change to the fuse3 fork. Not now.

## Design

### Parts of a tile's file

A tile's DDS is 128 bytes of header and 13 levels, largest first
(`dds::layout`). Three kinds of part can be built on their own:

| Part | Bytes | Built from |
|---|---|---|
| **Head** | `0 .. 131072`: the header and the top 64 pixel rows of level 0 | The 16 chunks of the tile's first chunk row, at the tile's own chunk zoom |
| **Levels(k)**, k = 1 to 4 | From the start of level k to the end of the file | `(16 >> k)` squared chunks at chunk zoom `tile zoom + 4 - k`: 64, 16, 4 or 1 |
| **Whole** | Everything | Today's pipeline, unchanged |

Two facts make the small parts cheap and exact:

- Level k of a tile is `4096 >> k` pixels square, which is the tile's ground at
  chunk zoom `tile zoom + 4 - k`. Encoding that image with a full chain gives
  the bytes of levels k to 12.
- A level stores its 4 x 4 blocks row by row and each block is encoded alone,
  so the encoding of the top 64 pixel rows is the start of level 0. The spike
  has a test for this.

The chunks of Levels(k) are chunks of the tile's ancestor k zooms up: tile
`(row >> k, col >> k, zoom - k)`, starting at chunk
`((row mod 2^k) * (16 >> k), (col mod 2^k) * (16 >> k))`. They are downloaded
and cached under the ancestor's coordinates, so the chunk disk tier and its
keys need no change. Head's chunks are the tile's own and are reused by a
later whole build.

### Which part answers a read

For a read of `start .. end` (clamped to the file):

1. If the whole tile is already at hand (this open holds it, or the memory tier
   or the DDS disk tier has it), take the whole-tile path. It is cached and it
   is the best data. As built, the tiers are asked once per open, and only when
   a part is about to answer: a header read (rule 2) gets the constant either
   way.
2. `end <= 128`: the header, a constant.
3. The read touches level 0. If `end <= 131072`, **Head**. Otherwise **Whole**.
4. Otherwise let `t` be the largest level the read touches (the level holding
   `start`) and `k` the largest of 1 to `min(t, 4)` whose source zoom the
   provider floor allows (below). If there is none, **Whole**; else
   **Levels(k)**.
5. A part that fails to build (a chunk failed, a wrong length, the deadline)
   falls back to **Whole** within the same deadline. The whole-tile path keeps
   its own rules for magenta chunks and the placeholder. As built, the part gets
   the first half of the read's generation timeout and the whole-tile fallback
   what is left. A reader of another open that joins that fallback through the
   request coalescer can therefore receive the placeholder at the leader's
   deadline, before its own.

Because the kernel reads from 64 KiB before the level X-Plane touched (fact 3),
rule 4 builds one level larger than X-Plane wanted. That is accepted: see
"Later".

The **provider floor** (G3) is the lowest chunk zoom whose imagery matches the
higher zooms: 13 for Bing (fact 5). A source zoom is allowed when it is at or
above the floor, or when the tile's own chunk zoom is below the floor (its
own imagery is then the other set already). So a ZL13 Bing tile has no
allowed small source and every open of it builds the whole tile; none was
seen at LSZH, where every tile was ZL16 or ZL17. Other providers have not been
checked and start at 13 too, marked unverified in the code.

**One round of requests per first open.** Every open reads Head and then a
level (fact 4). A request for Head therefore also starts the tile's first-open
Levels part, the one a level-4 touch maps to, and the read that follows joins
it instead of starting it. In the spike the two ran one after the other, about
55 ms and 65 ms, and X-Plane's loader threads waited on both.

A Levels build is remembered for the open that asked for it, so the several
kernel reads of one open build it once (a Head is not kept: one read covers it),
and concurrent builds of the same part of the
same tile are shared. Built parts are not kept beyond that: rebuilding a Head
or Levels(3) from chunks in the chunk disk tier costs a few milliseconds, and
keeping them for a whole load would cost about 0.9 GB.

### Where parts are built

A part source, one object behind a trait, is handed to the mount. The
filesystem asks it for a part and knows nothing about chunks or encoding.

Its implementation uses what the demand lane already has: the provider, the
chunk disk tier, the demand lane's HTTP permits and the request deadline (so
stalled chunks are hedged as a demand tile's are). It encodes on the CPU
(ISPC) on a blocking thread. While it builds, it holds a demand guard, so
prefetch pauses as it does for a whole demand tile.

Part encodes are bounded by permits of the part source's own (author's call),
not by the demand lane's CPU pool, which would mean handing the executor's
pools out. The permit count is added to
`LaneSizing::blocking_threads_required()`, so the blocking pool's cap covers
it and a burst of part encodes cannot queue whole-tile builds that already
hold a CPU permit. Start at 8 and check it against the part-build p95 in the
telemetry.

This is deliberately not a new job type on the executor (author's call). A
part is one download step and one encode with no cache writes of its own, and
threading a part through `JobRequest`, the daemon, the factory and the job
would touch far more than it gives.

### Prefetch and prewarm

Today the prefetch lane builds whole tiles and "this tile is done" means "its
DDS is in the DDS disk tier". Both change, and the planner, backpressure,
region states and prewarm progress stay as they are, because they deal in
tiles and outcomes:

- **The prefetch lane's job** for a tile becomes: download the chunks of the
  tile's first open into the chunk disk tier. That is Head's 16 chunks and the
  chunks of Levels(k) for the smallest k a first open reads (4 chunks at zoom
  13 for a ZL16 Bing tile). No encode, nothing in memory. For a tile whose
  first open builds the whole tile (no allowed small source), that is all 256
  of its chunks, still without an encode, so the build X-Plane then asks for
  needs no network.
- **"Done"**, wherever prefetch asks it (the coordinator's cache filters, region
  promotion, the prewarm filter, the prefetch lane's cache probe), becomes:
  the whole tile is cached, or those first-open chunks are all in the chunk
  disk tier.
- **The divergence observer** (`PrefetchStateObserver`) stops treating a
  whole-tile build as a miss, since sharp tiles are now always built on
  demand. A miss is a first-open part that had to go to the network in a
  region marked prefetched.

A prewarm at LSZH (8,077 tiles) becomes about 160,000 downloads and roughly
2.4 GB, instead of 88 GB.

After this nothing builds a whole tile on the prefetch lane. Its encoder, its
GPU channel and its CPU pool are left in place and unused in this work
(author's call): removing them is a larger change than everything else in
step 2, and it is better made once flights have confirmed the trade below.

Sharper levels are built when X-Plane asks. With the read-around (rule 4), an
open that wants 512 px costs 16 downloads, one that wants 1024 px costs 64,
and one that wants 2048 px or the sharpest level costs the whole tile's 256. This is the trade the owner chose: far less
downloading, and the ground near the aircraft sharpens when X-Plane asks, not
before.

### Telemetry

The spike's per-read log line goes. In its place, one summary line a minute
while there is activity (as the other samples do): reads by the part that
answered them, parts built by kind with their median and p95 time, the chunks
they were built from (chunk disk hits included), fallbacks to Whole by reason,
and opens whose first read at offset 0 was larger than 128 KiB. That last count
is the signal that a kernel is reading around more than expected and every open
is falling back.

## Order of work

1. **The demand path:** parts, the read rule, the part source, telemetry,
   tests, docs. This alone fixes the load. Until step 2 lands, run with
   `--no-prefetch`, or prefetch still builds whole tiles.
2. **Prefetch and prewarm** as above.

## Acceptance

- A cold LSZH load (caches off, prefetch off) builds fewer than 60 whole tiles
  before the aircraft is ready (2,670 today, 34 in the spike), with no
  placeholder and no part fallback in the log.
- The first 128 KiB of a tile served as Head decodes to the same pixels as the
  whole tile's (the spike measured a mean difference of 0.08 of 255 between
  the ISPC and GPU encodings).
- A read the rule does not recognise is byte for byte what `develop/0.5.2`
  serves.
- With prefetch on, a prewarm of LSZH writes no whole tile to the DDS disk
  tier.
- macOS behaviour is unchanged.

## Left to the builder

- Names and module placement. The spike's `tasks/low_res.rs` shows the
  arithmetic and is thrown away.
- How the filesystem learns the whole tile is cached (rule 1) without starting
  a build.
- Whether part bytes held by open handles count against the pinned-tile
  budget as whole tiles do.
- How "first-open chunks are all cached" is answered cheaply for thousands of
  tiles during region promotion.
- Whether the prefetch plan's per-tile time estimate needs retuning now that
  a tile is about a tenth of the work.
- Tests first, as the project requires. The project's documents to update:
  `CLAUDE.md`, `docs/dev/fuse-filesystem.md`, `docs/dev/dds-implementation.md`,
  `docs/dev/adaptive-prefetch-design.md`, `CHANGELOG.md`.

## Later

- **Strip parts for the read-around before each level.** An open that wants
  level k reads the last 64 KiB of level k-1, which rule 4 answers by building
  all of level k-1. Building only that strip would roughly halve the downloads
  of the upgrade opens, about a tenth of a load's total.
- **A smaller kernel read-ahead** through the fuse3 fork, measured first.
- **Checking the provider floor** for providers other than Bing, and for Bing
  elsewhere in the world.
