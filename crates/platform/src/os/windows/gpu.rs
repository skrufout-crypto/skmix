//! Windows GPU Engine utilization without PDH's per-instance formatting.
//! Keep only the two latest `PerfLib` snapshots. Instances appear/disappear
//! when a graphics context changes, so match by ID and full UTF-16 name.
use std::{
    mem::{offset_of, size_of},
    ops::Range,
    ptr::{null, null_mut},
};

use super::Sample;
use windows_sys::{
    core::GUID,
    Win32::{
        Foundation::HANDLE,
        System::Performance::{
            PerfAddCounters, PerfCloseQueryHandle, PerfOpenQueryHandle, PerfQueryCounterData,
            PERF_COUNTER_DATA, PERF_COUNTER_HEADER, PERF_COUNTER_IDENTIFIER, PERF_DATA_HEADER,
            PERF_INSTANCE_HEADER, PERF_MULTIPLE_INSTANCES, PERF_MULTI_INSTANCES,
        },
    },
};

// dxgmms2 GPU Engine counter set. Counter 2 is Utilization Percentage
// (PERF_100NSEC_TIMER), with numerator and elapsed time both in 100 ns.
const ENGINE: GUID = GUID::from_u128(0x978c167d_4764_4d9c_9824_14747351dc81);
const MAX_BYTES: usize = 1024 * 1024;
const MAX_ENGINES: usize = 8192;

#[repr(C, align(8))]
struct Wildcard {
    counter: PERF_COUNTER_IDENTIFIER,
    instance: [u16; 4],
}

struct Query(usize);

impl Query {
    fn open() -> Option<Self> {
        let mut handle = null_mut();
        // SAFETY: null selects local counters and handle is a writable output.
        if unsafe { PerfOpenQueryHandle(null(), &raw mut handle) } != 0 || handle.is_null() {
            return None;
        }
        let query = Self(handle as usize);
        let size = u32::try_from(size_of::<Wildcard>()).ok()?;
        let mut id = Wildcard {
            counter: PERF_COUNTER_IDENTIFIER {
                CounterSetGuid: ENGINE,
                Status: 0,
                Size: size,
                CounterId: 2,
                InstanceId: u32::MAX,
                Index: 0,
                Reserved: 0,
            },
            instance: [u16::from(b'*'), 0, 0, 0],
        };
        // SAFETY: the live query copies the aligned identifier including the
        // NUL-terminated instance and padding. PerfLib writes Status in place.
        let rc = unsafe { PerfAddCounters(handle, (&raw mut id).cast(), size) };
        (rc == 0 && id.counter.Status == 0).then_some(query)
    }

    fn read(&self, bytes: &mut [u8]) -> Option<usize> {
        if bytes.as_ptr().align_offset(8) != 0 || bytes.len() < size_of::<PERF_DATA_HEADER>() {
            return None;
        }
        let size = u32::try_from(bytes.len()).ok()?;
        let mut written = 0;
        // SAFETY: the caller passes a writable, eight-byte aligned block,
        // its exact size and a separate output. The query stays live.
        let rc = unsafe {
            PerfQueryCounterData(
                self.0 as HANDLE,
                bytes.as_mut_ptr().cast(),
                size,
                &raw mut written,
            )
        };
        (rc == 0 && written <= size).then_some(written as usize)
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        // SAFETY: successful PerfOpenQueryHandle transferred sole ownership.
        unsafe { PerfCloseQueryHandle(self.0 as HANDLE) };
    }
}

struct Entry {
    id: u32,
    name: Range<usize>,
    busy: u64,
}

struct Snapshot {
    bytes: Vec<u8>,
    entries: Vec<Entry>,
    stamp: u64,
}

fn number(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

impl Snapshot {
    fn new() -> Self {
        Self {
            bytes: vec![0; MAX_BYTES + 7],
            entries: Vec::with_capacity(MAX_ENGINES),
            stamp: 0,
        }
    }

    fn read(&mut self, query: &Query) -> Option<()> {
        let start = self.bytes.as_ptr().align_offset(8);
        let block = self.bytes.get_mut(start..)?.get_mut(..MAX_BYTES)?;
        let size = query.read(block)?;
        self.parse(start, size)
    }

    // Only read checked slices. A single wildcard instance request returns
    // one counter header, then PERF_MULTI_INSTANCES with a name and a
    // PERF_COUNTER_DATA record per engine. Sizes include alignment padding.
    fn parse(&mut self, start: usize, size: usize) -> Option<()> {
        let block = self.bytes.get(start..)?.get(..size)?;
        let stamp = offset_of!(PERF_DATA_HEADER, PerfTime100NSec);
        self.stamp = u64::from_le_bytes(*block.get(stamp..)?.first_chunk()?);
        let counter = block.get(size_of::<PERF_DATA_HEADER>()..)?;
        let group = counter.get(size_of::<PERF_COUNTER_HEADER>()..)?;
        let count = number(group, offset_of!(PERF_MULTI_INSTANCES, dwInstances))? as usize;
        if count > MAX_ENGINES
            || number(block, 0)? as usize != size
            || number(counter, offset_of!(PERF_COUNTER_HEADER, dwSize))? as usize != counter.len()
            || number(block, offset_of!(PERF_DATA_HEADER, dwNumCounters))? != 1
            || number(counter, offset_of!(PERF_COUNTER_HEADER, dwStatus))? != 0
            || number(counter, offset_of!(PERF_COUNTER_HEADER, dwType))?
                != u32::try_from(PERF_MULTIPLE_INSTANCES).ok()?
            || number(group, 0)? as usize != group.len()
        {
            return None;
        }
        self.entries.clear();
        let mut rest = group.get(size_of::<PERF_MULTI_INSTANCES>()..)?;
        for _ in 0..count {
            let span = number(rest, 0)? as usize;
            let id = number(rest, offset_of!(PERF_INSTANCE_HEADER, InstanceId))?;
            let label = rest.get(size_of::<PERF_INSTANCE_HEADER>()..span)?;
            let units = label.chunks_exact(2).position(|pair| pair == [0, 0])?;
            let at = start + size - rest.len() + size_of::<PERF_INSTANCE_HEADER>();
            rest = rest.get(span..)?;
            let data_size = number(rest, offset_of!(PERF_COUNTER_DATA, dwSize))? as usize;
            if number(rest, 0)? != 8 {
                return None;
            }
            let data = rest.get(size_of::<PERF_COUNTER_DATA>()..data_size)?;
            self.entries.push(Entry {
                id,
                name: at..at + 2 * units,
                busy: u64::from_le_bytes(*data.first_chunk()?),
            });
            rest = rest.get(data_size..)?;
        }
        let bytes = &self.bytes;
        self.entries.sort_unstable_by(|a, b| {
            a.id.cmp(&b.id)
                .then_with(|| bytes[a.name.clone()].cmp(&bytes[b.name.clone()]))
        });
        Some(())
    }

    fn key(&self, e: &Entry) -> (u32, &[u8]) {
        (e.id, &self.bytes[e.name.clone()])
    }

    fn measure(&self, old: &Self, prefix: &str, s: &mut Sample) {
        let Some(elapsed) = self
            .stamp
            .checked_sub(old.stamp)
            .and_then(|v| u32::try_from(v).ok())
        else {
            return;
        };
        if elapsed == 0 || old.stamp == 0 {
            return;
        }
        let mut prior = old.entries.iter().peekable();
        let mut external = 0.0_f64;
        for entry in &self.entries {
            let key = self.key(entry);
            while prior.peek().is_some_and(|p| old.key(p) < key) {
                prior.next();
            }
            let Some(p) = prior.next_if(|p| old.key(p) == key) else {
                continue;
            };
            let Some(delta) = entry
                .busy
                .checked_sub(p.busy)
                .and_then(|v| u32::try_from(v).ok())
            else {
                continue;
            };
            let value = (100.0 * f64::from(delta) / f64::from(elapsed)).min(100.0);
            let mut ascii = [0; 512];
            let Some(name) = ascii.get_mut(..key.1.len() / 2) else {
                continue;
            };
            for (dst, src) in name.iter_mut().zip(key.1.chunks_exact(2)) {
                *dst = if src[1] == 0 { src[0] } else { 0 };
            }
            let Ok(name) = std::str::from_utf8(name) else {
                continue;
            };
            let Some((_, engine)) = name.rsplit_once("_engtype_") else {
                continue;
            };
            if name.starts_with(prefix) {
                let index = match engine.split('#').next() {
                    Some("3D") => 0,
                    Some("VideoEncode") => 1,
                    Some("VideoDecode") => 2,
                    _ => continue,
                };
                s.gpu[index] = Some(value.max(s.gpu[index].unwrap_or_default()));
            } else {
                external = external.max(value);
            }
        }
        if !self.entries.is_empty() {
            s.other_gpu = Some(external);
        }
    }
}

pub(super) struct GpuCounters {
    query: Option<Query>,
    prefix: String,
    prev: Snapshot,
    next: Snapshot,
}

impl Default for GpuCounters {
    fn default() -> Self {
        let mut counters = Self {
            query: Query::open(),
            prefix: format!("pid_{}_", std::process::id()),
            prev: Snapshot::new(),
            next: Snapshot::new(),
        };
        counters.sample(&mut Sample::default());
        counters
    }
}

impl GpuCounters {
    pub(super) fn sample(&mut self, s: &mut Sample) {
        if let Some(query) = &self.query {
            if self.next.read(query).is_some() {
                self.next.measure(&self.prev, &self.prefix, s);
                std::mem::swap(&mut self.prev, &mut self.next);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(stamp: u64, readings: &[(u32, &str, u64)]) -> Snapshot {
        let mut data = Snapshot::new();
        data.stamp = stamp;
        for &(id, label, busy) in readings {
            let at = data.entries.len() * 128;
            let name = at..at + 2 * label.len();
            for (dst, src) in data.bytes[name.clone()]
                .chunks_exact_mut(2)
                .zip(label.bytes())
            {
                dst[0] = src;
            }
            data.entries.push(Entry { id, name, busy });
        }
        data
    }

    #[test]
    fn matches_pid_and_instance_not_position_and_ignores_resets() {
        let old = snapshot(
            100,
            &[
                (1, "pid_7_engtype_3D", 10),
                (2, "pid_7_engtype_3D#2", 12),
                (3, "pid_74_engtype_Copy", 55),
                (4, "pid_7_engtype_VideoEncode", 20),
                (5, "pid_7_engtype_VideoDecode", 30),
                (6, "pid_7_engtype_3D#3", 10),
            ],
        );
        let next = snapshot(
            300,
            &[
                (1, "pid_7_engtype_3D", 30),
                (2, "pid_7_engtype_3D#2", 52),
                (3, "pid_74_engtype_Copy", 175),
                (4, "pid_7_engtype_VideoEncode", 10),
                (5, "pid_7_engtype_VideoDecode", 50),
                (6, "pid_7_engtype_3D#4", 190),
                (7, "pid_7_engtype_3D", 200),
            ],
        );
        let mut result = Sample::default();
        next.measure(&old, "pid_7_", &mut result);
        assert_eq!(result.gpu, [Some(20.0), None, Some(10.0)]);
        assert_eq!(result.other_gpu, Some(60.0));
    }

    #[test]
    fn rejects_truncated_header_bad_name_and_invalid_data_size() {
        let mut snap = Snapshot::new();
        // One UTF-16 instance "a", followed by its 64-bit timer.
        let fields = [
            (0, 104_u32),
            (4, 1),
            (16, 200),
            (52, 4),
            (56, 56),
            (64, 40),
            (68, 1),
            (72, 16),
            (76, 7),
            (80, 97),
            (88, 8),
            (92, 16),
            (96, 123),
        ];
        for (offset, value) in fields {
            snap.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        assert!(snap.parse(0, 104).is_some());
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].busy, 123);
        assert_eq!(snap.key(&snap.entries[0]), (7, b"a\0".as_slice()));
        assert!(snap.parse(0, 103).is_none());
        snap.bytes[92] = 8;
        assert!(snap.parse(0, 104).is_none());
        snap.bytes[92] = 16;
        snap.bytes[80..88].fill(42);
        assert!(snap.parse(0, 104).is_none());
    }
}
