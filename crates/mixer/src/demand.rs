//! One counter per program. Outputs subscribe only after a successful open.
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

#[derive(Debug, Clone, Default)]
pub struct UyvyDemand(Arc<AtomicUsize>);

/// One active consumer. Moving the lease transfers the subscription.
#[derive(Debug)]
#[must_use = "retain the lease until this consumer stops"]
pub struct UyvyLease(UyvyDemand);

impl UyvyDemand {
    pub fn acquire(&self) -> UyvyLease {
        self.0.fetch_add(1, Ordering::AcqRel);
        UyvyLease(self.clone())
    }

    #[must_use]
    pub fn count(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

impl Drop for UyvyLease {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leases_are_per_program_and_tied_to_worker_lifetime() {
        let demand = UyvyDemand::default();
        let other = UyvyDemand::default();
        let ndi = demand.acquire();
        let sdi = demand.clone().acquire();
        assert_eq!(demand.count(), 2);
        assert_eq!(other.count(), 0);
        std::thread::spawn(move || drop(ndi)).join().unwrap();
        assert_eq!(demand.count(), 1);
        drop(sdi);
        assert_eq!(demand.count(), 0);
    }
}
