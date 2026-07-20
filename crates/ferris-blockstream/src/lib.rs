//! A buffered [`embedded_io_async`] stream over a [`BlockDevice`] that
//! batches contiguous full-block spans into single multi-block transfers.
//!
//! Drop-in replacement for `block_device_adapters::BufStream` (#60): that
//! adapter only bypasses its one-sector cache when an *entire* read/write is
//! block-aligned, so any transfer with a misaligned head or a partial tail —
//! every cache-record append the decode makes — degrades to one single-block
//! command per sector, paying the SD card's fixed program latency each time.
//! [`BatchStream`] splits a transfer into a head (cached read-modify-write up
//! to the block boundary), a middle (one multi-block transfer straight
//! from/to the caller's buffer — CMD18/CMD25 on an SD card) and a tail
//! (cached), so the bulk of a large transfer runs at the card's multi-block
//! rate regardless of how the transfer is aligned.

#![cfg_attr(not(test), no_std)]

use aligned::Aligned;
use block_device_driver::{slice_to_blocks, slice_to_blocks_mut, BlockDevice};
use embedded_io_async::{ErrorKind, Read, Seek, SeekFrom, Write};

/// Errors from a [`BatchStream`] operation.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum BatchStreamError<T> {
    /// The underlying block device failed.
    Io(T),
    /// A byte offset addressed a block past the `u32` block-address space
    /// (device larger than `SIZE * 2^32` bytes, ~2TB at 512-byte blocks).
    OffsetOverflow,
    /// A seek resolved outside the representable `u64` byte range.
    InvalidSeek,
}

/// A block-sized buffered stream with multi-block batching.
///
/// - `T`: the underlying block device.
/// - `SIZE`: the device's block size in bytes; also the size of the internal
///   one-block cache used for partial (head/tail) accesses.
///
/// The read/write head is a byte offset. Full-block spans that start on a
/// block boundary and whose buffer meets `T::Align` go straight to the
/// device as one multi-block transfer; everything else goes through the
/// one-block cache with read-modify-write semantics.
pub struct BatchStream<T: BlockDevice<SIZE>, const SIZE: usize> {
    inner: T,
    /// One-block cache for partial accesses. Valid iff `current_block` is
    /// not the empty sentinel.
    buffer: Aligned<T::Align, [u8; SIZE]>,
    /// Block held in `buffer`; `u32::MAX` = cache empty.
    current_block: u32,
    /// Byte offset of the read/write head.
    current_offset: u64,
    /// The cache holds modifications the device has not seen yet.
    dirty: bool,
}

impl<T: BlockDevice<SIZE>, const SIZE: usize> BatchStream<T, SIZE> {
    const ALIGN: usize = core::mem::align_of::<Aligned<T::Align, [u8; SIZE]>>();

    /// Wrap a block device. The head starts at byte 0 with an empty cache.
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            buffer: Aligned([0; SIZE]),
            current_block: u32::MAX,
            current_offset: 0,
            dirty: false,
        }
    }

    /// The block the head currently points into.
    fn block_index(&self) -> Result<u32, BatchStreamError<T::Error>> {
        u32::try_from(self.current_offset / SIZE as u64)
            .map_err(|_| BatchStreamError::OffsetOverflow)
    }

    /// Whether the cached block lies inside `blocks` blocks starting at
    /// `first`.
    fn cache_in_span(&self, first: u32, blocks: usize) -> bool {
        let cached = u64::from(self.current_block);
        self.current_block != u32::MAX
            && cached >= u64::from(first)
            && cached < u64::from(first) + blocks as u64
    }

    fn ptr_aligned(ptr: *const u8) -> bool {
        (ptr as usize).is_multiple_of(Self::ALIGN)
    }

    /// Make the cache hold the head's block, flushing whatever dirty block
    /// it held before.
    async fn load_cache(&mut self) -> Result<(), BatchStreamError<T::Error>> {
        let block = self.block_index()?;
        if block == self.current_block {
            return Ok(());
        }
        self.flush_cache().await?;
        self.inner
            .read(block, core::slice::from_mut(&mut self.buffer))
            .await?;
        self.current_block = block;
        Ok(())
    }

    /// Write the cached block back if it holds unflushed modifications.
    /// Stays dirty on failure so a retried flush writes it again.
    async fn flush_cache(&mut self) -> Result<(), BatchStreamError<T::Error>> {
        if !self.dirty {
            return Ok(());
        }
        self.inner
            .write(self.current_block, core::slice::from_ref(&self.buffer))
            .await?;
        self.dirty = false;
        Ok(())
    }
}

impl<T> From<T> for BatchStreamError<T> {
    fn from(inner: T) -> Self {
        BatchStreamError::Io(inner)
    }
}

impl<T: core::fmt::Debug> core::fmt::Display for BatchStreamError<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            BatchStreamError::Io(e) => write!(f, "IO error: {e:?}"),
            BatchStreamError::OffsetOverflow => write!(f, "offset beyond block address space"),
            BatchStreamError::InvalidSeek => write!(f, "seek outside the byte range"),
        }
    }
}

impl<T: core::fmt::Debug> core::error::Error for BatchStreamError<T> {}

impl<T: core::fmt::Debug> embedded_io_async::Error for BatchStreamError<T> {
    fn kind(&self) -> ErrorKind {
        match self {
            BatchStreamError::Io(_) => ErrorKind::Other,
            BatchStreamError::OffsetOverflow | BatchStreamError::InvalidSeek => {
                ErrorKind::InvalidInput
            }
        }
    }
}

impl<T: BlockDevice<SIZE>, const SIZE: usize> embedded_io_async::ErrorType
    for BatchStream<T, SIZE>
{
    type Error = BatchStreamError<T::Error>;
}

impl<T: BlockDevice<SIZE>, const SIZE: usize> Read for BatchStream<T, SIZE> {
    async fn read(&mut self, mut buf: &mut [u8]) -> Result<usize, Self::Error> {
        let total = buf.len();
        while !buf.is_empty() {
            let offset_in_block = (self.current_offset % SIZE as u64) as usize;
            let whole_blocks = buf.len() / SIZE;
            if offset_in_block == 0 && whole_blocks > 0 && Self::ptr_aligned(buf.as_ptr()) {
                // Aligned span: one multi-block read straight into the
                // caller's buffer. A dirty cached block inside the span must
                // reach the device first or the read returns stale bytes.
                let first = self.block_index()?;
                if self.dirty && self.cache_in_span(first, whole_blocks) {
                    self.flush_cache().await?;
                }
                let (span, rest) = core::mem::take(&mut buf).split_at_mut(whole_blocks * SIZE);
                self.inner.read(first, slice_to_blocks_mut(span)).await?;
                self.current_offset += span.len() as u64;
                buf = rest;
            } else {
                // Partial head/tail (or misaligned buffer): serve through
                // the one-block cache.
                self.load_cache().await?;
                let step = buf.len().min(SIZE - offset_in_block);
                let (chunk, rest) = core::mem::take(&mut buf).split_at_mut(step);
                chunk.copy_from_slice(&self.buffer[offset_in_block..offset_in_block + step]);
                self.current_offset += step as u64;
                buf = rest;
            }
        }
        Ok(total)
    }
}

impl<T: BlockDevice<SIZE>, const SIZE: usize> Write for BatchStream<T, SIZE> {
    async fn write(&mut self, mut buf: &[u8]) -> Result<usize, Self::Error> {
        let total = buf.len();
        while !buf.is_empty() {
            let offset_in_block = (self.current_offset % SIZE as u64) as usize;
            let whole_blocks = buf.len() / SIZE;
            if offset_in_block == 0 && whole_blocks > 0 && Self::ptr_aligned(buf.as_ptr()) {
                // Aligned span: one multi-block write straight from the
                // caller's buffer. It rewrites any cached block in the span
                // wholesale — a dirty copy would clobber the new data if it
                // flushed later, so the cache is dropped, not flushed.
                let first = self.block_index()?;
                if self.cache_in_span(first, whole_blocks) {
                    self.current_block = u32::MAX;
                    self.dirty = false;
                }
                let (span, rest) = buf.split_at(whole_blocks * SIZE);
                self.inner.write(first, slice_to_blocks(span)).await?;
                self.current_offset += span.len() as u64;
                buf = rest;
            } else {
                // Partial head/tail: read-modify-write through the cache,
                // flushing as soon as the block is complete.
                self.load_cache().await?;
                let step = buf.len().min(SIZE - offset_in_block);
                let (chunk, rest) = buf.split_at(step);
                self.buffer[offset_in_block..offset_in_block + step].copy_from_slice(chunk);
                self.dirty = true;
                self.current_offset += step as u64;
                buf = rest;
                if offset_in_block + step == SIZE {
                    self.flush_cache().await?;
                }
            }
        }
        Ok(total)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        self.flush_cache().await
    }
}

impl<T: BlockDevice<SIZE>, const SIZE: usize> Seek for BatchStream<T, SIZE> {
    async fn seek(&mut self, pos: SeekFrom) -> Result<u64, Self::Error> {
        let target = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => {
                let size = self.inner.size().await?;
                size.checked_add_signed(delta)
            }
            SeekFrom::Current(delta) => self.current_offset.checked_add_signed(delta),
        };
        let Some(target) = target else {
            return Err(BatchStreamError::InvalidSeek);
        };
        self.current_offset = target;
        Ok(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aligned::{A1, A4};
    use core::marker::PhantomData;
    use embassy_futures::block_on;

    const BLOCK: usize = 512;

    /// One device transfer as the mock saw it: kind, first block, block count.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Op {
        Read { block: u32, count: usize },
        Write { block: u32, count: usize },
    }

    /// The mock's injected device failure.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct DeviceError;

    /// Vec-backed block device that logs every transfer. `fail_writes`
    /// makes writes error (after logging) until cleared.
    struct MockDevice<A> {
        data: Vec<u8>,
        ops: Vec<Op>,
        fail_writes: bool,
        _align: PhantomData<A>,
    }

    impl<A> MockDevice<A> {
        /// `blocks` blocks where byte `i` of the device holds `pattern(i)`.
        fn patterned(blocks: usize) -> Self {
            Self {
                data: (0..blocks * BLOCK).map(pattern).collect(),
                ops: Vec::new(),
                fail_writes: false,
                _align: PhantomData,
            }
        }
    }

    impl<A: aligned::Alignment> BlockDevice<512> for MockDevice<A> {
        type Error = DeviceError;
        type Align = A;

        async fn read(
            &mut self,
            block_address: u32,
            data: &mut [Aligned<A, [u8; 512]>],
        ) -> Result<(), DeviceError> {
            self.ops.push(Op::Read {
                block: block_address,
                count: data.len(),
            });
            for (i, out) in data.iter_mut().enumerate() {
                let start = (block_address as usize + i) * BLOCK;
                out.copy_from_slice(&self.data[start..start + BLOCK]);
            }
            Ok(())
        }

        async fn write(
            &mut self,
            block_address: u32,
            data: &[Aligned<A, [u8; 512]>],
        ) -> Result<(), DeviceError> {
            self.ops.push(Op::Write {
                block: block_address,
                count: data.len(),
            });
            if self.fail_writes {
                return Err(DeviceError);
            }
            for (i, src) in data.iter().enumerate() {
                let start = (block_address as usize + i) * BLOCK;
                self.data[start..start + BLOCK].copy_from_slice(&src[..]);
            }
            Ok(())
        }

        async fn size(&mut self) -> Result<u64, DeviceError> {
            Ok(self.data.len() as u64)
        }
    }

    fn pattern(i: usize) -> u8 {
        (i % 251) as u8
    }

    fn stream(blocks: usize) -> BatchStream<MockDevice<A1>, 512> {
        BatchStream::new(MockDevice::patterned(blocks))
    }

    #[test]
    fn test_read_aligned_whole_buffer_is_one_multiblock_op() {
        let mut s = stream(8);
        let mut buf = vec![0u8; 8 * BLOCK];
        let n = block_on(s.read(&mut buf)).unwrap();
        assert_eq!(n, 8 * BLOCK);
        assert_eq!(s.inner.ops, vec![Op::Read { block: 0, count: 8 }]);
        assert!(buf.iter().enumerate().all(|(i, &b)| b == pattern(i)));
    }

    #[test]
    fn test_read_splits_head_span_tail() {
        let mut s = stream(8);
        let mut buf = vec![0u8; 412 + 2 * BLOCK + 200];
        block_on(s.seek(SeekFrom::Start(100))).unwrap();
        let n = block_on(s.read(&mut buf)).unwrap();
        assert_eq!(n, buf.len());
        assert_eq!(
            s.inner.ops,
            vec![
                Op::Read { block: 0, count: 1 },
                Op::Read { block: 1, count: 2 },
                Op::Read { block: 3, count: 1 },
            ]
        );
        assert!(buf.iter().enumerate().all(|(i, &b)| b == pattern(i + 100)));
    }

    #[test]
    fn test_sequential_small_reads_share_one_cache_load() {
        let mut s = stream(2);
        let mut first = [0u8; 64];
        let mut second = [0u8; 64];
        block_on(s.read(&mut first)).unwrap();
        block_on(s.read(&mut second)).unwrap();
        assert_eq!(s.inner.ops, vec![Op::Read { block: 0, count: 1 }]);
        assert!(second
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(i + 64)));
    }

    #[test]
    fn test_write_aligned_whole_buffer_is_one_multiblock_op() {
        let mut s = stream(8);
        let data = vec![0xAB; 4 * BLOCK];
        block_on(s.write(&data)).unwrap();
        assert_eq!(s.inner.ops, vec![Op::Write { block: 0, count: 4 }]);
        assert_eq!(&s.inner.data[..4 * BLOCK], &data[..]);
    }

    #[test]
    fn test_write_splits_head_span_tail_and_preserves_neighbours() {
        let mut s = stream(8);
        let payload = vec![0xAB; 412 + 2 * BLOCK + 200];
        block_on(s.seek(SeekFrom::Start(100))).unwrap();
        block_on(s.write(&payload)).unwrap();
        block_on(embedded_io_async::Write::flush(&mut s)).unwrap();
        assert_eq!(
            s.inner.ops,
            vec![
                Op::Read { block: 0, count: 1 },  // head RMW load
                Op::Write { block: 0, count: 1 }, // head flushed when full
                Op::Write { block: 1, count: 2 }, // middle span, one op
                Op::Read { block: 3, count: 1 },  // tail RMW load
                Op::Write { block: 3, count: 1 }, // explicit flush
            ]
        );
        let end = 100 + payload.len();
        assert!(s.inner.data[..100]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(i)));
        assert!(s.inner.data[100..end].iter().all(|&b| b == 0xAB));
        assert!(s.inner.data[end..]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(end + i)));
    }

    #[test]
    fn test_rmw_write_inside_one_block_preserves_neighbours() {
        let mut s = stream(4);
        block_on(s.seek(SeekFrom::Start(700))).unwrap();
        block_on(s.write(&[0xCD; 8])).unwrap();
        block_on(embedded_io_async::Write::flush(&mut s)).unwrap();
        assert_eq!(
            s.inner.ops,
            vec![
                Op::Read { block: 1, count: 1 },
                Op::Write { block: 1, count: 1 }
            ]
        );
        assert!(s.inner.data[512..700]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(512 + i)));
        assert!(s.inner.data[700..708].iter().all(|&b| b == 0xCD));
        assert!(s.inner.data[708..1024]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(708 + i)));
    }

    #[test]
    fn test_failed_flush_stays_dirty_and_retries() {
        let mut s = stream(2);
        block_on(s.write(&[0xEE; 10])).unwrap();
        s.inner.fail_writes = true;
        assert_eq!(
            block_on(embedded_io_async::Write::flush(&mut s)),
            Err(BatchStreamError::Io(DeviceError))
        );
        // The block stayed dirty: a retried flush writes it again and the
        // data lands.
        s.inner.fail_writes = false;
        block_on(embedded_io_async::Write::flush(&mut s)).unwrap();
        assert_eq!(
            s.inner.ops,
            vec![
                Op::Read { block: 0, count: 1 },  // RMW load
                Op::Write { block: 0, count: 1 }, // failed attempt
                Op::Write { block: 0, count: 1 }, // successful retry
            ]
        );
        assert!(s.inner.data[..10].iter().all(|&b| b == 0xEE));
    }

    #[test]
    fn test_flush_is_idempotent() {
        let mut s = stream(2);
        block_on(s.write(&[0xEE; 10])).unwrap();
        block_on(embedded_io_async::Write::flush(&mut s)).unwrap();
        block_on(embedded_io_async::Write::flush(&mut s)).unwrap();
        assert_eq!(
            s.inner.ops,
            vec![
                Op::Read { block: 0, count: 1 },
                Op::Write { block: 0, count: 1 }
            ]
        );
    }

    #[test]
    fn test_direct_read_flushes_overlapping_dirty_cache_first() {
        let mut s = stream(2);
        block_on(s.write(&[0x11; 10])).unwrap(); // dirty cache on block 0
        block_on(s.seek(SeekFrom::Start(0))).unwrap();
        let mut buf = vec![0u8; BLOCK];
        block_on(s.read(&mut buf)).unwrap();
        assert_eq!(
            s.inner.ops,
            vec![
                Op::Read { block: 0, count: 1 },  // RMW load for the write
                Op::Write { block: 0, count: 1 }, // flush forced by the read
                Op::Read { block: 0, count: 1 },  // the direct read itself
            ]
        );
        assert!(buf[..10].iter().all(|&b| b == 0x11));
        assert!(buf[10..]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(10 + i)));
    }

    #[test]
    fn test_direct_write_drops_overlapping_dirty_cache() {
        let mut s = stream(2);
        block_on(s.write(&[0x11; 10])).unwrap(); // dirty cache on block 0
        block_on(s.seek(SeekFrom::Start(0))).unwrap();
        let full = vec![0xCD; BLOCK];
        block_on(s.write(&full)).unwrap();
        block_on(embedded_io_async::Write::flush(&mut s)).unwrap();
        // The stale dirty block must never flush over the direct write.
        assert_eq!(
            s.inner.ops,
            vec![
                Op::Read { block: 0, count: 1 },
                Op::Write { block: 0, count: 1 }
            ]
        );
        assert!(s.inner.data[..BLOCK].iter().all(|&b| b == 0xCD));
        // And the invalidated cache must reload, not serve stale bytes.
        block_on(s.seek(SeekFrom::Start(0))).unwrap();
        let mut back = [0u8; 10];
        block_on(s.read(&mut back)).unwrap();
        assert_eq!(back, [0xCD; 10]);
    }

    #[test]
    fn test_misaligned_buffer_pointer_falls_back_to_cache() {
        let mut s: BatchStream<MockDevice<A4>, 512> = BatchStream::new(MockDevice::patterned(4));
        let mut backing = vec![0u8; 2 * BLOCK + 4];
        let skew = (4 - (backing.as_ptr() as usize % 4)) % 4 + 1; // ptr % 4 == 1
        let buf = &mut backing[skew..skew + 2 * BLOCK];
        let n = block_on(s.read(buf)).unwrap();
        assert_eq!(n, 2 * BLOCK);
        // No direct multi-block op — every block goes through the cache.
        assert_eq!(
            s.inner.ops,
            vec![
                Op::Read { block: 0, count: 1 },
                Op::Read { block: 1, count: 1 }
            ]
        );
        assert!(buf.iter().enumerate().all(|(i, &b)| b == pattern(i)));
    }

    #[test]
    fn test_seek_end_with_negative_delta_lands_before_end() {
        let mut s = stream(8);
        let pos = block_on(s.seek(SeekFrom::End(-96))).unwrap();
        assert_eq!(pos, 8 * BLOCK as u64 - 96);
        let mut buf = [0u8; 96];
        block_on(s.read(&mut buf)).unwrap();
        assert!(buf
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(8 * BLOCK - 96 + i)));
    }

    #[test]
    fn test_seek_before_zero_is_an_error() {
        let mut s = stream(2);
        assert_eq!(
            block_on(s.seek(SeekFrom::Current(-1))),
            Err(BatchStreamError::InvalidSeek)
        );
    }

    #[test]
    fn test_offset_past_block_address_space_is_an_error() {
        let mut s = stream(2);
        block_on(s.seek(SeekFrom::Start(u64::MAX - 3))).unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(
            block_on(s.read(&mut buf)),
            Err(BatchStreamError::OffsetOverflow)
        );
    }

    #[test]
    fn test_write_seek_read_write_roundtrip() {
        let mut s = stream(4);
        block_on(s.seek(SeekFrom::Start(524))).unwrap();
        block_on(s.write(&[b'B'; 512])).unwrap();
        block_on(embedded_io_async::Write::flush(&mut s)).unwrap();

        block_on(s.seek(SeekFrom::Start(0))).unwrap();
        let mut head = [0u8; 256];
        block_on(s.read(&mut head)).unwrap();
        assert!(head.iter().enumerate().all(|(i, &b)| b == pattern(i)));

        block_on(s.seek(SeekFrom::Start(524 + 512))).unwrap();
        block_on(s.write(&[b'C'; 512])).unwrap();
        block_on(embedded_io_async::Write::flush(&mut s)).unwrap();

        assert!(s.inner.data[524..1036].iter().all(|&b| b == b'B'));
        assert!(s.inner.data[1036..1548].iter().all(|&b| b == b'C'));
        assert!(s.inner.data[..524]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(i)));
        assert!(s.inner.data[1548..]
            .iter()
            .enumerate()
            .all(|(i, &b)| b == pattern(1548 + i)));
    }
}
