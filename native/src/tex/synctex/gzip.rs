//! The SyncTeX reader expects a single gzip member. Compress independent
//! deflate blocks in parallel and combine their checksums in source order.

use crate::tex::{check_preview_cancel, workers};
use flate2::{
    Compression, Crc,
    write::{DeflateEncoder, GzEncoder},
};
use rayon::prelude::*;
use std::{
    io::{self, Read, Write},
    sync::atomic::AtomicBool,
};

const BLOCK: usize = 512 * 1024;
const WINDOW: usize = 8 * BLOCK;

pub(super) fn encode(
    source: &mut impl Read,
    mut size: usize,
    target: &mut impl Write,
    cancel: &AtomicBool,
) -> io::Result<()> {
    if size >= 4 * BLOCK
        && let Some(pool) = workers::pool()
    {
        return encode_blocks(source, size, target, cancel, pool);
    }
    let mut encoder = GzEncoder::new(target, Compression::fast());
    let mut buffer = [0; 64 * 1024];
    while size > 0 {
        check_preview_cancel(cancel)?;
        let count = size.min(buffer.len());
        source.read_exact(&mut buffer[..count])?;
        encoder.write_all(&buffer[..count])?;
        size -= count;
    }
    encoder.finish()?;
    Ok(())
}

fn encode_blocks(
    source: &mut impl Read,
    mut size: usize,
    target: &mut impl Write,
    cancel: &AtomicBool,
    pool: &rayon::ThreadPool,
) -> io::Result<()> {
    // RFC 1952 header with no optional fields, timestamp or OS hint.
    target.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255])?;
    let mut checksum = Crc::new();
    let mut buffer = vec![0; size.min(WINDOW)];
    while size > 0 {
        check_preview_cancel(cancel)?;
        let count = size.min(buffer.len());
        source.read_exact(&mut buffer[..count])?;
        size -= count;
        let blocks = pool.install(|| {
            buffer[..count]
                .par_chunks(BLOCK)
                .enumerate()
                .map(|(index, bytes)| {
                    check_preview_cancel(cancel)?;
                    let mut encoder = DeflateEncoder::new(
                        Vec::with_capacity(bytes.len() / 4),
                        Compression::new(2),
                    );
                    encoder.write_all(bytes)?;
                    let mut crc = Crc::new();
                    crc.update(bytes);
                    // flush_finish leaves a byte-aligned stream that the
                    // next block can extend. Only the last block closes it.
                    let compressed = if size == 0 && (index + 1) * BLOCK >= count {
                        encoder.finish()?
                    } else {
                        encoder.flush_finish()?
                    };
                    Ok((compressed, crc))
                })
                .collect::<io::Result<Vec<_>>>()
        })?;
        for (bytes, crc) in blocks {
            check_preview_cancel(cancel)?;
            target.write_all(&bytes)?;
            checksum.combine(&crc);
        }
    }
    target.write_all(&checksum.sum().to_le_bytes())?;
    target.write_all(&checksum.amount().to_le_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::bufread::GzDecoder;

    #[test]
    fn parallel_maps_decode_as_one_member_across_block_and_window_boundaries() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let cancel = AtomicBool::new(false);
        let mut input = vec![0; WINDOW + BLOCK + 1];
        // Vary both the contents and compressibility across blocks.
        for (i, block) in input.chunks_mut(BLOCK).enumerate() {
            if i % 2 == 0 {
                block.fill(i as u8);
            } else {
                blake3::Hasher::new()
                    .update(&[i as u8])
                    .finalize_xof()
                    .fill(block);
            }
        }
        for size in [4 * BLOCK, WINDOW - 1, WINDOW, WINDOW + 1, input.len()] {
            let mut gzip = Vec::new();
            encode_blocks(&mut &input[..size], size, &mut gzip, &cancel, &pool).unwrap();
            let mut decoder = GzDecoder::new(gzip.as_slice());
            let mut decoded = Vec::new();
            decoder.read_to_end(&mut decoded).unwrap();
            assert!(decoded == input[..size]);
            assert!(decoder.into_inner().is_empty());
        }
    }
}
