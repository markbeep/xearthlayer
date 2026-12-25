//! Where a tile's parts come from: a part's chunks are downloaded over the
//! demand lane's provider, chunk disk tier and HTTP permits, and encoded on
//! the CPU.
//!
//! A part is small work with no cache writes of its own, so it is not an
//! executor job. It counts as demand while it builds, so prefetch waits for
//! it as it does for a whole tile. Built parts are not kept.

use std::sync::Arc;

use bytes::Bytes;
use dashmap::DashMap;
use futures::future::{try_join_all, BoxFuture, Shared};
use futures::FutureExt;
use tokio::sync::Semaphore;
use tokio::task::JoinError;
use tokio::time::{timeout_at, Instant};
use tracing::debug;

use super::build::{encode_part, part_chunks};
use super::stats::PartStats;
use super::TilePart;
use crate::coord::TileCoord;
use crate::dds::{DdsEncoder, DdsFormat};
use crate::executor::{
    ChunkProvider, DdsDiskCache, DemandTracker, DiskCache, DownloadConfig, MemoryCache,
};
use crate::metrics::MetricsClient;
use crate::tasks::download_one_chunk;

/// Part encodes that may run at once. They have permits of their own, so a
/// part never waits behind whole-tile builds; the blocking pool's cap counts
/// them (`LaneSizing::blocking_threads_required`).
pub const PART_ENCODE_PERMITS: usize = 8;

/// Builds the parts of tiles for the filesystem.
pub trait TilePartSource: Send + Sync + 'static {
    /// Whether the whole tile is in the memory tier or the DDS disk tier.
    fn whole_cached(&self, tile: TileCoord) -> BoxFuture<'_, bool>;

    /// `part` of `tile`, exactly `part.range().len()` bytes, or `None`:
    /// a chunk failed, the encode failed, or `deadline` passed. The caller
    /// then asks for the whole tile.
    ///
    /// Concurrent calls for one part share a build, which is cut at its first
    /// caller's deadline: a caller that joined it can get `None` before its
    /// own `deadline`.
    ///
    /// Must be called inside a Tokio runtime: the build starts with the call
    /// and runs on when the returned future is dropped.
    fn part(
        &self,
        tile: TileCoord,
        part: TilePart,
        deadline: Instant,
    ) -> BoxFuture<'static, Option<Bytes>>;

    /// The figures of the parts built and the reads they answered.
    fn stats(&self) -> &Arc<PartStats>;
}

/// The [`TilePartSource`] on the demand lane's provider and caches.
pub struct ChunkPartSource<P, M, DD, D> {
    memory: Arc<M>,
    dds_disk: Arc<DD>,
    builder: Arc<PartBuilder<P, D>>,
}

impl<P, M, DD, D> ChunkPartSource<P, M, DD, D>
where
    P: ChunkProvider,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
{
    /// A source that downloads under `config`'s HTTP permits and reports its
    /// builds to `demand`.
    pub fn new(
        provider: Arc<P>,
        memory: Arc<M>,
        dds_disk: Arc<DD>,
        chunk_disk: Arc<D>,
        config: DownloadConfig,
        demand: DemandTracker,
        metrics: Option<MetricsClient>,
    ) -> Self {
        Self {
            memory,
            dds_disk,
            builder: Arc::new(PartBuilder {
                provider,
                chunk_disk,
                config,
                demand,
                metrics,
                encoder: Arc::new(DdsEncoder::new(DdsFormat::BC1)),
                encode_permits: Arc::new(Semaphore::new(PART_ENCODE_PERMITS)),
                stats: Arc::new(PartStats::default()),
                in_flight: DashMap::new(),
            }),
        }
    }
}

impl<P, M, DD, D> TilePartSource for ChunkPartSource<P, M, DD, D>
where
    P: ChunkProvider,
    M: MemoryCache,
    DD: DdsDiskCache,
    D: DiskCache,
{
    fn whole_cached(&self, tile: TileCoord) -> BoxFuture<'_, bool> {
        async move {
            let TileCoord { row, col, zoom } = tile;
            self.memory.get(row, col, zoom).await.is_some()
                || self.dds_disk.contains(row, col, zoom).await
        }
        .boxed()
    }

    fn part(
        &self,
        tile: TileCoord,
        part: TilePart,
        deadline: Instant,
    ) -> BoxFuture<'static, Option<Bytes>> {
        let build = self
            .builder
            .in_flight
            .entry((tile, part))
            .or_insert_with(|| PartBuilder::spawn(&self.builder, tile, part, deadline))
            .clone();
        // A build joined here may end later than this caller can wait.
        async move { timeout_at(deadline, build).await.ok().flatten() }.boxed()
    }

    fn stats(&self) -> &Arc<PartStats> {
        &self.builder.stats
    }
}

/// A build in flight, as each of its callers waits for it.
type SharedBuild = Shared<BoxFuture<'static, Option<Bytes>>>;

/// What a part build needs, shared with the tasks that run them.
struct PartBuilder<P, D> {
    provider: Arc<P>,
    chunk_disk: Arc<D>,
    config: DownloadConfig,
    demand: DemandTracker,
    metrics: Option<MetricsClient>,
    encoder: Arc<DdsEncoder>,
    encode_permits: Arc<Semaphore>,
    stats: Arc<PartStats>,
    in_flight: DashMap<(TileCoord, TilePart), SharedBuild>,
}

impl<P: ChunkProvider, D: DiskCache> PartBuilder<P, D> {
    /// Builds `part` in a task of its own, cut at `deadline`: the build ends
    /// and its entry goes even when every caller has stopped waiting. A
    /// build that panics gives `None`.
    fn spawn(
        builder: &Arc<Self>,
        tile: TileCoord,
        part: TilePart,
        deadline: Instant,
    ) -> SharedBuild {
        let builder = Arc::clone(builder);
        let log_failure =
            move |reason: &&'static str| debug!(?tile, ?part, reason, "Tile part not built");
        tokio::spawn(async move {
            // Made in here, not captured: a runtime shutting down drops the
            // task inside `spawn`, while the caller holds the entry's lock.
            let _entry = EntryGuard {
                builder: &builder,
                key: (tile, part),
            };
            let _demand = builder.demand.begin();
            timeout_at(deadline, builder.build(tile, part, deadline))
                .await
                .unwrap_or(Err("deadline"))
                // Logged in here: the callers may have stopped waiting.
                .inspect_err(log_failure)
                .ok()
        })
        .map(move |built| {
            built
                .map_err(|e| join_failure(&e))
                .inspect_err(log_failure)
                .ok()
                .flatten()
        })
        .boxed()
        .shared()
    }

    /// The part's bytes, or why there are none, for the log.
    async fn build(
        &self,
        tile: TileCoord,
        part: TilePart,
        deadline: Instant,
    ) -> Result<Bytes, &'static str> {
        let start = Instant::now();
        let chunks = part_chunks(tile, part);
        if chunks.is_empty() {
            return Err("no ancestor tile");
        }
        let downloads = chunks.len() as u32;
        let chunks = try_join_all(chunks.into_iter().map(|chunk| {
            download_one_chunk(
                chunk.tile,
                chunk.chunk_row,
                chunk.chunk_col,
                Arc::clone(&self.provider),
                Arc::clone(&self.chunk_disk),
                &self.config,
                Some(deadline),
                self.metrics.clone(),
            )
            .map(|bytes| bytes.ok_or("a chunk failed"))
        }))
        .await?;

        let permit = Arc::clone(&self.encode_permits)
            .acquire_owned()
            .await
            .map_err(|_| "encode permits closed")?;
        let encoder = Arc::clone(&self.encoder);
        let bytes = tokio::task::spawn_blocking(move || {
            // Held by the encode itself, which a passed deadline does not stop.
            let _permit = permit;
            encode_part(&encoder, part, &chunks)
        })
        .await
        .map_err(|e| join_failure(&e))?
        .ok_or("encode rejected (undecodable chunk or wrong length)")?;
        self.stats.built(part, start.elapsed(), downloads);
        Ok(bytes)
    }
}

/// Why a task gave no result: it panicked, or the runtime is shutting down.
fn join_failure(error: &JoinError) -> &'static str {
    if error.is_panic() {
        "panic"
    } else {
        "cancelled"
    }
}

/// Takes a build out of the map when it ends, panics included.
struct EntryGuard<'a, P, D> {
    builder: &'a PartBuilder<P, D>,
    key: (TileCoord, TilePart),
}

impl<P, D> Drop for EntryGuard<'_, P, D> {
    fn drop(&mut self) {
        self.builder.in_flight.remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::ChunkDownloadError;
    use crate::tasks::chunk_image::test_chunks;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    const TILE: TileCoord = TileCoord {
        row: 1444,
        col: 2161,
        zoom: 12,
    };

    /// Answers every request with a usable chunk, unless told otherwise.
    #[derive(Default)]
    struct FakeProvider {
        asked: Mutex<Vec<(u32, u32, u8)>>,
        fails: AtomicBool,
        panics: AtomicBool,
        sleep_ms: AtomicU64,
    }

    impl FakeProvider {
        fn asked(&self) -> Vec<(u32, u32, u8)> {
            self.asked.lock().unwrap().clone()
        }
        fn fail_every_call(&self) {
            self.fails.store(true, Ordering::SeqCst);
        }
        fn panic_on_every_call(&self, panics: bool) {
            self.panics.store(panics, Ordering::SeqCst);
        }
        fn sleep_for(&self, time: Duration) {
            self.sleep_ms
                .store(time.as_millis() as u64, Ordering::SeqCst);
        }
    }

    impl ChunkProvider for FakeProvider {
        async fn download_chunk(
            &self,
            row: u32,
            col: u32,
            zoom: u8,
        ) -> Result<Bytes, ChunkDownloadError> {
            self.asked.lock().unwrap().push((row, col, zoom));
            assert!(!self.panics.load(Ordering::SeqCst), "told to panic");
            let sleep = self.sleep_ms.load(Ordering::SeqCst);
            if sleep > 0 {
                tokio::time::sleep(Duration::from_millis(sleep)).await;
            }
            if self.fails.load(Ordering::SeqCst) {
                return Err(ChunkDownloadError::permanent("told to fail"));
            }
            Ok(test_chunks::jpeg())
        }

        fn name(&self) -> &str {
            "fake"
        }
    }

    struct EmptyChunkDisk;

    impl DiskCache for EmptyChunkDisk {
        async fn get(&self, _: u32, _: u32, _: u8, _: u8, _: u8) -> Option<Bytes> {
            None
        }
        async fn put(
            &self,
            _: u32,
            _: u32,
            _: u8,
            _: u8,
            _: u8,
            _: Bytes,
        ) -> Result<(), std::io::Error> {
            Ok(())
        }
        async fn discard(&self, _: u32, _: u32, _: u8, _: u8, _: u8) {}
    }

    /// A tile tier that holds every tile or none.
    #[derive(Default)]
    struct FakeTier(AtomicBool);

    impl FakeTier {
        fn set_has(&self, has: bool) {
            self.0.store(has, Ordering::SeqCst);
        }
        fn has(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl MemoryCache for FakeTier {
        async fn get(&self, _: u32, _: u32, _: u8) -> Option<Bytes> {
            self.has().then(Bytes::new)
        }
        async fn put(&self, _: u32, _: u32, _: u8, _: Bytes) {}
        fn size_bytes(&self) -> usize {
            0
        }
        fn entry_count(&self) -> usize {
            0
        }
    }

    impl DdsDiskCache for FakeTier {
        async fn get(&self, _: u32, _: u32, _: u8) -> Option<Bytes> {
            self.has().then(Bytes::new)
        }
        async fn put(&self, _: u32, _: u32, _: u8, _: Bytes) {}
        async fn contains(&self, _: u32, _: u32, _: u8) -> bool {
            self.has()
        }
    }

    struct TestSource {
        source: ChunkPartSource<FakeProvider, FakeTier, FakeTier, EmptyChunkDisk>,
        provider: Arc<FakeProvider>,
        memory: Arc<FakeTier>,
        dds_disk: Arc<FakeTier>,
        demand: DemandTracker,
    }

    fn source() -> TestSource {
        let provider = Arc::new(FakeProvider::default());
        let memory = Arc::new(FakeTier::default());
        let dds_disk = Arc::new(FakeTier::default());
        let demand = DemandTracker::new();
        TestSource {
            source: ChunkPartSource::new(
                Arc::clone(&provider),
                Arc::clone(&memory),
                Arc::clone(&dds_disk),
                Arc::new(EmptyChunkDisk),
                DownloadConfig::default(),
                demand.clone(),
                None,
            ),
            provider,
            memory,
            dds_disk,
            demand,
        }
    }

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    #[tokio::test]
    async fn a_levels_part_downloads_its_chunks_and_has_its_length() {
        let t = source();
        let part = t
            .source
            .part(TILE, TilePart::Levels(3), far_deadline())
            .await
            .unwrap();
        assert_eq!(part.len(), 174_776);
        let asked = t.provider.asked();
        assert_eq!(asked.len(), 4);
        assert!(asked.iter().all(|&(_, _, zoom)| zoom == 13));
    }

    #[tokio::test]
    async fn a_head_part_downloads_the_tiles_first_chunk_row() {
        let t = source();
        let part = t
            .source
            .part(TILE, TilePart::Head, far_deadline())
            .await
            .unwrap();
        assert_eq!(part.len(), 131_072);
        let asked = t.provider.asked();
        assert_eq!(asked.len(), 16);
        assert!(asked
            .iter()
            .all(|&(row, _, zoom)| row == 1444 * 16 && zoom == 16));
    }

    #[tokio::test]
    async fn a_failed_chunk_gives_no_part() {
        let t = source();
        t.provider.fail_every_call();
        assert!(t
            .source
            .part(TILE, TilePart::Levels(3), far_deadline())
            .await
            .is_none());
    }

    #[tokio::test]
    async fn a_part_without_an_ancestor_is_none() {
        let t = source();
        let low = TileCoord {
            row: 1,
            col: 1,
            zoom: 2,
        };
        assert!(t
            .source
            .part(low, TilePart::Levels(3), far_deadline())
            .await
            .is_none());
        assert!(t.source.stats().take_sample().is_none());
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

    #[tokio::test]
    async fn a_built_part_is_not_kept() {
        let t = source();
        for _ in 0..2 {
            t.source
                .part(TILE, TilePart::Levels(3), far_deadline())
                .await
                .unwrap();
            assert!(t.source.builder.in_flight.is_empty());
        }
        assert_eq!(t.provider.asked().len(), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn a_part_past_its_deadline_is_none() {
        let t = source();
        t.provider.sleep_for(Duration::from_secs(5));
        let deadline = Instant::now() + Duration::from_secs(1);
        assert!(t
            .source
            .part(TILE, TilePart::Levels(3), deadline)
            .await
            .is_none());
    }

    /// A caller that joins a build keeps its own, earlier deadline.
    #[tokio::test(start_paused = true)]
    async fn a_joined_build_does_not_hold_a_caller_past_its_deadline() {
        let t = source();
        t.provider.sleep_for(Duration::from_secs(5));
        let start = Instant::now();
        let first = t.source.part(TILE, TilePart::Levels(3), far_deadline());
        let joined = t
            .source
            .part(TILE, TilePart::Levels(3), start + Duration::from_secs(1));
        assert!(joined.await.is_none());
        assert_eq!(start.elapsed().as_secs(), 1);
        assert!(first.await.is_some());
    }

    /// A stalled build whose callers have gone still ends at its deadline.
    #[tokio::test(start_paused = true)]
    async fn a_build_ends_without_its_callers() {
        let t = source();
        t.provider.sleep_for(Duration::from_secs(3600));
        let deadline = Instant::now() + Duration::from_secs(1);
        drop(t.source.part(TILE, TilePart::Levels(3), deadline));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(t.demand.in_flight(), 1);
        assert_eq!(t.source.builder.in_flight.len(), 1);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(t.demand.in_flight(), 0);
        assert!(t.source.builder.in_flight.is_empty());
    }

    #[tokio::test]
    async fn a_build_that_panics_is_none_and_the_next_one_works() {
        let t = source();
        t.provider.panic_on_every_call(true);
        assert!(t
            .source
            .part(TILE, TilePart::Levels(3), far_deadline())
            .await
            .is_none());
        assert_eq!(t.demand.in_flight(), 0);
        t.provider.panic_on_every_call(false);
        assert!(t
            .source
            .part(TILE, TilePart::Levels(3), far_deadline())
            .await
            .is_some());
    }

    #[tokio::test(start_paused = true)]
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
        t.source
            .part(TILE, TilePart::Head, far_deadline())
            .await
            .unwrap();
        let sample = t.source.stats().take_sample().unwrap();
        assert_eq!(sample.downloads, 16);
        assert_eq!(sample.head.unwrap().count, 1);
    }
}
