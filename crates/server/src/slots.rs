//! Places for connections, limited per address and in total.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

pub(crate) struct Slots {
    per_ip: usize,
    total: usize,
    taken: Mutex<Counts>,
}

#[derive(Default)]
struct Counts {
    per_ip: HashMap<IpAddr, usize>,
    total: usize,
}

/// One connection's place; given back on drop.
pub(crate) struct Slot {
    slots: Arc<Slots>,
    ip: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut c = self.slots.taken.lock().unwrap();
        c.total -= 1;
        if let Some(n) = c.per_ip.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                c.per_ip.remove(&self.ip);
            }
        }
    }
}

impl Slots {
    pub(crate) fn new(per_ip: usize, total: usize) -> Arc<Slots> {
        Arc::new(Slots { per_ip, total, taken: Mutex::default() })
    }

    pub(crate) fn take(self: &Arc<Self>, ip: IpAddr) -> Option<Slot> {
        let mut c = self.taken.lock().unwrap();
        let n = c.per_ip.get(&ip).copied().unwrap_or(0);
        if n >= self.per_ip || c.total >= self.total {
            return None;
        }
        c.per_ip.insert(ip, n + 1);
        c.total += 1;
        Some(Slot { slots: self.clone(), ip })
    }

    /// Half of the places `ip` could take are gone.
    pub(crate) fn busy(&self, ip: IpAddr) -> bool {
        let c = self.taken.lock().unwrap();
        c.per_ip.get(&ip).copied().unwrap_or(0) * 2 >= self.per_ip || c.total * 2 >= self.total
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PER_IP: usize = 4;
    const TOTAL: usize = 20;

    fn ip(n: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, n])
    }

    #[test]
    fn slots_are_limited_per_ip_and_in_total() {
        let slots = Slots::new(PER_IP, TOTAL);
        let mine: Vec<_> = (0..PER_IP).map(|_| slots.take(ip(1)).unwrap()).collect();
        assert!(slots.take(ip(1)).is_none());
        drop(mine);
        assert!(slots.take(ip(1)).is_some());
        let all: Vec<_> = (0..TOTAL).map(|i| slots.take(ip(2 + (i / PER_IP) as u8)).unwrap()).collect();
        assert!(slots.take(ip(200)).is_none());
        drop(all);
        assert!(slots.take(ip(200)).is_some());
        assert_eq!(slots.taken.lock().unwrap().total, 0);
        assert!(slots.taken.lock().unwrap().per_ip.is_empty());
    }

    #[test]
    fn busy_from_half_of_either_limit() {
        let slots = Slots::new(PER_IP, TOTAL);
        let _a = slots.take(ip(1)).unwrap();
        assert!(!slots.busy(ip(1)));
        let _b = slots.take(ip(1)).unwrap();
        assert!(slots.busy(ip(1)));
        assert!(!slots.busy(ip(2)));
        let _more: Vec<_> = (0..8).map(|i| slots.take(ip(3 + i)).unwrap()).collect();
        assert!(slots.busy(ip(2)));
    }
}
