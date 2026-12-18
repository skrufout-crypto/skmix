//! Fixed native bitstream storage for H.264 NVENC. An `AVBufferPool` checkout
//! transfers a unique writable ref, even when the encoder requests `FLAG_REF`.
//! The pool recycles the allocation only after the last packet ref is gone.
use super::{av, Codec};
use std::{
    ffi::c_void,
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering},
        Arc,
    },
};

const SMALL: usize = 64 * 1024;
const LARGE: usize = 256 * 1024;
const PADDING: usize = av::AV_INPUT_BUFFER_PADDING_SIZE.unsigned_abs() as usize;

extern "C" fn allocate_once(opaque: *mut c_void, size: usize) -> *mut av::AVBufferRef {
    // SAFETY: Each pool retains one boxed allocation permit until release_permit.
    let Some(available) = (unsafe { opaque.cast::<AtomicBool>().as_ref() }) else {
        return ptr::null_mut();
    };
    if !available.swap(false, Ordering::Relaxed) {
        return ptr::null_mut();
    }
    // SAFETY: The pool supplied the fixed size, including FFmpeg padding.
    let buf = unsafe { av::av_buffer_alloc(size) };
    if buf.is_null() {
        available.store(true, Ordering::Relaxed);
    }
    buf
}

extern "C" fn release_permit(opaque: *mut c_void) {
    if !opaque.is_null() {
        // SAFETY: Reclaim the unique permit on init failure or final native
        // pool destruction, which may be after the owning codec was dropped.
        unsafe { drop(Box::from_raw(opaque.cast::<AtomicBool>())) };
    }
}

// Sharing is confined to the thread-safe native pool API. Only Drop mutates
// the handle, after avcodec_free_context has stopped all encoder callbacks.
struct Pool(AtomicPtr<av::AVBufferPool>);

impl Pool {
    fn new(capacity: usize) -> Self {
        let permit = Box::into_raw(Box::new(AtomicBool::new(true))).cast();
        // SAFETY: The two constant sizes leave room for padding. Callbacks
        // access only the allocation permit owned by this native pool.
        let pool = unsafe {
            av::av_buffer_pool_init2(
                capacity + PADDING,
                permit,
                Some(allocate_once),
                Some(release_permit),
            )
        };
        if pool.is_null() {
            release_permit(permit);
        }
        Self(AtomicPtr::new(pool))
    }

    fn take(&self) -> *mut av::AVBufferRef {
        let pool = self.0.load(Ordering::Relaxed);
        if pool.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: The borrowed owner outlives checkout. FFmpeg synchronizes
        // recycling across threads. A second allocation is refused on a miss.
        unsafe { av::av_buffer_pool_get(pool) }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: This pool has one owner. Null is allowed. FFmpeg defers
        // the final free until any outstanding packet refs are released.
        unsafe { av::av_buffer_pool_uninit(self.0.get_mut()) };
    }
}

pub(super) struct Buffers {
    small: Pool,
    large: Pool,
    served: AtomicUsize,
    fallback: AtomicUsize,
}

impl Buffers {
    fn new() -> Self {
        Self {
            small: Pool::new(SMALL),
            large: Pool::new(LARGE),
            served: AtomicUsize::new(0),
            fallback: AtomicUsize::new(0),
        }
    }

    pub(super) fn install(codec: &mut Codec) {
        // SAFETY: Codec::new resolved the static h264_nvenc descriptor. Only
        // a fresh context created from that descriptor reaches this function.
        let caps = unsafe { (*codec.descriptor).capabilities };
        if u32::from_ne_bytes(caps.to_ne_bytes()) & av::AV_CODEC_CAP_DR1 == 0
            || codec.nvenc.is_some()
            || !codec.context().opaque.is_null()
        {
            return;
        }
        let buffers = Arc::new(Self::new());
        let ctx = codec.context();
        ctx.opaque = Arc::as_ptr(&buffers).cast_mut().cast();
        ctx.get_encode_buffer = Some(get_buffer);
        codec.nvenc = Some(buffers);
    }

    fn fill(&self, packet: &mut av::AVPacket) -> bool {
        let Ok(len) = usize::try_from(packet.size) else {
            return false;
        };
        if len == 0 || len > LARGE || !packet.buf.is_null() || !packet.data.is_null() {
            return false;
        }
        let pool = if len <= SMALL {
            &self.small
        } else {
            &self.large
        };
        let mut buf = pool.take();
        if buf.is_null() {
            return false;
        }
        // SAFETY: This AVBufferRef belongs to the checkout until transferred
        // to the packet. Its writable allocation covers payload and padding.
        // Overwrite the padding even after reusing a larger previous packet.
        unsafe {
            let data = (*buf).data;
            if data.is_null() || (*buf).size < len + PADDING || av::av_buffer_is_writable(buf) != 1
            {
                av::av_buffer_unref(&raw mut buf);
                return false;
            }
            data.add(len).write_bytes(0, PADDING);
            packet.buf = buf;
            packet.data = data;
        }
        true
    }
}

impl Drop for Buffers {
    fn drop(&mut self) {
        tracing::info!(
            pooled = self.served.load(Ordering::Relaxed),
            fallback = self.fallback.load(Ordering::Relaxed),
            "NVENC bitstream buffer checkouts"
        );
    }
}

extern "C" fn get_buffer(
    ctx: *mut av::AVCodecContext,
    packet: *mut av::AVPacket,
    flags: i32,
) -> i32 {
    if ctx.is_null() || packet.is_null() {
        return av::AVERROR(libc::EINVAL);
    }
    // SAFETY: FFmpeg provides a live encoder context and an exclusive output
    // packet. Opaque is the immutable Arc pointee installed above. The owner
    // retains it until after FFmpeg has finished every callback.
    unsafe {
        let pkt = &mut *packet;
        if pkt.size < 0
            || pkt.size > i32::MAX - av::AV_INPUT_BUFFER_PADDING_SIZE
            || !pkt.buf.is_null()
            || !pkt.data.is_null()
        {
            return av::AVERROR(libc::EINVAL);
        }
        if let Some(buffers) = (*ctx).opaque.cast::<Buffers>().as_ref() {
            if buffers.fill(pkt) {
                buffers.served.fetch_add(1, Ordering::Relaxed);
                return 0;
            }
            buffers.fallback.fetch_add(1, Ordering::Relaxed);
        }
        av::avcodec_default_get_encode_buffer(ctx, packet, flags)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Packet(*mut av::AVPacket);

    impl Packet {
        fn new() -> Self {
            // SAFETY: Allocation returns a fresh AVPacket or null.
            let p = unsafe { av::av_packet_alloc() };
            assert!(!p.is_null());
            Self(p)
        }

        fn request(&mut self, len: i32) -> &mut av::AVPacket {
            // SAFETY: This test helper owns its non-null packet exclusively.
            unsafe {
                av::av_packet_unref(self.0);
                (*self.0).size = len;
                &mut *self.0
            }
        }
    }

    impl Drop for Packet {
        fn drop(&mut self) {
            // SAFETY: Release the packet and its final reference exactly once.
            unsafe { av::av_packet_free(&raw mut self.0) };
        }
    }

    #[test]
    fn shorter_reuse_has_clean_padding_and_preserves_metadata() {
        let buffers = Buffers::new();
        let mut packet = Packet::new();
        let first = packet.request(i32::try_from(SMALL).unwrap());
        assert!(buffers.fill(first));
        let base = first.data;
        // SAFETY: A successful checkout includes the full requested payload.
        unsafe {
            assert_eq!(av::av_buffer_is_writable(first.buf), 1);
            base.write_bytes(0xa5, SMALL);
        }
        let next = packet.request(17);
        next.pts = 42;
        assert!(buffers.fill(next));
        assert_eq!(next.data, base);
        assert_eq!((next.size, next.pts), (17, 42));
        // SAFETY: fill initialized the padding immediately after the payload.
        let tail = unsafe { std::slice::from_raw_parts(next.data.add(17), PADDING) };
        assert_eq!(tail, &[0; PADDING]);
    }

    #[test]
    fn retained_reference_blocks_only_its_class_and_survives_close() {
        let buffers = Buffers::new();
        let mut packet = Packet::new();
        let first = packet.request(25);
        assert!(buffers.fill(first));
        // SAFETY: Write one byte into a 25-byte checkout before sharing it.
        // Clone into a second owned packet to simulate delayed consumption.
        let retained = unsafe {
            first.data.write(123);
            let cloned = av::av_packet_clone(packet.0);
            assert!(!cloned.is_null());
            Packet(cloned)
        };
        assert!(!buffers.fill(packet.request(1)));
        assert!(buffers.fill(packet.request(i32::try_from(LARGE).unwrap())));
        assert!(!buffers.fill(packet.request(i32::try_from(LARGE + 1).unwrap())));
        drop(buffers);
        // SAFETY: The cloned packet still holds the original allocation.
        assert_eq!(unsafe { (*retained.0).data.read() }, 123);
    }

    #[test]
    fn rejects_invalid_requests_and_never_overwrites_a_live_packet() {
        let buffers = Buffers::new();
        let mut packet = Packet::new();
        for len in [-1, 0, i32::MAX] {
            let pkt = packet.request(len);
            assert!(!buffers.fill(pkt));
            assert!(pkt.buf.is_null() && pkt.data.is_null());
        }
        let pkt = packet.request(5);
        assert!(buffers.fill(pkt));
        let original = pkt.buf;
        assert!(!buffers.fill(pkt));
        assert_eq!(pkt.buf, original);
        assert_eq!(
            get_buffer(ptr::null_mut(), packet.0, 0),
            av::AVERROR(libc::EINVAL)
        );
    }
}
