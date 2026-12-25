//! The parts of a virtual DDS file, and which part answers a read.
//!
//! X-Plane maps a tile's file and mostly touches its header or its small
//! levels, so the file is served in parts that cost far less than the whole
//! tile. This module is the pure core, no I/O: where each part lies in the
//! file, and [`plan_read`], which maps a byte range to the part that covers
//! it. Sizes come from [`crate::dds::layout`].

mod build;
// The filesystem tests that use most of it run on Linux only.
#[cfg(test)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) mod fake;
mod source;
pub mod stats;

pub use source::{ChunkPartSource, TilePartSource, PART_ENCODE_PERMITS};

use crate::coord::CHUNK_ZOOM_OFFSET;
use crate::dds::layout::{chain_len, file_len, full_chain_levels, HEADER_LEN};
use crate::dds::{DdsFormat, DdsHeader, TILE_PIXELS};
use std::ops::Range;

/// What the kernel reads when X-Plane touches the header of a mapped file:
/// the first 128 KiB.
pub const HEAD_WINDOW: usize = 128 * 1024;

/// Bytes of a tile's whole file, header included.
pub const TILE_FILE_LEN: usize = file_len(
    TILE_PIXELS,
    TILE_PIXELS,
    full_chain_levels(TILE_PIXELS, TILE_PIXELS),
    DdsFormat::BC1,
);

/// The lowest chunk zoom small levels may be taken from when the tile's own
/// chunks are at or above it: below it the provider serves another image set.
/// Measured for Bing, unverified for other providers.
pub const SMALL_LEVEL_FLOOR: u8 = 13;

/// The smallest level with a source of its own: at level 4 the whole tile is
/// one chunk, which also gives every level below.
pub const MAX_SOURCE_LEVEL: u8 = 4;

/// A part of a tile's file that is built on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TilePart {
    /// The first [`HEAD_WINDOW`] bytes: the header and the top of level 0.
    Head,
    /// Level `k` and every smaller level, to the end of the file. `k` is in
    /// `1..=`[`MAX_SOURCE_LEVEL`].
    Levels(u8),
}

impl TilePart {
    /// The bytes of the file this part holds.
    pub const fn range(self) -> Range<usize> {
        match self {
            TilePart::Head => 0..HEAD_WINDOW,
            TilePart::Levels(k) => level_offset(k as u32)..TILE_FILE_LEN,
        }
    }
}

/// What answers a read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadPlan {
    /// The header alone, which needs no imagery.
    Header,
    /// One part, which covers the whole read.
    Part(TilePart),
    /// The whole tile.
    Whole,
}

/// The header of every tile's file.
pub fn tile_header() -> Vec<u8> {
    let levels = full_chain_levels(TILE_PIXELS, TILE_PIXELS);
    DdsHeader::new(TILE_PIXELS, TILE_PIXELS, levels, DdsFormat::BC1).to_bytes()
}

/// Where level `level` starts in a tile's file.
pub const fn level_offset(level: u32) -> usize {
    HEADER_LEN + chain_len(TILE_PIXELS, TILE_PIXELS, level, DdsFormat::BC1)
}

/// What answers a read of `start..end` of a tile's file.
///
/// `chunk_zoom` is the zoom in the file's name (16 for `..._ZL16.dds`).
pub fn plan_read(start: usize, end: usize, chunk_zoom: u8) -> ReadPlan {
    let end = end.min(TILE_FILE_LEN);
    if start >= end {
        return ReadPlan::Whole;
    }
    if end <= HEADER_LEN {
        return ReadPlan::Header;
    }
    if start < level_offset(1) {
        return if end <= HEAD_WINDOW {
            ReadPlan::Part(TilePart::Head)
        } else {
            ReadPlan::Whole
        };
    }
    // The ancestor tile `k` zooms up must exist, so `k` never exceeds the
    // tile's own zoom.
    let tile_zoom = chunk_zoom.saturating_sub(CHUNK_ZOOM_OFFSET);
    (1..=MAX_SOURCE_LEVEL.min(tile_zoom))
        .rev()
        .find(|&k| start >= level_offset(u32::from(k)) && source_allowed(chunk_zoom, k))
        .map_or(ReadPlan::Whole, |k| ReadPlan::Part(TilePart::Levels(k)))
}

/// Whether level `k` may come from chunks at zoom `chunk_zoom - k`: they
/// must be the same image set as the tile's own (see [`SMALL_LEVEL_FLOOR`]).
fn source_allowed(chunk_zoom: u8, k: u8) -> bool {
    chunk_zoom < SMALL_LEVEL_FLOOR || chunk_zoom - k >= SMALL_LEVEL_FLOOR
}

/// The kernel reads this many bytes before the start of level 4 when X-Plane
/// touches that level.
const READ_AROUND_BEFORE_LEVEL_4: usize = 65_664;

/// The Levels part a first open reads: what a touch at level 4 maps to.
pub fn first_open_levels(chunk_zoom: u8) -> Option<TilePart> {
    let start = level_offset(4) - READ_AROUND_BEFORE_LEVEL_4;
    match plan_read(start, TILE_FILE_LEN, chunk_zoom) {
        ReadPlan::Part(part) => Some(part),
        ReadPlan::Header | ReadPlan::Whole => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(plan_read(8_323_072, 8_454_144, 16), Whole); // wants level 1
        assert_eq!(plan_read(131_072, 262_144, 16), Whole); // whole file
    }

    #[test]
    fn the_edges_of_the_rule() {
        use ReadPlan::*;
        use TilePart::*;
        assert_eq!(plan_read(0, 128, 16), Header);
        assert_eq!(plan_read(4_096, 131_072, 16), Part(Head));
        assert_eq!(plan_read(0, 131_073, 16), Whole);
        assert_eq!(plan_read(8_388_736, 8_519_808, 16), Part(Levels(1))); // starts exactly at level 1
        assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 16), Part(Levels(3))); // zoom 12 is below the floor
        assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 17), Part(Levels(4)));
        assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 15), Part(Levels(2))); // 15 - 2 is the floor, 13
        assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 14), Part(Levels(1))); // 14 - 1 is the floor, 13
        assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 13), Whole); // no allowed small source
        assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 12), Part(Levels(4))); // already the other image set
        assert_eq!(plan_read(11_141_248, TILE_FILE_LEN, 3), Whole); // no ancestor 4 zooms up
        assert_eq!(plan_read(TILE_FILE_LEN, TILE_FILE_LEN + 10, 16), Whole); // nothing to read: the old path answers
        assert_eq!(plan_read(500, 400, 16), Whole);
    }

    #[test]
    fn a_first_open_reads_the_part_a_level_four_touch_maps_to() {
        assert_eq!(first_open_levels(16), Some(TilePart::Levels(3)));
        assert_eq!(first_open_levels(17), Some(TilePart::Levels(3))); // the touch starts inside level 3
        assert_eq!(first_open_levels(13), None);
    }
}
