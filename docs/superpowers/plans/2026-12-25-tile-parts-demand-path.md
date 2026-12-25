# Tile Parts, Demand Path Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A virtual ortho DDS is served in parts, so a read of the header, of the first 128 KiB or of the small levels no longer builds the whole tile.

**Architecture:** A pure rule maps each read to the part of the file it touches (`tile_parts`). A part source, handed to the mount through the demand client, downloads the few chunks a part needs and encodes them on the CPU, outside the executor. The filesystem asks the part source first and falls back to today's whole-tile request for anything else.

**Tech Stack:** Rust, tokio, fuse3, `futures` (`BoxFuture`, `Shared`), `image`, the project's `DdsEncoder` (ISPC).

**Spec:** `docs/superpowers/specs/2026-12-25-level-by-level-dds-serving-design.md`. This plan covers step 1 of its "Order of work" (the demand path). Step 2 (prefetch and prewarm) gets its own plan after this one has flown: it builds on the names defined here and ships separately.

## Global Constraints

- Linux only. On macOS every read keeps taking the whole-tile path.
- No configuration key, no new disk tier, no GPU for parts: parts are encoded with `DdsEncoder::new(DdsFormat::BC1)` (ISPC) through `encode_on_cpu`.
- Every byte served is real imagery of that ground: no zeros, stand-ins or upscaling (spec G2).
- `HEAD_WINDOW` is 131,072 bytes. The provider floor is chunk zoom 13 (spec fact 5).
- A read the rule does not recognise is byte for byte what `develop/0.5.2` serves (spec G4). The whole-tile pipeline, its caches and its validation are not changed.
- Part builds do not become executor jobs. Their encodes are bounded by 8 permits of their own, counted in `LaneSizing::blocking_threads_required()`.
- Tests first (project rule). Every size comes from `dds::layout`; never write the arithmetic out.
- Version control is jj, never git: `jj commit -m "..."` ends a task. Start with `jj new xkrssqxw` (this plan's change, on top of the design doc's). The spike (`urptwrss`) is a side change for reference only: copy nothing from it without its test.
- Line numbers in this plan are those of `xkrssqxw` (the code as on `develop/0.5.2`), not of the spike's working copy.
- Before the last commit: `make pre-commit` passes, and the project's documents describe the new state (project rule).

## Review Focus

Inputs the spec implies and a person will meet. Each has its test in the task named.

1. **A first read at offset 0 larger than 128 KiB** (a raised `read_ahead_kb`, or `cp`/`cat` of the file): served whole and correct, and counted. Task 5, `an_oversized_first_read_is_served_whole_and_counted`.
2. **A read inside the head window that does not start at 0** (the kernel splitting the window): the right bytes for its offset. Task 5, `a_read_inside_the_head_window_is_sliced_at_its_offset`.
3. **One chunk of a part fails or is not an image** (no coverage, a 404, an error page): no part, the whole-tile path answers. Task 2 `an_undecodable_chunk_gives_no_part`, Task 4 `a_failed_chunk_gives_no_part`, Task 5 `a_failed_part_falls_back_to_the_whole_tile`.
4. **A tile with no allowed small source** (ZL13 on Bing) or too low a zoom to have an ancestor: whole tile, never a panic or an image from the other set. Task 1 `plan_read` cases, Task 5 `a_zl13_tile_reads_its_small_levels_from_the_whole_tile`.
5. **A read that runs past the end of the file** (the kernel's tail read asks for 110,592 bytes with 109,368 left): a short read of exactly what is left. Task 5, `a_small_level_read_is_served_from_its_levels_part`.

---

## File Structure

| File | Responsibility |
|---|---|
| Create `xearthlayer/src/tile_parts/mod.rs` | What the parts of a tile's file are and which part answers a read. Pure. |
| Create `xearthlayer/src/tile_parts/build.rs` | Which chunks a part needs and how their bytes become the part's bytes. No I/O. |
| Create `xearthlayer/src/tile_parts/stats.rs` | Counters and the per-minute `Tile parts sample` log line. |
| Create `xearthlayer/src/tile_parts/source.rs` | `TilePartSource` and its implementation on the demand lane's provider and caches. |
| Modify `xearthlayer/src/lib.rs` | `pub mod tile_parts;` |
| Modify `xearthlayer/src/tasks/download_chunks.rs`, `tasks/mod.rs` | `download_one_chunk`, the existing per-chunk download exposed to the crate. |
| Modify `xearthlayer/src/executor/lane_sizing.rs` | Part encode permits in the blocking pool cap. |
| Modify `xearthlayer/src/fuse/fuse3/shared.rs` | A whole-tile request that ends at a given deadline. |
| Modify `xearthlayer/src/fuse/fuse3/ortho_union_fs.rs` | The read path: parts first, whole tile otherwise. |
| Modify `xearthlayer/src/jobs/factory.rs`, `executor/client.rs`, `runtime/orchestrator.rs`, `manager/mounts.rs` | Carry the part source from the demand factory to the mount. |
| Modify `CLAUDE.md`, `docs/dev/fuse-filesystem.md`, `docs/dev/dds-implementation.md`, `CHANGELOG.md` | The new state. |

---

### Task 1: The parts of a file and the read rule

**Files:**
- Create: `xearthlayer/src/tile_parts/mod.rs`
- Modify: `xearthlayer/src/lib.rs` (add `pub mod tile_parts;` after `pub mod tasks;`)

**Interfaces:**
- Consumes: `crate::dds::layout::{HEADER_LEN, chain_len, file_len, full_chain_levels}`, `crate::dds::DdsFormat`.
- Produces:

```rust
pub const HEAD_WINDOW: usize = 128 * 1024;
pub const TILE_FILE_LEN: usize;            // file_len(4096, 4096, 13, BC1) = 11_184_952
pub const SMALL_LEVEL_FLOOR: u8 = 13;      // doc comment: measured for Bing, unverified for other providers
pub const MAX_SOURCE_LEVEL: u8 = 4;        // one chunk

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TilePart { Head, Levels(u8) }     // Levels(k): k in 1..=4
impl TilePart {
    pub const fn range(self) -> std::ops::Range<usize>;   // Head: 0..HEAD_WINDOW, Levels(k): level_offset(k)..TILE_FILE_LEN
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadPlan { Header, Part(TilePart), Whole }

pub const fn level_offset(level: u32) -> usize;
/// `chunk_zoom` is the zoom in the file's name (16 for `..._ZL16.dds`).
pub fn plan_read(start: usize, end: usize, chunk_zoom: u8) -> ReadPlan;
/// The Levels part a first open reads: what a touch at level 4 maps to.
pub fn first_open_levels(chunk_zoom: u8) -> Option<TilePart>;
```

- [ ] **Step 1: Start the change and write the failing tests** in `tile_parts/mod.rs`

Run `jj new xkrssqxw` first. Tests:

```rust
#[test]
fn levels_start_where_the_layout_says() {
    assert_eq!(TILE_FILE_LEN, 11_184_952);
    assert_eq!(
        [0, 1, 2, 3, 4].map(level_offset),
        [128, 8_388_736, 10_485_888, 11_010_176, 11_141_248]
    );
    assert_eq!(TilePart::Head.range(), 0..131_072);
    assert_eq!(TilePart::Levels(3).range(), 11_010_176..11_184_952);
}

#[test]
fn the_reads_x_plane_makes_map_to_their_parts() {
    use ReadPlan::*;
    use TilePart::*;
    // Measured 2026-12-25, a ZL16 texture.
    assert_eq!(plan_read(0, 131_072, 16), Part(Head));
    assert_eq!(plan_read(11_075_584, 11_186_176, 16), Part(Levels(3))); // wants level 4
    assert_eq!(plan_read(10_944_512, 11_075_584, 16), Part(Levels(2))); // wants level 3
    assert_eq!(plan_read(10_420_224, 10_551_296, 16), Part(Levels(1))); // wants level 2
    assert_eq!(plan_read(8_323_072, 8_454_144, 16), Whole);             // wants level 1
    assert_eq!(plan_read(131_072, 262_144, 16), Whole);                 // whole file
}

#[test]
fn the_edges_of_the_rule() {
    use ReadPlan::*;
    use TilePart::*;
    assert_eq!(plan_read(0, 128, 16), Header);
    assert_eq!(plan_read(4_096, 131_072, 16), Part(Head));
    assert_eq!(plan_read(0, 131_073, 16), Whole);
    assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 16), Part(Levels(3))); // zoom 12 is below the floor
    assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 17), Part(Levels(4)));
    assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 13), Whole);           // no allowed small source
    assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 12), Part(Levels(4))); // already the other image set
    assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 3), Whole);            // no ancestor 4 zooms up
    assert_eq!(plan_read(TILE_FILE_LEN, TILE_FILE_LEN + 10, 16), Whole);   // nothing to read: the old path answers
    assert_eq!(plan_read(500, 400, 16), Whole);
}

#[test]
fn a_first_open_reads_the_part_a_level_four_touch_maps_to() {
    assert_eq!(first_open_levels(16), Some(TilePart::Levels(3)));
    assert_eq!(first_open_levels(17), Some(TilePart::Levels(3))); // the touch starts inside level 3
    assert_eq!(first_open_levels(13), None);
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test -p xearthlayer --lib tile_parts::`
Expected: does not compile, `plan_read` and the rest undefined.

- [ ] **Step 3: Implement the interface above**

The rule, in order (spec "Which part answers a read"; rule 1, the cached whole tile, belongs to Task 5):
1. `end` is clamped to `TILE_FILE_LEN`; `start >= end` is `Whole`.
2. `end <= HEADER_LEN` is `Header`.
3. A read touching level 0 (`start < level_offset(1)`) is `Part(Head)` when `end <= HEAD_WINDOW`, else `Whole`.
4. Otherwise `t` is the level holding `start`, and the answer is `Part(Levels(k))` for the largest `k` in `1..=min(t, MAX_SOURCE_LEVEL)` with `k <= chunk_zoom - 4` (the ancestor exists) whose source zoom `chunk_zoom - k` is allowed: at or above `SMALL_LEVEL_FLOOR`, or `chunk_zoom` itself below the floor. No such `k` is `Whole`.

`first_open_levels(z)` is `plan_read(level_offset(4) - 65_664, TILE_FILE_LEN, z)` reduced to its part (65,664 is the read-around the kernel adds before a level-4 touch, spec fact 3).

- [ ] **Step 4: Run them to see them pass**

Run: `cargo test -p xearthlayer --lib tile_parts::`
Expected: 4 passed.

- [ ] **Step 5: Commit**

`jj commit -m "feat(tile-parts): the parts of a tile's file and the read rule"`

---

### Task 2: A part's chunks and its bytes

**Files:**
- Create: `xearthlayer/src/tile_parts/build.rs` (declare `mod build;` in `tile_parts/mod.rs`)

**Interfaces:**
- Consumes: `TilePart`, `HEAD_WINDOW`, `TILE_FILE_LEN`, `level_offset` (Task 1); `crate::coord::{TileCoord, CHUNKS_PER_TILE_SIDE}`; `crate::tasks::chunk_image::decode`; `crate::dds::{DdsEncoder, DdsHeader, DdsFormat}`.
- Produces:

```rust
/// One chunk a part is built from: the tile that owns it and its place in that tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PartChunk { pub tile: TileCoord, pub chunk_row: u8, pub chunk_col: u8 }

/// The chunks of `part`, row by row. Head: the 16 chunks of `tile`'s first
/// chunk row. Levels(k): the block of `(16 >> k)` squared chunks of the
/// ancestor `k` zooms up that covers `tile`. Empty when there is no ancestor.
pub(crate) fn part_chunks(tile: TileCoord, part: TilePart) -> Vec<PartChunk>;

/// The bytes of `part.range()` from the chunks of `part_chunks`, in its order.
/// `None` for a wrong chunk count, a chunk that does not decode, or a result
/// of the wrong length. Blocking CPU work.
pub(crate) fn encode_part(encoder: &DdsEncoder, part: TilePart, chunks: &[Bytes]) -> Option<Bytes>;
```

- [ ] **Step 1: Write the failing tests**

```rust
const TILE: TileCoord = TileCoord { row: 1444, col: 2161, zoom: 12 };

#[test]
fn a_levels_part_is_the_tiles_ground_in_its_ancestor() {
    for k in 1..=4u8 {
        let chunks = part_chunks(TILE, TilePart::Levels(k));
        let side = 16u32 >> k;
        assert_eq!(chunks.len() as u32, side * side);
        let first = chunks[0];
        assert_eq!(first.tile.zoom, 12 - k);
        // Global chunk coordinates: the tile's own, k zooms up.
        assert_eq!(first.tile.row * 16 + u32::from(first.chunk_row), (TILE.row * 16) >> k);
        assert_eq!(first.tile.col * 16 + u32::from(first.chunk_col), (TILE.col * 16) >> k);
        let last = chunks[chunks.len() - 1];
        assert_eq!(u32::from(last.chunk_row - first.chunk_row), side - 1);
        assert_eq!(u32::from(last.chunk_col - first.chunk_col), side - 1);
    }
    assert!(part_chunks(TileCoord { row: 1, col: 1, zoom: 2 }, TilePart::Levels(3)).is_empty());
}

#[test]
fn the_head_is_the_tiles_first_chunk_row() {
    let chunks = part_chunks(TILE, TilePart::Head);
    assert_eq!(chunks.len(), 16);
    assert!(chunks.iter().all(|c| c.tile == TILE && c.chunk_row == 0));
    assert_eq!(chunks.iter().map(|c| c.chunk_col).collect::<Vec<_>>(), (0..16).collect::<Vec<u8>>());
}

#[test]
fn a_levels_part_is_the_small_images_whole_chain() {
    let encoder = DdsEncoder::new(DdsFormat::BC1);
    let chunk = crate::tasks::chunk_image::test_chunks::jpeg();
    let part = encode_part(&encoder, TilePart::Levels(4), &[chunk.clone()]).unwrap();
    assert_eq!(part.len(), 43_704);
    let whole = encoder.encode_on_cpu(crate::tasks::chunk_image::decode(&chunk).unwrap()).unwrap();
    assert_eq!(part[..], whole[128..]);
}

#[test]
fn the_head_is_the_tiles_header_and_the_top_of_level_zero() {
    let encoder = DdsEncoder::new(DdsFormat::BC1);
    let chunks = vec![crate::tasks::chunk_image::test_chunks::jpeg(); 16];
    let head = encode_part(&encoder, TilePart::Head, &chunks).unwrap();
    assert_eq!(head.len(), HEAD_WINDOW);
    assert_eq!(head[..128], DdsHeader::new(4096, 4096, 13, DdsFormat::BC1).to_bytes()[..]);
    // The same 16 chunks as a whole 4096 x 256 strip: its level 0 starts the same way.
    let mut strip = image::RgbaImage::new(4096, 256);
    for (i, bytes) in (0i64..).zip(&chunks) {
        let chunk = crate::tasks::chunk_image::decode(bytes).unwrap();
        image::imageops::replace(&mut strip, &chunk, i * 256, 0);
    }
    let whole = encoder.encode_on_cpu(strip).unwrap();
    assert_eq!(head[128..], whole[128..HEAD_WINDOW]);
}

#[test]
fn an_undecodable_chunk_gives_no_part() {
    let encoder = DdsEncoder::new(DdsFormat::BC1);
    let bad = crate::tasks::chunk_image::test_chunks::error_page();
    assert!(encode_part(&encoder, TilePart::Levels(4), &[bad]).is_none());
    let one = crate::tasks::chunk_image::test_chunks::jpeg();
    assert!(encode_part(&encoder, TilePart::Levels(3), &[one]).is_none(), "4 chunks wanted");
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test -p xearthlayer --lib tile_parts::build`
Expected: does not compile.

- [ ] **Step 3: Implement `part_chunks` and `encode_part`**

Levels(k): the ancestor is `(row >> k, col >> k, zoom - k)`, the block starts at chunk `((row & (2^k - 1)) * (16 >> k), (col & (2^k - 1)) * (16 >> k))`. The chunks are pasted into one `(16 >> k) * 256` pixel square image and encoded with `encode_on_cpu`; the part is the file without its 128-byte header.

Head: the top 64 pixel rows of the 16 chunks, side by side, as one 4096 x 64 image. The part is the tile's header (`DdsHeader::new(4096, 4096, 13, BC1)`) followed by bytes `128..HEAD_WINDOW` of that image's encoded file. This holds because a level stores its 4 x 4 blocks row by row and BC1 encodes each block alone.

- [ ] **Step 4: Run them to see them pass**

Run: `cargo test -p xearthlayer --lib tile_parts::build`
Expected: 5 passed.

- [ ] **Step 5: Commit**

`jj commit -m "feat(tile-parts): a part's chunks and its bytes"`

---

### Task 3: Part statistics

**Files:**
- Create: `xearthlayer/src/tile_parts/stats.rs` (declare `pub mod stats;` in `tile_parts/mod.rs`)

**Interfaces:**
- Consumes: `TilePart`; `crate::metrics::latency::{LatencyWindow, LatencySummary}`.
- Produces:

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadAnswer { Header, Head, Levels, Whole }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback { Build, Deadline }

#[derive(Default)]
pub struct PartStats { /* private */ }
impl PartStats {
    pub fn read(&self, answer: ReadAnswer);
    pub fn built(&self, part: TilePart, elapsed: std::time::Duration, downloads: u32);
    pub fn fallback(&self, reason: Fallback);
    pub fn oversized_first_read(&self);
    /// Closes the window. `None` when nothing happened in it.
    pub fn take_sample(&self) -> Option<PartSample>;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartSample {
    pub reads_header: u64, pub reads_head: u64, pub reads_levels: u64, pub reads_whole: u64,
    pub head: Option<LatencySummary>, pub levels: Option<LatencySummary>,
    pub downloads: u64, pub fallback_build: u64, pub fallback_deadline: u64,
    pub oversized_first_reads: u64,
}
/// Logs `Tile parts sample` at INFO every 60 s, with every field of
/// `PartSample` (latencies as `head_p50_ms`, `head_p95_ms`, `levels_p50_ms`,
/// `levels_p95_ms`, builds as `built_head`, `built_levels`), skipping idle
/// windows. Ends when `stats` is dropped or `shutdown` fires.
pub fn start_sample_log(stats: std::sync::Weak<PartStats>, shutdown: CancellationToken);
```

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn an_idle_window_has_no_sample() {
    assert_eq!(PartStats::default().take_sample(), None);
}

#[test]
fn a_sample_counts_its_window_and_starts_a_new_one() {
    let stats = PartStats::default();
    stats.read(ReadAnswer::Head);
    stats.read(ReadAnswer::Levels);
    stats.read(ReadAnswer::Levels);
    stats.read(ReadAnswer::Whole);
    stats.built(TilePart::Head, Duration::from_millis(54), 16);
    stats.built(TilePart::Levels(3), Duration::from_millis(64), 4);
    stats.fallback(Fallback::Build);
    stats.oversized_first_read();
    let s = stats.take_sample().unwrap();
    assert_eq!((s.reads_header, s.reads_head, s.reads_levels, s.reads_whole), (0, 1, 2, 1));
    assert_eq!(s.head.unwrap().median_us, 54_000);
    assert_eq!(s.levels.unwrap().count, 1);
    assert_eq!((s.downloads, s.fallback_build, s.fallback_deadline, s.oversized_first_reads), (20, 1, 0, 1));
    assert_eq!(stats.take_sample(), None);
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test -p xearthlayer --lib tile_parts::stats`
Expected: does not compile.

- [ ] **Step 3: Implement `PartStats`, `PartSample` and `start_sample_log`**

Follow `dds/gpu_stats.rs` (`take_sample`, `log_sample`, `start_sample_log`): counters and the two `LatencyWindow`s behind one `std::sync::Mutex`, milliseconds to two decimals in the log line.

- [ ] **Step 4: Run them to see them pass**

Run: `cargo test -p xearthlayer --lib tile_parts::stats`
Expected: 2 passed.

- [ ] **Step 5: Commit**

`jj commit -m "feat(tile-parts): part statistics and their sample line"`

---

### Task 4: The part source

**Files:**
- Create: `xearthlayer/src/tile_parts/source.rs` (declare `mod source;` and `pub use source::{ChunkPartSource, TilePartSource, PART_ENCODE_PERMITS};` in `tile_parts/mod.rs`)
- Modify: `xearthlayer/src/tasks/download_chunks.rs` (next to `download_chunk_with_cache`), `xearthlayer/src/tasks/mod.rs`
- Modify: `xearthlayer/src/executor/lane_sizing.rs:99-105` and its test at `:150`

**Interfaces:**
- Consumes: `part_chunks`, `encode_part`, `PartChunk` (Task 2); `PartStats` (Task 3); `crate::executor::{ChunkProvider, DiskCache, MemoryCache, DdsDiskCache, DownloadConfig, DemandTracker}`; `crate::metrics::MetricsClient`.
- Produces:

```rust
// tasks/download_chunks.rs, re-exported as `pub(crate) use download_chunks::download_one_chunk;`
/// One chunk of `tile`: the chunk disk tier first, then the provider under
/// one of `config`'s HTTP permits, hedged against `deadline` as a demand
/// tile's chunks are. `None` when every attempt failed.
pub(crate) async fn download_one_chunk<P: ChunkProvider, D: DiskCache>(
    tile: TileCoord, chunk_row: u8, chunk_col: u8,
    provider: Arc<P>, disk_cache: Arc<D>, config: &DownloadConfig,
    deadline: Option<tokio::time::Instant>, metrics: Option<MetricsClient>,
) -> Option<Bytes>;

// tile_parts/source.rs
pub const PART_ENCODE_PERMITS: usize = 8;

pub trait TilePartSource: Send + Sync + 'static {
    /// Whether the whole tile is in the memory tier or the DDS disk tier.
    fn whole_cached(&self, tile: TileCoord) -> BoxFuture<'_, bool>;
    /// `part` of `tile`, exactly `part.range().len()` bytes, or `None`:
    /// a chunk failed, the encode failed, or `deadline` passed. The caller
    /// then asks for the whole tile.
    fn part(&self, tile: TileCoord, part: TilePart, deadline: tokio::time::Instant)
        -> BoxFuture<'static, Option<Bytes>>;
    fn stats(&self) -> &Arc<PartStats>;
}

pub struct ChunkPartSource<P, M, DD, D> { /* private */ }
impl<P: ChunkProvider, M: MemoryCache, DD: DdsDiskCache, D: DiskCache> ChunkPartSource<P, M, DD, D> {
    pub fn new(provider: Arc<P>, memory: Arc<M>, dds_disk: Arc<DD>, chunk_disk: Arc<D>,
               config: DownloadConfig, demand: DemandTracker, metrics: Option<MetricsClient>) -> Self;
}
impl<...> TilePartSource for ChunkPartSource<P, M, DD, D> { ... }
```

- [ ] **Step 1: Write the failing tests** in `tile_parts/source.rs`

Test doubles, local to the test module: a `ChunkProvider` that answers `test_chunks::jpeg()`, records every `(row, col, zoom)` it is asked for, can be told to fail one call and to sleep before answering; a `DiskCache` that always misses; a `MemoryCache` and a `DdsDiskCache` each with a settable "has it" flag. `TILE` is `TileCoord { row: 1444, col: 2161, zoom: 12 }`. `source()` builds a `ChunkPartSource` over them with `DownloadConfig::default()` and a fresh `DemandTracker`, and returns the doubles' handles. `far_deadline()` is `tokio::time::Instant::now() + Duration::from_secs(30)`. The provider is asked with global chunk coordinates and the chunk zoom, as `download_chunk_with_cache` computes them.

```rust
#[tokio::test]
async fn a_levels_part_downloads_its_chunks_and_has_its_length() {
    let t = source();
    let part = t.source.part(TILE, TilePart::Levels(3), far_deadline()).await.unwrap();
    assert_eq!(part.len(), 174_776);
    let asked = t.provider.asked();
    assert_eq!(asked.len(), 4);
    assert!(asked.iter().all(|&(_, _, zoom)| zoom == 13));
}

#[tokio::test]
async fn a_head_part_downloads_the_tiles_first_chunk_row() {
    let t = source();
    let part = t.source.part(TILE, TilePart::Head, far_deadline()).await.unwrap();
    assert_eq!(part.len(), 131_072);
    let asked = t.provider.asked();
    assert_eq!(asked.len(), 16);
    assert!(asked.iter().all(|&(row, _, zoom)| row == 1444 * 16 && zoom == 16));
}

#[tokio::test]
async fn a_failed_chunk_gives_no_part() {
    let t = source();
    t.provider.fail_every_call();
    assert!(t.source.part(TILE, TilePart::Levels(3), far_deadline()).await.is_none());
}

#[tokio::test]
async fn concurrent_requests_for_one_part_build_it_once() {
    let t = source();
    t.provider.sleep_for(Duration::from_millis(20));
    let (a, b) = tokio::join!(
        t.source.part(TILE, TilePart::Levels(3), far_deadline()),
        t.source.part(TILE, TilePart::Levels(3), far_deadline()),
    );
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(t.provider.asked().len(), 4);
}

#[tokio::test(start_paused = true)]
async fn a_part_past_its_deadline_is_none() {
    let t = source();
    t.provider.sleep_for(Duration::from_secs(5));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    assert!(t.source.part(TILE, TilePart::Levels(3), deadline).await.is_none());
}

#[tokio::test]
async fn demand_is_in_flight_while_a_part_builds() {
    let t = source();
    t.provider.sleep_for(Duration::from_millis(50));
    let building = tokio::spawn(t.source.part(TILE, TilePart::Head, far_deadline()));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(t.demand.in_flight(), 1);
    building.await.unwrap().unwrap();
    assert_eq!(t.demand.in_flight(), 0);
}

#[tokio::test]
async fn the_whole_tile_counts_as_cached_in_either_tier() {
    let t = source();
    assert!(!t.source.whole_cached(TILE).await);
    t.memory.set_has(true);
    assert!(t.source.whole_cached(TILE).await);
    t.memory.set_has(false);
    t.dds_disk.set_has(true);
    assert!(t.source.whole_cached(TILE).await);
}

#[tokio::test]
async fn a_built_part_is_counted_with_its_downloads() {
    let t = source();
    t.source.part(TILE, TilePart::Head, far_deadline()).await.unwrap();
    let sample = t.source.stats().take_sample().unwrap();
    assert_eq!(sample.downloads, 16);
    assert_eq!(sample.head.unwrap().count, 1);
}
```

And in `executor/lane_sizing.rs`, change the existing expectation at `:150` to
`40 + 64 + 14 + 23 + BLOCKING_POOL_HEADROOM + crate::tile_parts::PART_ENCODE_PERMITS`.

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test -p xearthlayer --lib tile_parts::source lane_sizing`
Expected: does not compile.

- [ ] **Step 3: Implement `download_one_chunk`**

A wrapper over the private `download_chunk_with_cache` with an `AttemptPolicy` built from `config` and `deadline`, holding one HTTP permit for the call, as `download_all_chunks` does per chunk.

- [ ] **Step 4: Implement `ChunkPartSource`**

`part()`:
- shares one build among concurrent callers of the same `(tile, part)`: a `DashMap<(TileCoord, TilePart), Shared<BoxFuture<'static, Option<Bytes>>>>` whose entry is removed when the build ends. Nothing is kept after that (spec: built parts are not cached);
- holds a `DemandGuard` (`demand.begin()`) for the whole build;
- downloads every chunk of `part_chunks` at once with `download_one_chunk`, passing `deadline` and the metrics client; any `None` gives `None`; an empty chunk list gives `None`;
- encodes with `encode_part` on `tokio::task::spawn_blocking` under one of `PART_ENCODE_PERMITS` permits of a semaphore of its own;
- is cut at `deadline` with `tokio::time::timeout_at`;
- calls `stats.built(part, elapsed, downloads)` for a part that was built.

`whole_cached()` is `memory.get(..).is_some() || dds_disk.contains(..)`.

Add `+ crate::tile_parts::PART_ENCODE_PERMITS` to `LaneSizing::blocking_threads_required()`.

- [ ] **Step 5: Run them to see them pass**

Run: `cargo test -p xearthlayer --lib tile_parts:: lane_sizing tasks::download_chunks`
Expected: all pass, including the existing download tests.

- [ ] **Step 6: Commit**

`jj commit -m "feat(tile-parts): the part source on the demand lane's provider and caches"`

---

### Task 5: The filesystem serves parts

**Files:**
- Modify: `xearthlayer/src/fuse/fuse3/shared.rs:355-470` (`request_dds_impl`, `do_request`)
- Modify: `xearthlayer/src/fuse/fuse3/ortho_union_fs.rs` (`DdsHandle` at `:75`, the struct and both constructors, `resolve_tile` at `:442`, `read` at `:870`, `open` at `:1193`, tests after `virtual_dds_fixture` at `:1758`)

**Interfaces:**
- Consumes: `plan_read`, `first_open_levels`, `ReadPlan`, `TilePart`, `HEAD_WINDOW`, `TILE_FILE_LEN` (Task 1); `TilePartSource`, `PartStats`, `ReadAnswer`, `Fallback` (Tasks 3, 4).
- Produces:

```rust
// shared.rs, trait DdsRequestor
/// As `request_dds_impl`, but the wait and the job end at `deadline`.
async fn request_dds_until(&self, coords: &DdsFilename, deadline: tokio::time::Instant) -> Bytes;
// request_dds_impl(coords) = request_dds_until(coords, now + generation_timeout())

// ortho_union_fs.rs
impl Fuse3OrthoUnionFS {
    /// Serve the header, the head window and the small levels from `source`.
    /// Kept only on Linux: it needs every read to reach the handler.
    pub fn with_part_source(self, source: Option<Arc<dyn TilePartSource>>) -> Self;
}
```

- [ ] **Step 1: Write the failing tests** in `ortho_union_fs.rs`

A `FakePartSource`: records every `(TileCoord, TilePart)` it is asked for; answers a part with `part.range().map(|i| (i % 251) as u8)` (the whole tile from `CountingDdsClient` has byte `i` equal to `i as u8`, so a byte says which path served it); `whole_cached` is a settable flag; `fail()` makes `part` answer `None`; `short()` makes it answer one byte too few. `parts_fixture()` is `virtual_dds_fixture()` with `.with_part_source(Some(fake))` and returns the fake too. `read_at(fs, ino, fh, offset, size)` wraps `fs.read(test_request(), ino, fh, offset, size)` and returns the bytes. `virtual_inode_at_zoom(fs, zoom)` is `virtual_inode` with that zoom in the name. `deadline_recording_fixture()` is `virtual_dds_fixture()` over a `DdsClient` that records the deadline `request_dds` receives, and `dds_filename()` is the `DdsFilename` of `virtual_inode`. All four are new. Every test but the last is `#[cfg(target_os = "linux")]`.

```rust
#[tokio::test]
async fn a_header_read_needs_neither_a_part_nor_the_tile() {
    let (fs, requests, fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    let data = read_at(&fs, ino, fh, 0, 128).await;
    assert_eq!(data[..], crate::dds::DdsHeader::new(4096, 4096, 13, crate::dds::DdsFormat::BC1).to_bytes()[..]);
    assert_eq!(requests.load(SeqCst), 0);
    assert!(fake.asked().is_empty());
}

#[tokio::test]
async fn the_first_128_kib_is_served_from_the_head_part() {
    let (fs, requests, fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    let data = read_at(&fs, ino, fh, 0, 131_072).await;
    assert_eq!(data.len(), 131_072);
    assert_eq!(data[1000], (1000 % 251) as u8);
    assert_eq!(requests.load(SeqCst), 0);
    assert!(fake.asked().iter().any(|&(_, part)| part == TilePart::Head));
}

#[tokio::test]
async fn a_read_inside_the_head_window_is_sliced_at_its_offset() {
    let (fs, _requests, _fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    let data = read_at(&fs, ino, fh, 65_536, 65_536).await;
    assert_eq!(data.len(), 65_536);
    assert_eq!(data[0], (65_536 % 251) as u8);
}

#[tokio::test]
async fn a_small_level_read_is_served_from_its_levels_part() {
    let (fs, requests, fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    // The kernel asks for 110,592 bytes; 109,368 are left.
    let data = read_at(&fs, ino, fh, 11_075_584, 110_592).await;
    assert_eq!(data.len(), 109_368);
    assert_eq!(data[0], (11_075_584 % 251) as u8);
    assert_eq!(requests.load(SeqCst), 0);
    assert_eq!(fake.count(TilePart::Levels(3)), 1);
}

#[tokio::test]
async fn a_head_read_starts_the_first_open_levels_and_the_open_builds_them_once() {
    let (fs, _requests, fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    read_at(&fs, ino, fh, 0, 131_072).await;
    fake.wait_for(TilePart::Levels(3)).await; // asked for with no level read yet
    read_at(&fs, ino, fh, 11_075_584, 110_592).await;
    read_at(&fs, ino, fh, 11_116_544, 69_632).await;
    assert_eq!(fake.count(TilePart::Levels(3)), 1);
}

#[tokio::test]
async fn a_read_of_level_zero_past_the_head_takes_the_whole_tile() {
    let (fs, requests, _fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    let data = read_at(&fs, ino, fh, 131_072, 131_072).await;
    assert_eq!(data[5], (131_077u32) as u8);
    assert_eq!(requests.load(SeqCst), 1);
}

#[tokio::test]
async fn a_cached_whole_tile_is_preferred_to_parts() {
    let (fs, requests, fake, _t) = parts_fixture();
    fake.set_whole_cached(true);
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    let data = read_at(&fs, ino, fh, 0, 131_072).await;
    assert_eq!(data[1000], 1000u32 as u8);
    assert_eq!(requests.load(SeqCst), 1);
    assert!(fake.asked().is_empty());
}

#[tokio::test]
async fn a_failed_part_falls_back_to_the_whole_tile() {
    for break_it in [FakePartSource::fail, FakePartSource::short] {
        let (fs, requests, fake, _t) = parts_fixture();
        break_it(&fake);
        let ino = virtual_inode(&fs);
        let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
        let data = read_at(&fs, ino, fh, 11_075_584, 110_592).await;
        assert_eq!(data.len(), 109_368);
        assert_eq!(data[0], 11_075_584u32 as u8);
        assert_eq!(requests.load(SeqCst), 1);
        assert_eq!(fake.stats().take_sample().unwrap().fallback_build, 1);
    }
}

#[tokio::test]
async fn a_read_without_a_handle_is_still_served_from_parts() {
    let (fs, requests, fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let data = read_at(&fs, ino, 0, 11_075_584, 110_592).await; // fh 0: no memo
    assert_eq!(data[0], (11_075_584 % 251) as u8);
    assert_eq!(requests.load(SeqCst), 0);
    assert_eq!(fake.count(TilePart::Levels(3)), 1);
}

#[tokio::test]
async fn a_zl13_tile_reads_its_small_levels_from_the_whole_tile() {
    let (fs, requests, fake, _t) = parts_fixture();
    let ino = virtual_inode_at_zoom(&fs, 13);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    read_at(&fs, ino, fh, 11_075_584, 110_592).await;
    assert_eq!(requests.load(SeqCst), 1);
    assert_eq!(fake.count(TilePart::Levels(1)), 0);
}

#[tokio::test]
async fn an_oversized_first_read_is_served_whole_and_counted() {
    let (fs, requests, fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    let data = read_at(&fs, ino, fh, 0, 1_048_576).await;
    assert_eq!(data.len(), 1_048_576);
    assert_eq!(data[1000], 1000u32 as u8);
    assert_eq!(requests.load(SeqCst), 1);
    assert_eq!(fake.stats().take_sample().unwrap().oversized_first_reads, 1);
}

#[tokio::test]
async fn reads_are_counted_by_what_answered_them() {
    let (fs, _requests, fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    read_at(&fs, ino, fh, 0, 131_072).await;
    read_at(&fs, ino, fh, 11_075_584, 110_592).await;
    let s = fake.stats().take_sample().unwrap();
    assert_eq!((s.reads_head, s.reads_levels, s.reads_whole), (1, 1, 0));
}

#[tokio::test]
async fn a_whole_tile_request_ends_at_the_deadline_it_is_given() {
    // A DdsClient that records the deadline `request_dds` receives.
    let (fs, deadlines, _t) = deadline_recording_fixture();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    fs.request_dds_until(&dds_filename(), deadline).await;
    assert_eq!(deadlines.lock().unwrap()[..], [deadline]);
}

// Not gated: this one runs on macOS too.
#[tokio::test]
async fn parts_are_served_only_on_linux() {
    let (fs, requests, _fake, _t) = parts_fixture();
    let ino = virtual_inode(&fs);
    let fh = fs.open(test_request(), ino, 0).await.unwrap().fh;
    read_at(&fs, ino, fh, 0, 131_072).await;
    assert_eq!(requests.load(SeqCst), if cfg!(target_os = "linux") { 0 } else { 1 });
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test -p xearthlayer --lib fuse::fuse3::ortho_union_fs`
Expected: does not compile, `with_part_source` and `request_dds_until` undefined.

- [ ] **Step 3: Implement `request_dds_until` in `shared.rs`**

`do_request` takes the deadline instead of a timeout and no longer computes one; the coalesced wait ends at the same deadline. `request_dds_impl` keeps its signature and calls `request_dds_until` with `now + generation_timeout()`.

- [ ] **Step 4: Implement the read path in `ortho_union_fs.rs`**

`DdsHandle` gains `levels: tokio::sync::Mutex<Option<(u8, Bytes)>>` (the Levels part built for this open: its first level and its bytes) and `read_before: AtomicBool`.

In `read`, for a virtual ortho DDS, before the existing whole-tile branch:

1. One deadline for the read: `now + generation_timeout`. Parts get the first half of it (`PART_DEADLINE_SHARE`: `now + generation_timeout / 2`); the whole-tile fallback gets what is left, through `request_dds_until`.
2. No part source, or `virtual_dds_config.size() != TILE_FILE_LEN`, or the handle already holds the whole tile: the existing branch.
3. `plan_read(start, end, coords.zoom)`:
   - `Header`: the header bytes, sliced. Count `ReadAnswer::Header`.
   - `Whole`: the existing branch. Count `ReadAnswer::Whole`. If this is the handle's first read and `start == 0`, also `oversized_first_read()`.
   - `Part(part)`: if `source.whole_cached(tile)`, the existing branch. Otherwise:
     - `Head`: `source.part(tile, Head, part_deadline)`. With a handle, and when `first_open_levels(coords.zoom)` is some part, also `tokio::spawn` a task that locks the handle's `levels` and builds that part into it when it is empty.
     - `Levels(k)`: with a handle, lock `levels`; a held part whose first level is `<= k` answers; otherwise build `Levels(k)` and hold it. Without a handle, build it.
     - A part of exactly `part.range().len()` bytes answers the read as `bytes.slice(start - range.start .. end - range.start)`, where `range` is the held part's own. Count `ReadAnswer::Head` or `ReadAnswer::Levels`.
     - Anything else (`None`, a wrong length): count `Fallback::Deadline` when `part_deadline` has passed, else `Fallback::Build`, then the existing branch.
4. The existing branch resolves the tile with the read's deadline (a `resolve_tile_until(coords, deadline)` beside `resolve_tile`) and is otherwise unchanged.

`with_part_source` stores `source.filter(|_| cfg!(target_os = "linux"))`. Part bytes held by a handle are not counted against the pinned-tile budget: a handle holds at most 2.8 MB of them, and the budget's ceiling is sized for 11 MB tiles.

- [ ] **Step 5: Run them to see them pass**

Run: `cargo test -p xearthlayer --lib fuse::`
Expected: all pass, the 160 existing tests included.

- [ ] **Step 6: Commit**

`jj commit -m "feat(fuse): serve the header, the head window and the small levels from parts"`

---

### Task 6: The part source reaches the mount

**Files:**
- Modify: `xearthlayer/src/jobs/factory.rs` (trait `DdsJobFactory` at `:49`, the impl at `:201`)
- Modify: `xearthlayer/src/executor/client.rs` (`pinned_budget` in trait `DdsClient` at `:188`, `ChannelDdsClient` at `:216-245`, its impl at `:348`)
- Modify: `xearthlayer/src/runtime/orchestrator.rs:224-335` (tests: `MockJobFactory` at `:521`, `build_test_runtime` at `:640`)
- Modify: `xearthlayer/src/manager/mounts.rs:646-653`

**Interfaces:**
- Consumes: `ChunkPartSource::new`, `TilePartSource`, `start_sample_log` (Tasks 3, 4); `Fuse3OrthoUnionFS::with_part_source` (Task 5).
- Produces:

```rust
// jobs/factory.rs, trait DdsJobFactory, default `None`
fn part_source(&self, demand: DemandTracker, metrics: Option<MetricsClient>)
    -> Option<Arc<dyn TilePartSource>>;

// executor/client.rs, trait DdsClient, default `None`
fn part_source(&self) -> Option<Arc<dyn TilePartSource>>;
impl ChannelDdsClient { pub fn with_part_source(self, source: Option<Arc<dyn TilePartSource>>) -> Self; }
```

- [ ] **Step 1: Write the failing tests**

In `jobs/factory.rs` tests:

```rust
#[test]
fn a_factory_that_does_not_say_has_no_part_source() {
    assert!(MockDdsJobFactory::new().part_source(DemandTracker::new(), None).is_none());
}
```

In `runtime/orchestrator.rs` tests, with `MockJobFactory::part_source` returning a stub `TilePartSource`:

```rust
#[tokio::test]
async fn the_demand_client_carries_the_factorys_part_source() {
    let runtime = build_test_runtime();
    assert!(runtime.dds_client().part_source().is_some());
}
```

That `DefaultDdsJobFactory` builds a real one is checked through the mount in step 5: the factory has no test that constructs it, and one is not worth six mocks.

In `executor/client.rs` tests, beside `pinning_is_visible_through_the_clients_budget`:

```rust
#[test]
fn the_client_carries_the_part_source_to_the_mount() {
    let (tx, _rx) = mpsc::channel::<JobRequest>(10);
    assert!(ChannelDdsClient::new(tx.clone()).part_source().is_none());
    let source: Arc<dyn TilePartSource> = /* a stub implementing the trait */;
    let client = ChannelDdsClient::new(tx).with_part_source(Some(Arc::clone(&source)));
    assert!(Arc::ptr_eq(&client.part_source().unwrap(), &source));
}
```

- [ ] **Step 2: Run them to see them fail**

Run: `cargo test -p xearthlayer --lib jobs::factory` (then `executor::client`, `runtime::orchestrator`)
Expected: does not compile.

- [ ] **Step 3: Implement the plumbing**

- `DefaultDdsJobFactory::part_source` builds a `ChunkPartSource` from its own provider, memory cache, DDS disk cache, chunk disk cache and `download_config`.
- `XEarthLayerRuntime::with_metrics_client` asks the demand factory for it before the factory moves into its daemon, passing a clone of its `DemandTracker` and its metrics client, attaches it with `.with_part_source(...)` where it attaches the pinned budget (`:298`), and starts `start_sample_log(Arc::downgrade(source.stats()), shutdown_token.clone())` once the shutdown token exists (`:308`).
- `MountManager` reads `dds_client.part_source()` where it reads `pinned_budget()` and passes it to `.with_part_source(...)`.

- [ ] **Step 4: Run them to see them pass**

Run: `cargo test -p xearthlayer --lib jobs:: executor:: runtime:: manager::`
Expected: all pass.

- [ ] **Step 5: Check it through a real mount**

Run: `cargo build --release -p xearthlayer-cli`, then with no other xearthlayer running:
`target/release/xearthlayer run --no-cache` in one terminal, and in another

```bash
f="$(xearthlayer config get xplane.scenery_dir)/zzXEL_ortho/textures/23104_34576_GO216.dds"
python3 - "$f" <<'EOF'
import mmap, os, sys
fd = os.open(sys.argv[1], os.O_RDONLY)
m = mmap.mmap(fd, 0, flags=mmap.MAP_PRIVATE, prot=mmap.PROT_READ)
assert m[0:4] == b"DDS "
tail = m[11141248:11184952]
print("ok", len(tail))
EOF
```

Expected: `ok 43704` in well under a second. Stop xearthlayer with Ctrl+C and check the log (`~/.local/state/xearthlayer/xearthlayer.log`) has no `ERROR`, and `fuse_generations=0` on its last `Prefetch sample` line: the whole tile was never built.

- [ ] **Step 6: Commit**

`jj commit -m "feat(tile-parts): hand the part source from the demand factory to the mount"`

---

### Task 7: Documents and the flight check

**Files:**
- Modify: `CLAUDE.md`, `docs/dev/fuse-filesystem.md`, `docs/dev/dds-implementation.md`, `CHANGELOG.md`

- [ ] **Step 1: Update the documents**

- `CLAUDE.md`: under "FUSE Layer", that on Linux a virtual ortho DDS is served in parts (`tile_parts`): the header, the head window (`HEAD_WINDOW`, from the tile's first chunk row) and Levels(k) (from the ancestor's chunks, never below `SMALL_LEVEL_FLOOR`), with the whole tile for everything else; that X-Plane maps the file and what the kernel therefore reads; that parts are built outside the executor under `PART_ENCODE_PERMITS` and a demand guard; that prefetch still builds whole tiles until the prefetch plan lands. Add the four `tile_parts` files to "Key Files". Under "Concurrency Limiting", the part encode permits in the blocking pool figure.
- `docs/dev/fuse-filesystem.md`: a section "Serving a tile in parts" with the measured read pattern (spec facts 1 to 4), the rule, the fallback and the `Tile parts sample` fields.
- `docs/dev/dds-implementation.md`: the two layout facts parts rest on (a level is the tile's ground at a lower zoom; a level's leading block rows are the encoding of its top pixel rows).
- `CHANGELOG.md`, under `[Unreleased]`, `### Changed`, a new `#### Scenery loading` entry in the file's user-facing style: what changed, the measured LSZH figures from the spec (2,670 whole tiles and 330 s before; 34 and 89 s in the spike), that it is Linux only, and that prefetch is unchanged for now.

- [ ] **Step 2: Run the project gate**

Run: `make pre-commit`
Expected: formatting, clippy with no warnings and the full suite pass.

- [ ] **Step 3: The flight check** (needs the owner and X-Plane)

`target/release/xearthlayer run --no-cache`, then a cold load at LSZH. When the aircraft is ready, in the log:
- the last `Prefetch sample` line has `fuse_generations` under 60 (2,670 on `develop/0.5.2`, 34 in the spike);
- the `Tile parts sample` lines show `fallback_build=0`, `fallback_deadline=0`, `oversized_first_reads=0`;
- no `ERROR` and no placeholder line.

Record the figures in the CHANGELOG entry in place of the spike's.

- [ ] **Step 4: Commit**

`jj commit -m "docs: tile parts on the demand path"`
