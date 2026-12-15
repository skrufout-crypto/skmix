//! Reuse a short working set of encoded payloads per codec. Variable-length
//! packets otherwise allocate on the encoder and free on arbitrary consumers.
//! Held packets, including delayed AAC and packets in stalled output queues,
//! remain immutable. A busy size class never blocks another consumer.
use std::sync::Arc;

const CLASSES: [(usize, usize); 4] = [
    (2 * 1024, 16),
    (32 * 1024, 8),
    (128 * 1024, 4),
    (512 * 1024, 2),
];

#[derive(Default)]
pub(super) struct Payloads {
    classes: [Vec<Arc<Vec<u8>>>; CLASSES.len()],
}

impl Payloads {
    pub fn copy(&mut self, data: &[u8]) -> Arc<Vec<u8>> {
        let Some((index, &(capacity, limit))) = CLASSES
            .iter()
            .enumerate()
            .find(|(_, (capacity, _))| data.len() <= *capacity)
        else {
            return Arc::new(data.to_vec());
        };
        let pool = &mut self.classes[index];
        for entry in pool.iter_mut() {
            if let Some(bytes) = Arc::get_mut(entry) {
                bytes.clear();
                bytes.extend_from_slice(data);
                return Arc::clone(entry);
            }
        }
        if pool.len() == limit {
            return Arc::new(data.to_vec());
        }
        let mut bytes = Vec::with_capacity(capacity);
        bytes.extend_from_slice(data);
        let entry = Arc::new(bytes);
        pool.push(entry.clone());
        entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_consumer_cannot_see_overwrites_or_expand_the_cache() {
        let mut cache = Payloads::default();
        let held = cache.copy(&vec![1; 40_000]);
        let second = cache.copy(&vec![2; 42_000]);
        let address = second.as_ptr();
        drop(second);
        let recycled = cache.copy(&vec![3; 33_000]);
        assert_eq!(address, recycled.as_ptr());
        let others: Vec<_> = (0..20).map(|i| cache.copy(&vec![i; 35_000])).collect();
        assert_eq!(cache.classes[2].len(), CLASSES[2].1);
        assert!(held.iter().all(|v| *v == 1));
        assert_eq!(recycled.len(), 33_000);
        assert_eq!(others[19][1], 19);
    }
}
