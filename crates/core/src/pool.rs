//! Bounded storage for exclusively writable and shared immutable frames.

use std::{
    fmt,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
        Arc,
    },
};

use bytemuck::{Pod, Zeroable};
use crossbeam_queue::ArrayQueue;

use crate::media::{ColorMatrix, ColorRange, FrameRate, PixelFormat, VideoFormat};

pub const BUFFER_ALIGNMENT: usize = 256;

#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C, align(256))]
struct AlignedBlock256([[u8; 64]; 4]);

struct AlignedBuffer {
    blocks: Box<[AlignedBlock256]>,
    len: usize,
}

impl AlignedBuffer {
    fn new(len: usize) -> Self {
        let count = len.div_ceil(BUFFER_ALIGNMENT);
        Self {
            blocks: vec![AlignedBlock256::zeroed(); count].into_boxed_slice(),
            len,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    pub capacity: usize,
    pub in_use: usize,
    pub peak_in_use: usize,
    pub total_acquires: u64,
    pub acquire_failures: u64,
}

#[repr(align(128))]
#[derive(Default)]
struct Padded<T>(T);

struct PoolInner {
    name: &'static str,
    // Both queues together hold at most capacity items. Only a writer takes
    // ownership of an entry. Readers share a preallocated Arc with pending.
    free: ArrayQueue<Arc<PooledBuffer>>,
    pending: ArrayQueue<Arc<PooledBuffer>>,
    in_use: Padded<AtomicUsize>,
    peak: Padded<AtomicUsize>,
    acquires: Padded<AtomicU64>,
    failures: Padded<AtomicU64>,
}

impl PoolInner {
    fn release(&self, buffer: Arc<PooledBuffer>) {
        self.in_use.0.fetch_sub(1, Relaxed);
        // The returned entry was removed from free before it could arrive here.
        let _ = self.free.push(buffer);
    }

    fn reclaim(&self) {
        // Bound each pass even when a reader keeps its frame indefinitely.
        for _ in 0..self.pending.len() {
            let Some(mut buffer) = self.pending.pop() else {
                break;
            };
            // Includes weak observers. Never recycle storage visible to readers.
            if Arc::get_mut(&mut buffer).is_some() {
                self.release(buffer);
            } else {
                let _ = self.pending.push(buffer);
            }
        }
    }
}

#[derive(Clone)]
pub struct FramePool(Arc<PoolInner>);

impl FramePool {
    /// Allocates payloads and shared ownership records once.
    ///
    /// # Panics
    /// Capacity and buffer size must be nonzero and fit in addressable memory.
    #[must_use]
    pub fn new(name: &'static str, capacity: usize, buffer_size: usize) -> Self {
        assert!(capacity > 0 && buffer_size > 0);
        let free = ArrayQueue::new(capacity);
        for _ in 0..capacity {
            let storage = Contents::Storage(AlignedBuffer::new(buffer_size));
            let _ = free.push(Arc::new(PooledBuffer(storage)));
        }
        Self(Arc::new(PoolInner {
            name,
            free,
            pending: ArrayQueue::new(capacity),
            in_use: Padded::default(),
            peak: Padded::default(),
            acquires: Padded::default(),
            failures: Padded::default(),
        }))
    }

    #[must_use]
    pub fn name(&self) -> &'static str {
        self.0.name
    }

    /// Never waits for a reader. Write the payload, then call
    /// [`PooledBuffer::into_shared`] to publish without allocating an Arc.
    #[must_use]
    pub fn try_acquire(&self) -> Option<PooledBuffer> {
        let pool = &self.0;
        pool.reclaim();
        let Some(buffer) = pool.free.pop() else {
            pool.failures.0.fetch_add(1, Relaxed);
            return None;
        };
        let used = pool.in_use.0.fetch_add(1, Relaxed) + 1;
        pool.peak.0.fetch_max(used, Relaxed);
        pool.acquires.0.fetch_add(1, Relaxed);
        Some(PooledBuffer(Contents::Lease {
            pool: Arc::clone(pool),
            buffer: Some(buffer),
        }))
    }

    /// Read-only acquisition. Contents are reused, not cleared between leases.
    #[must_use]
    pub fn try_acquire_shared(&self) -> Option<Arc<PooledBuffer>> {
        self.try_acquire().map(PooledBuffer::into_shared)
    }

    /// Reaps released shared slots first. Counters are approximate during races
    /// and exact once all producers and consumers have stopped.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        let pool = &self.0;
        pool.reclaim();
        PoolStats {
            capacity: pool.free.capacity(),
            in_use: pool.in_use.0.load(Relaxed),
            peak_in_use: pool.peak.0.load(Relaxed),
            total_acquires: pool.acquires.0.load(Relaxed),
            acquire_failures: pool.failures.0.load(Relaxed),
        }
    }
}

// Storage never refers back to PoolInner. This breaks ownership cycles, and
// also lets a shared frame survive destruction of the last pool handle.
enum Contents {
    Storage(AlignedBuffer),
    Lease {
        pool: Arc<PoolInner>,
        buffer: Option<Arc<PooledBuffer>>,
    },
}

pub struct PooledBuffer(Contents);

impl fmt::Debug for PooledBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PooledBuffer")
            .field("len", &self.len())
            .finish_non_exhaustive()
    }
}

impl PooledBuffer {
    #[must_use]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        match &self.0 {
            Contents::Storage(data) => &bytemuck::cast_slice(&data.blocks)[..data.len],
            Contents::Lease { buffer, .. } => buffer.as_ref().map_or(&[], |b| b.as_slice()),
        }
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        match &mut self.0 {
            Contents::Storage(data) => &mut bytemuck::cast_slice_mut(&mut data.blocks)[..data.len],
            Contents::Lease { buffer, .. } => buffer
                .as_mut()
                .and_then(Arc::get_mut)
                .map_or(&mut [], Self::as_mut_slice),
        }
    }

    /// Transfers a writable lease to zero or more readers. The pool keeps
    /// one Arc and checks for uniqueness at the next acquisition or stats read.
    #[must_use]
    pub fn into_shared(mut self) -> Arc<Self> {
        if let Contents::Lease { pool, buffer } = &mut self.0 {
            if let Some(data) = buffer.take() {
                let _ = pool.pending.push(Arc::clone(&data));
                return data;
            }
        }
        // Only reachable if the caller unwrapped the last Arc after destroying
        // the pool. There is no longer an ownership record to reuse.
        Arc::new(self)
    }
}

impl Drop for PooledBuffer {
    fn drop(&mut self) {
        if let Contents::Lease { pool, buffer } = &mut self.0 {
            if let Some(data) = buffer.take() {
                pool.release(data);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSpec {
    pub name: &'static str,
    pub capacity: usize,
    pub buffer_size: usize,
}

impl PoolSpec {
    #[must_use]
    pub fn build(self) -> FramePool {
        FramePool::new(self.name, self.capacity, self.buffer_size)
    }

    #[must_use]
    pub const fn payload_bytes(self) -> usize {
        self.capacity * self.buffer_size.div_ceil(BUFFER_ALIGNMENT) * BUFFER_ALIGNMENT
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PoolPresets {
    pub inputs: [PoolSpec; 4],
    pub program_nv12: PoolSpec,
    pub program_uyvy: PoolSpec,
    pub audio: PoolSpec,
}

impl PoolPresets {
    /// Returns sizes only. Allocate each selected pool with [`PoolSpec::build`].
    ///
    /// # Panics
    /// Only if a built-in 1080p format becomes invalid.
    #[must_use]
    pub fn for_sports_1080p() -> Self {
        let size = |pixel_format| {
            VideoFormat {
                width: 1920,
                height: 1080,
                pixel_format,
                color_matrix: ColorMatrix::Bt709,
                color_range: ColorRange::Limited,
                source_fps: None,
            }
            .compute_layout(BUFFER_ALIGNMENT)
            .expect("fixed 1080p layout")
            .total_bytes
        };
        let buffer_size = size(PixelFormat::Rgba8).max(size(PixelFormat::V210));
        Self {
            inputs: ["input-0", "input-1", "input-2", "input-3"].map(|name| PoolSpec {
                name,
                capacity: 4,
                buffer_size,
            }),
            program_nv12: PoolSpec {
                name: "program-nv12",
                capacity: 4,
                buffer_size: size(PixelFormat::Nv12),
            },
            program_uyvy: PoolSpec {
                name: "program-uyvy",
                capacity: 4,
                buffer_size: size(PixelFormat::Uyvy422),
            },
            audio: PoolSpec {
                name: "audio",
                capacity: 64,
                buffer_size: FrameRate::Fps25.samples_per_frame_48k() * 2 * size_of::<f32>(),
            },
        }
    }

    #[must_use]
    pub fn total_payload_bytes(&self) -> usize {
        self.inputs
            .iter()
            .copied()
            .map(PoolSpec::payload_bytes)
            .sum::<usize>()
            + self.program_nv12.payload_bytes()
            + self.program_uyvy.payload_bytes()
            + self.audio.payload_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_aligned_and_reusable() {
        let pool = FramePool::new("test", 4, 257);
        let mut leases: Vec<_> = (0..4).map(|_| pool.try_acquire().unwrap()).collect();
        for lease in &mut leases {
            assert_eq!(lease.len(), 257);
            assert_eq!(lease.as_slice().as_ptr() as usize % 256, 0);
            lease.as_mut_slice()[256] = 4;
        }
        assert!(pool.try_acquire().is_none());
        assert_eq!(
            pool.stats(),
            PoolStats {
                capacity: 4,
                in_use: 4,
                peak_in_use: 4,
                total_acquires: 4,
                acquire_failures: 1
            }
        );
        drop(leases);
        assert_eq!(pool.stats().in_use, 0);
        assert_eq!(pool.try_acquire().unwrap().as_slice()[256], 4);
    }

    #[test]
    fn never_reissue_an_observed_frame() {
        let pool = FramePool::new("test", 1, 16);
        let mut writer = pool.try_acquire().unwrap();
        writer.as_mut_slice()[3] = 7;
        let frame = writer.into_shared();
        let reader = Arc::clone(&frame);
        drop(frame);
        assert!(pool.try_acquire().is_none());
        assert_eq!(reader.as_slice()[3], 7);
        let observer = Arc::downgrade(&reader);
        drop(reader);
        assert!(pool.try_acquire().is_none());
        drop(observer);
        assert_eq!(pool.stats().in_use, 0);
        assert!(pool.try_acquire().is_some());
    }

    #[test]
    fn pool_can_shutdown_before_frames() {
        let pool = FramePool::new("test", 2, 256);
        let mut writer = pool.try_acquire().unwrap();
        let shared = pool.try_acquire_shared().unwrap();
        drop(pool);
        writer.as_mut_slice()[0] = 9;
        assert_eq!(writer.as_slice()[0], 9);
        drop(writer);
        assert_eq!(shared.len(), 256);
    }

    #[test]
    fn preset_does_not_allocate_the_frames() {
        let preset = PoolPresets::for_sports_1080p();
        assert_eq!(preset.inputs[0].buffer_size, 8_294_400);
        assert_eq!(preset.program_nv12.buffer_size, 3_317_760);
        assert_eq!(preset.program_uyvy.buffer_size, 4_147_200);
        assert_eq!(preset.audio.buffer_size, 15_360);
        assert_eq!(preset.total_payload_bytes(), 163_553_280);
    }
}
