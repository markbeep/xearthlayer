//! A [`TilePartSource`] for tests: it records what it is asked for and
//! answers at once with bytes that name their place in the file.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::future::BoxFuture;
use futures::FutureExt;
use tokio::time::Instant;

use super::stats::PartStats;
use super::{TilePart, TilePartSource};
use crate::coord::TileCoord;

/// What the fake answers a part with.
#[derive(Clone, Copy, Default)]
enum Answer {
    /// The part, byte `i` of the file being `i % 251`.
    #[default]
    Part,
    /// `None`, at once.
    Nothing,
    /// One byte too few.
    Short,
    /// `None`, at the deadline.
    Late,
}

#[derive(Default)]
pub(crate) struct FakePartSource {
    asked: Mutex<Vec<(TileCoord, TilePart)>>,
    answer: Mutex<Answer>,
    whole_cached: AtomicBool,
    whole_cached_asked: AtomicUsize,
    stats: Arc<PartStats>,
}

impl FakePartSource {
    pub fn asked(&self) -> Vec<(TileCoord, TilePart)> {
        self.asked.lock().unwrap().clone()
    }

    /// How often `part` was asked for, of any tile.
    pub fn count(&self, part: TilePart) -> usize {
        self.asked().iter().filter(|(_, p)| *p == part).count()
    }

    /// Returns once `part` has been asked for.
    pub async fn wait_for(&self, part: TilePart) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.count(part) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the part is asked for");
    }

    pub fn fail(&self) {
        *self.answer.lock().unwrap() = Answer::Nothing;
    }

    pub fn short(&self) {
        *self.answer.lock().unwrap() = Answer::Short;
    }

    pub fn late(&self) {
        *self.answer.lock().unwrap() = Answer::Late;
    }

    pub fn set_whole_cached(&self, cached: bool) {
        self.whole_cached.store(cached, Ordering::SeqCst);
    }

    /// How often `whole_cached` was asked.
    pub fn whole_cached_asked(&self) -> usize {
        self.whole_cached_asked.load(Ordering::SeqCst)
    }
}

impl TilePartSource for FakePartSource {
    fn whole_cached(&self, _tile: TileCoord) -> BoxFuture<'_, bool> {
        self.whole_cached_asked.fetch_add(1, Ordering::SeqCst);
        std::future::ready(self.whole_cached.load(Ordering::SeqCst)).boxed()
    }

    fn part(
        &self,
        tile: TileCoord,
        part: TilePart,
        deadline: Instant,
    ) -> BoxFuture<'static, Option<Bytes>> {
        self.asked.lock().unwrap().push((tile, part));
        let answer = *self.answer.lock().unwrap();
        async move {
            let bytes: Bytes = part.range().map(|i| (i % 251) as u8).collect();
            match answer {
                Answer::Part => Some(bytes),
                Answer::Nothing => None,
                Answer::Short => Some(bytes.slice(1..)),
                Answer::Late => {
                    tokio::time::sleep_until(deadline).await;
                    None
                }
            }
        }
        .boxed()
    }

    fn stats(&self) -> &Arc<PartStats> {
        &self.stats
    }
}
