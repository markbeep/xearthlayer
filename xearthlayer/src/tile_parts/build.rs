//! The chunks a part is built from, and the part's bytes from those chunks.
//!
//! Level `k` of a tile is its ground at chunk zoom `k` lower, so a Levels
//! part is the whole chain of a small image made of the ancestor's chunks.

use super::{tile_header, TilePart, HEAD_WINDOW};
use crate::coord::{TileCoord, CHUNKS_PER_TILE_SIDE, CHUNK_PIXELS};
use crate::dds::layout::{level_len, HEADER_LEN};
use crate::dds::{DdsEncoder, DdsFormat, TILE_PIXELS};
use crate::tasks::chunk_image;
use bytes::Bytes;
use image::RgbaImage;

/// Pixel rows of level 0 encoded for [`TilePart::Head`].
const HEAD_ROWS: u32 = 64;
const _: () =
    assert!(HEADER_LEN + level_len(TILE_PIXELS, HEAD_ROWS, DdsFormat::BC1) >= HEAD_WINDOW);

/// One chunk a part is built from: the tile that owns it and its place in that tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PartChunk {
    pub tile: TileCoord,
    pub chunk_row: u8,
    pub chunk_col: u8,
}

/// Rows and columns of chunks `part` is built from.
fn chunk_grid(part: TilePart) -> (u32, u32) {
    match part {
        TilePart::Head => (1, CHUNKS_PER_TILE_SIDE),
        TilePart::Levels(k) => (CHUNKS_PER_TILE_SIDE >> k, CHUNKS_PER_TILE_SIDE >> k),
    }
}

/// The chunks of `part`, row by row. Head: the 16 chunks of `tile`'s first
/// chunk row. Levels(k): the block of `(16 >> k)` squared chunks of the
/// ancestor `k` zooms up that covers `tile`. Empty when there is no ancestor.
pub(crate) fn part_chunks(tile: TileCoord, part: TilePart) -> Vec<PartChunk> {
    let (rows, cols) = chunk_grid(part);
    let (owner, first_row, first_col) = match part {
        TilePart::Head => (tile, 0, 0),
        TilePart::Levels(k) => {
            let Some(zoom) = tile.zoom.checked_sub(k) else {
                return Vec::new();
            };
            let ancestor = TileCoord {
                row: tile.row >> k,
                col: tile.col >> k,
                zoom,
            };
            let within = (1 << k) - 1;
            (
                ancestor,
                (tile.row & within) * rows,
                (tile.col & within) * cols,
            )
        }
    };
    (0..rows * cols)
        .map(|i| PartChunk {
            tile: owner,
            chunk_row: (first_row + i / cols) as u8,
            chunk_col: (first_col + i % cols) as u8,
        })
        .collect()
}

/// The bytes of `part.range()` from the chunks of `part_chunks`, in its order.
/// `None` for a wrong chunk count, a chunk that does not decode, or a result
/// of the wrong length. Blocking CPU work.
pub(crate) fn encode_part(encoder: &DdsEncoder, part: TilePart, chunks: &[Bytes]) -> Option<Bytes> {
    let (rows, cols) = chunk_grid(part);
    if chunks.len() != (rows * cols) as usize {
        return None;
    }
    let height = match part {
        TilePart::Head => HEAD_ROWS,
        TilePart::Levels(_) => rows * CHUNK_PIXELS,
    };
    let mut image = RgbaImage::new(cols * CHUNK_PIXELS, height);
    for (i, bytes) in (0u32..).zip(chunks) {
        let chunk = chunk_image::decode(bytes).ok()?;
        let (x, y) = (i % cols * CHUNK_PIXELS, i / cols * CHUNK_PIXELS);
        // Clips the head's chunks to HEAD_ROWS.
        image::imageops::replace(&mut image, &chunk, i64::from(x), i64::from(y));
    }
    let file = encoder.encode_on_cpu(image).ok()?;
    let bytes = match part {
        // A level stores its blocks row by row and BC1 encodes each block
        // alone, so the strip's level 0 is the start of the tile's.
        TilePart::Head => {
            let mut head = tile_header();
            head.extend_from_slice(file.get(HEADER_LEN..HEAD_WINDOW)?);
            Bytes::from(head)
        }
        TilePart::Levels(_) => Bytes::from(file).slice(HEADER_LEN..),
    };
    (bytes.len() == part.range().len()).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TILE: TileCoord = TileCoord {
        row: 1444,
        col: 2161,
        zoom: 12,
    };

    #[test]
    fn a_levels_part_is_the_tiles_ground_in_its_ancestor() {
        for k in 1..=4u8 {
            let chunks = part_chunks(TILE, TilePart::Levels(k));
            let side = 16u32 >> k;
            assert_eq!(chunks.len() as u32, side * side);
            let first = chunks[0];
            assert_eq!(first.tile.zoom, 12 - k);
            // Global chunk coordinates: the tile's own, k zooms up.
            assert_eq!(
                first.tile.row * 16 + u32::from(first.chunk_row),
                (TILE.row * 16) >> k
            );
            assert_eq!(
                first.tile.col * 16 + u32::from(first.chunk_col),
                (TILE.col * 16) >> k
            );
            if side > 1 {
                // Row by row: a row/column swap would serve transposed ground.
                assert_eq!(
                    (chunks[1].chunk_row, chunks[1].chunk_col),
                    (first.chunk_row, first.chunk_col + 1)
                );
            }
            let last = chunks[chunks.len() - 1];
            assert_eq!(u32::from(last.chunk_row - first.chunk_row), side - 1);
            assert_eq!(u32::from(last.chunk_col - first.chunk_col), side - 1);
        }
        assert!(part_chunks(
            TileCoord {
                row: 1,
                col: 1,
                zoom: 2
            },
            TilePart::Levels(3)
        )
        .is_empty());
    }

    #[test]
    fn the_head_is_the_tiles_first_chunk_row() {
        let chunks = part_chunks(TILE, TilePart::Head);
        assert_eq!(chunks.len(), 16);
        assert!(chunks.iter().all(|c| c.tile == TILE && c.chunk_row == 0));
        assert_eq!(
            chunks.iter().map(|c| c.chunk_col).collect::<Vec<_>>(),
            (0..16).collect::<Vec<u8>>()
        );
    }

    #[test]
    fn a_levels_part_is_the_small_images_whole_chain() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let chunk = crate::tasks::chunk_image::test_chunks::jpeg();
        let part =
            encode_part(&encoder, TilePart::Levels(4), std::slice::from_ref(&chunk)).unwrap();
        assert_eq!(part.len(), 43_704);
        let whole = encoder
            .encode_on_cpu(crate::tasks::chunk_image::decode(&chunk).unwrap())
            .unwrap();
        assert_eq!(part[..], whole[128..]);
    }

    #[test]
    fn the_head_is_the_tiles_header_and_the_top_of_level_zero() {
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let chunks = vec![crate::tasks::chunk_image::test_chunks::jpeg(); 16];
        let head = encode_part(&encoder, TilePart::Head, &chunks).unwrap();
        assert_eq!(head.len(), HEAD_WINDOW);
        assert_eq!(
            head[..128],
            crate::dds::DdsHeader::new(4096, 4096, 13, DdsFormat::BC1).to_bytes()[..]
        );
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
        assert!(
            encode_part(&encoder, TilePart::Levels(3), &[one]).is_none(),
            "4 chunks wanted"
        );
    }

    #[test]
    fn every_chunk_lands_in_its_own_place() {
        use crate::tasks::chunk_image::{decode, test_chunks};
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let textured = |n: u32| -> Vec<Bytes> {
            (0..n)
                .map(|seed| test_chunks::jpeg_of(&test_chunks::textured(seed).into(), 90))
                .collect()
        };
        let pasted = |chunks: &[Bytes], columns: i64, width: u32, height: u32| {
            let mut image = image::RgbaImage::new(width, height);
            for (i, bytes) in (0i64..).zip(chunks) {
                let (x, y) = (i % columns * 256, i / columns * 256);
                image::imageops::replace(&mut image, &decode(bytes).unwrap(), x, y);
            }
            encoder.encode_on_cpu(image).unwrap()
        };

        let four = textured(4);
        let levels = encode_part(&encoder, TilePart::Levels(3), &four).unwrap();
        assert_eq!(levels[..], pasted(&four, 2, 512, 512)[128..]);

        let sixteen = textured(16);
        let head = encode_part(&encoder, TilePart::Head, &sixteen).unwrap();
        assert_eq!(
            head[128..],
            pasted(&sixteen, 16, 4096, 256)[128..HEAD_WINDOW]
        );
    }

    #[test]
    fn the_head_is_the_start_of_the_whole_tiles_file() {
        use crate::executor::ChunkResults;
        use crate::tasks::{chunk_image::test_chunks, tile_chunks::TileChunks};
        let encoder = DdsEncoder::new(DdsFormat::BC1);
        let mut chunks = ChunkResults::new();
        for seed in 0..256u32 {
            let body = test_chunks::jpeg_of(&test_chunks::textured(seed).into(), 90);
            chunks.add_success((seed / 16) as u8, (seed % 16) as u8, body);
        }
        let first_row: Vec<Bytes> = part_chunks(TILE, TilePart::Head)
            .iter()
            .map(|c| Bytes::copy_from_slice(chunks.get(c.chunk_row, c.chunk_col).unwrap()))
            .collect();
        let head = encode_part(&encoder, TilePart::Head, &first_row).unwrap();
        let canvas = crate::dds::assemble_canvas(&TileChunks::new(chunks));
        let whole = encoder.encode_on_cpu(canvas).unwrap();
        assert!(head[..] == whole[..HEAD_WINDOW]);
    }
}
