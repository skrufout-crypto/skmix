//! Bounded, per-muxer storage for packets retained by the native interleaver.
use std::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use ffmpeg_sys_next as av;
use skmix_core::MediaError;

pub(super) const PADDING: usize = av::AV_INPUT_BUFFER_PADDING_SIZE.unsigned_abs() as usize;

// Attach the new decoder configuration to the first changed IDR, preserving
// the interleaver's ordering and the framing selected for that same packet.
pub(super) fn set_header(out: &mut av::AVPacket, data: &[u8]) -> Result<(), MediaError> {
    let len = data.len();
    // SAFETY: The worker owns this initialized packet exclusively. FFmpeg
    // allocates and owns the side data until the packet is consumed or unref'd.
    let side = unsafe {
        av::av_packet_new_side_data(
            out,
            av::AVPacketSideDataType::AV_PKT_DATA_NEW_EXTRADATA,
            len,
        )
    };
    if side.is_null() {
        return Err(MediaError::PoolExhausted);
    }
    // SAFETY: FFmpeg allocated len writable bytes for the packet. The
    // independent header slice has exactly len readable bytes.
    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), side, len) };
    Ok(())
}

// At 60p a 250 ms interleave window can retain 15 video frames and
// 12 AAC packets. Keep AAC and tiny static-scene frames out of the
// middle classes. After a cut, alternating large P and small B frames
// can occupy eight 128 KiB slots before the audio catches up.
// The 512 KiB overflow slot remains lazy. Total cap 2112 KiB + padding.
const PREROLL: [usize; 5] = [24, 12, 8, 8, 0];
const CLASSES: [(usize, usize); 5] = [
    (2 * 1024, 32),
    (8 * 1024, 16),
    (32 * 1024, 12),
    (128 * 1024, 8),
    (512 * 1024, 1),
];

extern "C" fn allocate(opaque: *mut c_void, size: usize) -> *mut av::AVBufferRef {
    // SAFETY: Each pool owns one boxed counter until release_budget runs.
    // The allocator is called only on a pool miss, never on a recycled slot.
    let remaining = unsafe { &*opaque.cast::<AtomicUsize>() };
    let mut available = remaining.load(Ordering::Relaxed);
    loop {
        let Some(next) = available.checked_sub(1) else {
            return ptr::null_mut();
        };
        match remaining.compare_exchange_weak(available, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => break,
            Err(current) => available = current,
        }
    }
    // SAFETY: The requested size includes padding. The pool takes ownership
    // of the returned reference and recycles its storage on the final unref.
    let buffer = unsafe { av::av_buffer_alloc(size) };
    if buffer.is_null() {
        remaining.fetch_add(1, Ordering::Relaxed);
    }
    buffer
}

extern "C" fn release_budget(opaque: *mut c_void) {
    // SAFETY: Called once after pool shutdown and release of its last buffer,
    // or directly on initialization failure before ownership was transferred.
    unsafe { drop(Box::from_raw(opaque.cast::<AtomicUsize>())) };
}

pub(super) struct PacketPools([*mut av::AVBufferPool; CLASSES.len()]);

impl PacketPools {
    pub(super) fn new() -> Self {
        let pools = Self(CLASSES.map(|(payload, slots)| {
            let budget = Box::into_raw(Box::new(AtomicUsize::new(slots))).cast();
            // SAFETY: The opaque allocation stays valid even if an AVBufferRef
            // outlives this wrapper. Both callbacks have the native pool ABI.
            let pool = unsafe {
                av::av_buffer_pool_init2(
                    payload + PADDING,
                    budget,
                    Some(allocate),
                    Some(release_budget),
                )
            };
            if pool.is_null() {
                release_budget(budget);
            }
            pool
        }));
        pools.preroll();
        pools
    }

    fn preroll(&self) {
        for ((size, limit), count) in CLASSES.into_iter().zip(PREROLL) {
            let mut held = [ptr::null_mut(); 32];
            for slot in held.iter_mut().take(count.min(limit)) {
                *slot = self.take(size);
                if slot.is_null() {
                    break;
                }
            }
            // Return the entire batch together. Releasing after each take
            // would exercise just one slot instead of the interleaver depth.
            for slot in held.iter_mut().filter(|slot| !slot.is_null()) {
                // SAFETY: Each successful take owns a distinct AVBufferRef
                // until this unref, including on partial allocation failure.
                unsafe { av::av_buffer_unref(slot) };
            }
        }
    }

    /// Transfer one native buffer reference to the caller's packet. A null
    /// result requests a one-off allocation, including when a class is full.
    pub(super) fn take(&self, len: usize) -> *mut av::AVBufferRef {
        let Some(index) = CLASSES.iter().position(|&(size, _)| len <= size) else {
            return ptr::null_mut();
        };
        let pool = self.0[index];
        if pool.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: The pool remains initialized throughout this borrow. A
        // non-null result has exclusive writable storage for len + PADDING.
        unsafe { av::av_buffer_pool_get(pool) }
    }
}

impl Drop for PacketPools {
    fn drop(&mut self) {
        for pool in &mut self.0 {
            // SAFETY: Each pool is uninitialized once. Null is accepted, and
            // FFmpeg defers final destruction while references remain in use.
            unsafe { av::av_buffer_pool_uninit(pool) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lease(*mut av::AVBufferRef);

    impl Lease {
        fn address(&self, len: usize) -> *mut u8 {
            // SAFETY: The guard owns this reference until Drop. Only the
            // initialized descriptor is inspected, never the payload.
            let buffer = unsafe { self.0.as_ref() }.expect("missing pooled allocation");
            assert_eq!(buffer.size, len + PADDING);
            buffer.data
        }
    }

    impl Drop for Lease {
        fn drop(&mut self) {
            // SAFETY: Each successful checkout created one owned reference.
            // A null checkout is also accepted by av_buffer_unref.
            unsafe { av::av_buffer_unref(&raw mut self.0) };
        }
    }

    #[test]
    fn steady_interleaver_depth_reuses_the_same_storage() {
        let pools = PacketPools::new();
        for ((size, limit), count) in CLASSES.into_iter().zip(PREROLL) {
            assert!(count <= limit && count <= 32);
            let checkout = || {
                let held: Vec<_> = (0..count).map(|_| Lease(pools.take(size))).collect();
                let mut pointers: Vec<_> = held.iter().map(|b| b.address(size)).collect();
                pointers.sort_unstable();
                pointers.dedup();
                assert_eq!(pointers.len(), count);
                pointers
            };
            let first = checkout();
            for _ in 0..10 {
                assert_eq!(checkout(), first);
            }
        }
    }

    #[test]
    fn cut_burst_and_aac_fit_without_one_off_allocations() {
        let pools = PacketPools::new();
        assert_eq!(
            CLASSES.iter().map(|(n, count)| n * count).sum::<usize>(),
            2112 * 1024
        );
        for _ in 0..16 {
            let mut held = Vec::new();
            for bytes in [512; 12].into_iter().chain([
                84_238, 65_274, 3_467, 77_188, 2_924, 64_534, 2_720, 64_913, 3_455, 63_775, 2_703,
                62_544, 3_042, 60_000, 3_184,
            ]) {
                let slot = Lease(pools.take(bytes));
                assert!(!slot.0.is_null());
                held.push(slot);
            }
        }
    }

    #[test]
    fn bounded_classes_recycle_and_keep_live_references_after_shutdown() {
        let pools = PacketPools::new();
        assert!(Lease(pools.take(512 * 1024 + 1)).0.is_null());
        let mut held = Vec::new();
        for (size, count) in CLASSES {
            for _ in 0..count {
                let lease = Lease(pools.take(size));
                assert!(!lease.address(size).is_null());
                held.push(lease);
            }
            assert!(Lease(pools.take(size)).0.is_null());
            let last = held.pop().unwrap();
            let storage = last.address(size);
            drop(last);
            let recycled = Lease(pools.take(size - 1));
            assert_eq!(recycled.address(size), storage);
            held.push(recycled);
        }
        drop(pools);
        assert!(!held.last().unwrap().address(512 * 1024).is_null());
    }
}
