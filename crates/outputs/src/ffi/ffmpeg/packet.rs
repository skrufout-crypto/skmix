//! Bounded, per-muxer storage for packets retained by the native interleaver.
use std::{
    ffi::c_void,
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

use ffmpeg_sys_next as av;

pub(super) const PADDING: usize = av::AV_INPUT_BUFFER_PADDING_SIZE.unsigned_abs() as usize;

// Payload bytes, then maximum number of reusable allocations. Pools grow on
// demand up to 1216 KiB + 17 padding regions in total. Large or bursty frames
// use ordinary packets instead of permanently growing this reserve.
const CLASSES: [(usize, usize); 4] = [
    (8 * 1024, 8),
    (32 * 1024, 4),
    (128 * 1024, 4),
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
        Self(CLASSES.map(|(payload, slots)| {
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
        }))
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
