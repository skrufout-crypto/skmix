use std::{io, mem, ptr, slice, time::Duration};

use v4l::{
    buffer::Type,
    v4l2::{
        ioctl, mmap, munmap,
        vidioc::{
            VIDIOC_DQBUF, VIDIOC_QBUF, VIDIOC_QUERYBUF, VIDIOC_REQBUFS, VIDIOC_STREAMOFF,
            VIDIOC_STREAMON,
        },
    },
    v4l_sys::{v4l2_buffer, v4l2_requestbuffers},
    Device, Memory,
};

const VIDEO: u32 = Type::VideoCapture as u32;

struct Mapping {
    address: *mut u8,
    size: usize,
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: Each successful mmap is owned by one Mapping. Streaming
        // has been stopped and no dequeued slice can outlive its borrow.
        unsafe {
            let _ = munmap(self.address.cast(), self.size);
        }
    }
}

pub(super) struct Buffers {
    mappings: Vec<Mapping>,
    device: Device,
}

fn request(index: u32) -> v4l2_buffer {
    // SAFETY: This Linux UAPI record contains only integers and raw unions.
    // Reserved fields must be zero and the MMAP member is selected below.
    let mut buffer: v4l2_buffer = unsafe { mem::zeroed() };
    buffer.type_ = VIDEO;
    buffer.memory = Memory::Mmap as u32;
    buffer.index = index;
    buffer
}

impl Buffers {
    pub(super) fn start(device: Device) -> io::Result<Self> {
        let fd = device.handle().fd();
        // SAFETY: The zeroed UAPI record has valid integer fields and zeroed
        // reserved bytes. The live nonblocking fd owns the returned buffers.
        let count = unsafe {
            let mut req: v4l2_requestbuffers = mem::zeroed();
            req.type_ = VIDEO;
            req.memory = Memory::Mmap as u32;
            req.count = 4;
            ioctl(fd, VIDIOC_REQBUFS, (&raw mut req).cast())?;
            req.count
        };
        let mut stream = Self {
            mappings: Vec::new(),
            device,
        };
        for index in 0..count {
            let mut buf = request(index);
            // SAFETY: QUERYBUF initialized the MMAP offset and length for
            // this index. The kernel supplies both values for this device.
            // Transfer mapping ownership before the fallible enqueue.
            unsafe {
                ioctl(fd, VIDIOC_QUERYBUF, (&raw mut buf).cast())?;
                let size = buf.length as usize;
                let address = mmap(
                    ptr::null_mut(),
                    size,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    i64::from(buf.m.offset),
                )?;
                stream.mappings.push(Mapping {
                    address: address.cast(),
                    size,
                });
                ioctl(fd, VIDIOC_QBUF, (&raw mut buf).cast())?;
            }
        }
        let mut kind = VIDEO;
        // SAFETY: The device owns the requested queue and all buffers have
        // been mapped and enqueued. The ioctl reads this u32 synchronously.
        unsafe {
            ioctl(fd, VIDIOC_STREAMON, (&raw mut kind).cast())?;
        }
        Ok(stream)
    }

    pub(super) fn read<T>(
        &mut self,
        timeout: Duration,
        copy: impl FnOnce(&[u8]) -> T,
    ) -> io::Result<T> {
        let handle = self.device.handle();
        let millis = i32::try_from(timeout.as_millis()).unwrap_or(i32::MAX);
        if handle.poll(libc::POLLIN, millis)? == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let mut buf = request(0);
        // SAFETY: DQBUF transfers a single filled slot to us. The descriptor
        // is initialized for this device's nonblocking single-planar queue.
        unsafe {
            ioctl(handle.fd(), VIDIOC_DQBUF, (&raw mut buf).cast())?;
        }
        let Some(mapping) = self.mappings.get(buf.index as usize) else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let used = buf.bytesused as usize;
        if used > mapping.size || mapping.address.is_null() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: This slot is dequeued, has a checked initialized prefix and
        // cannot be requeued during copy. Its slice cannot escape the closure.
        let data = unsafe { slice::from_raw_parts(mapping.address, used) };
        let result = copy(data);
        // SAFETY: No view of the dequeued slot remains. QBUF returns it
        // exactly once, including when the copy returned a pool error.
        unsafe {
            ioctl(handle.fd(), VIDIOC_QBUF, (&raw mut buf).cast())?;
        }
        Ok(result)
    }
}

impl Drop for Buffers {
    fn drop(&mut self) {
        let mut kind = VIDEO;
        // SAFETY: Even a partial setup owns the fd until all mappings drop.
        // On unplug STREAMOFF may report ENODEV. Unmap and close regardless.
        unsafe {
            let _ = ioctl(
                self.device.handle().fd(),
                VIDIOC_STREAMOFF,
                (&raw mut kind).cast(),
            );
        }
    }
}
