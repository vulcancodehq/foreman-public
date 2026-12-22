//! Dynamic non-overlapping ephemeral port pool allocator for implementer lanes.
//!
//! Each lane receives a disjoint slice of ephemeral ports inside the macOS PF open range
//! (`49152..=65535`) exported via [`FOREMAN_PORT_BASE_ENV`] and [`FOREMAN_PORT_COUNT_ENV`].

use std::collections::BTreeSet;
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::error::RuntimeError;
use crate::lock_unpoisoned;

/// Environment variable carrying the first port of a lane's leased ephemeral block.
pub const FOREMAN_PORT_BASE_ENV: &str = "FOREMAN_PORT_BASE";

/// Environment variable carrying the number of contiguous ports in a lane's block.
pub const FOREMAN_PORT_COUNT_ENV: &str = "FOREMAN_PORT_COUNT";

/// Minimum allowed ephemeral port (RFC 6335 / macOS PF ephemeral open range lower bound).
pub const EPHEMERAL_PORT_MIN: u16 = 49_152;

/// Exclusive upper bound for 16-bit TCP/UDP ports (`65535` inclusive).
pub const EPHEMERAL_PORT_UPPER_EXCLUSIVE: u32 = 65_536;

/// Default pool base port (`50000..=64999` with default stride 100 and 150 slots).
pub const DEFAULT_PORT_POOL_BASE: u16 = 50_000;

/// Default number of contiguous ports per lane slot.
pub const DEFAULT_PORT_POOL_STRIDE: u16 = 100;

/// Default maximum concurrent lane port slots.
pub const DEFAULT_PORT_POOL_MAX_SLOTS: u16 = 150;

/// Configuration for a non-overlapping ephemeral port pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortPoolConfig {
    pub base_port: u16,
    pub stride: u16,
    pub max_slots: u16,
}

impl Default for PortPoolConfig {
    fn default() -> Self {
        Self {
            base_port: DEFAULT_PORT_POOL_BASE,
            stride: DEFAULT_PORT_POOL_STRIDE,
            max_slots: DEFAULT_PORT_POOL_MAX_SLOTS,
        }
    }
}

impl PortPoolConfig {
    /// Validates that the configured port pool is non-empty and fits inside `49152..=65535`.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        if self.stride == 0 {
            return Err(RuntimeError::InvalidConfig {
                reason: "port pool stride must be greater than 0".to_owned(),
            });
        }
        if self.max_slots == 0 {
            return Err(RuntimeError::InvalidConfig {
                reason: "port pool max_slots must be greater than 0".to_owned(),
            });
        }
        if self.base_port < EPHEMERAL_PORT_MIN {
            return Err(RuntimeError::InvalidConfig {
                reason: format!(
                    "port pool base_port ({}) must be >= {EPHEMERAL_PORT_MIN}",
                    self.base_port
                ),
            });
        }
        let end_exclusive =
            u32::from(self.base_port) + u32::from(self.stride) * u32::from(self.max_slots);
        if end_exclusive > EPHEMERAL_PORT_UPPER_EXCLUSIVE {
            return Err(RuntimeError::InvalidConfig {
                reason: format!(
                    "port pool range overflows ephemeral ceiling: base_port={} + stride={} * max_slots={} = {} > {EPHEMERAL_PORT_UPPER_EXCLUSIVE}",
                    self.base_port, self.stride, self.max_slots, end_exclusive
                ),
            });
        }
        Ok(())
    }

    /// Computes the starting port for `slot` if it is within bounds.
    pub fn slot_base_port(&self, slot: u16) -> Option<u16> {
        if slot >= self.max_slots {
            return None;
        }
        let port = u32::from(self.base_port) + u32::from(slot) * u32::from(self.stride);
        u16::try_from(port).ok()
    }

    /// Maps a persisted lane `port_base` back to its pool slot index if aligned and in bounds.
    pub fn slot_for_base_port(&self, port_base: u16) -> Option<u16> {
        if self.stride == 0 || port_base < self.base_port {
            return None;
        }
        let offset = u32::from(port_base - self.base_port);
        let stride = u32::from(self.stride);
        if !offset.is_multiple_of(stride) {
            return None;
        }
        let slot = u16::try_from(offset / stride).ok()?;
        (slot < self.max_slots).then_some(slot)
    }
}

#[derive(Debug)]
struct PortAllocatorInner {
    config: PortPoolConfig,
    allocated: Mutex<BTreeSet<u16>>,
}

/// Thread-safe ephemeral port-block allocator with RAII slot release via [`PortLease`].
#[derive(Debug, Clone)]
pub struct PortAllocator {
    inner: Arc<PortAllocatorInner>,
}

impl PortAllocator {
    /// Creates a new port allocator after validating `config`.
    pub fn new(config: PortPoolConfig) -> Result<Self, RuntimeError> {
        config.validate()?;
        Ok(Self::from_validated(config))
    }

    fn from_validated(config: PortPoolConfig) -> Self {
        Self {
            inner: Arc::new(PortAllocatorInner {
                config,
                allocated: Mutex::new(BTreeSet::new()),
            }),
        }
    }

    /// Creates a port allocator using [`PortPoolConfig::default()`].
    pub fn with_defaults() -> Self {
        Self::from_validated(PortPoolConfig::default())
    }

    /// Returns the immutable pool configuration.
    pub fn config(&self) -> PortPoolConfig {
        self.inner.config
    }

    fn build_lease(&self, slot: u16) -> PortLease {
        let config = self.inner.config;
        PortLease {
            allocator: Arc::clone(&self.inner),
            slot,
            base_port: config.base_port + slot * config.stride,
            count: config.stride,
        }
    }

    /// Allocates the lowest free slot deterministically.
    pub fn allocate(&self) -> Result<PortLease, RuntimeError> {
        let mut allocated = lock_unpoisoned(&self.inner.allocated);
        let max_slots = self.inner.config.max_slots;
        for slot in 0..max_slots {
            if allocated.insert(slot) {
                return Ok(self.build_lease(slot));
            }
        }
        Err(RuntimeError::PortsExhausted { max_slots })
    }

    /// Reserves a specific slot, used when restoring live lanes from SQLite on restart.
    pub fn reserve_slot(&self, slot: u16) -> Result<PortLease, RuntimeError> {
        let max_slots = self.inner.config.max_slots;
        if slot >= max_slots {
            return Err(RuntimeError::PortSlotOutOfBounds { slot, max_slots });
        }
        if !lock_unpoisoned(&self.inner.allocated).insert(slot) {
            return Err(RuntimeError::PortSlotInUse { slot });
        }
        Ok(self.build_lease(slot))
    }

    /// Returns the number of currently leased slots.
    pub fn allocated_count(&self) -> usize {
        lock_unpoisoned(&self.inner.allocated).len()
    }

    /// Returns the number of remaining unallocated slots.
    pub fn available_count(&self) -> usize {
        usize::from(self.inner.config.max_slots).saturating_sub(self.allocated_count())
    }

    /// Returns all currently leased slot indices in ascending order.
    pub fn snapshot_allocated_slots(&self) -> Vec<u16> {
        lock_unpoisoned(&self.inner.allocated)
            .iter()
            .copied()
            .collect()
    }
}

/// RAII lease on a single non-overlapping port block.
///
/// Dropping the lease automatically returns its slot to the originating [`PortAllocator`].
#[derive(Debug)]
pub struct PortLease {
    allocator: Arc<PortAllocatorInner>,
    slot: u16,
    base_port: u16,
    count: u16,
}

impl PortLease {
    /// Zero-based slot index within the pool.
    pub const fn slot(&self) -> u16 {
        self.slot
    }

    /// First port number in this leased block.
    pub const fn base_port(&self) -> u16 {
        self.base_port
    }

    /// Number of contiguous ports reserved by this lease.
    pub const fn count(&self) -> u16 {
        self.count
    }

    /// Inclusive last port number in this leased block.
    pub const fn end_port_inclusive(&self) -> u16 {
        self.base_port + (self.count - 1)
    }

    /// Inclusive range of ports reserved by this lease.
    pub const fn port_range(&self) -> RangeInclusive<u16> {
        self.base_port..=self.end_port_inclusive()
    }

    /// Environment variable pairs injected into the lane's clean environment.
    pub fn env_pairs(&self) -> [(&'static str, String); 2] {
        [
            (FOREMAN_PORT_BASE_ENV, self.base_port.to_string()),
            (FOREMAN_PORT_COUNT_ENV, self.count.to_string()),
        ]
    }
}

impl Drop for PortLease {
    fn drop(&mut self) {
        lock_unpoisoned(&self.allocator.allocated).remove(&self.slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn default_config_fits_ephemeral_range_and_maps_slots() {
        let cfg = PortPoolConfig::default();
        assert_eq!(cfg.base_port, 50_000);
        assert_eq!(cfg.stride, 100);
        assert_eq!(cfg.max_slots, 150);
        cfg.validate().unwrap();
        assert_eq!(cfg.slot_base_port(0), Some(50_000));
        assert_eq!(cfg.slot_base_port(149), Some(64_900));
        assert_eq!(cfg.slot_base_port(150), None);
        assert_eq!(cfg.slot_for_base_port(50_000), Some(0));
        assert_eq!(cfg.slot_for_base_port(50_300), Some(3));
        assert_eq!(cfg.slot_for_base_port(50_050), None);
        assert_eq!(cfg.slot_for_base_port(49_900), None);
        assert_eq!(cfg.slot_for_base_port(65_000), None);
    }

    #[test]
    fn config_validation_rejects_invalid_and_accepts_exact_ceiling() {
        let invalid_cases = [
            PortPoolConfig {
                base_port: 50_000,
                stride: 0,
                max_slots: 10,
            },
            PortPoolConfig {
                base_port: 50_000,
                stride: 100,
                max_slots: 0,
            },
            PortPoolConfig {
                base_port: EPHEMERAL_PORT_MIN - 1,
                stride: 10,
                max_slots: 1,
            },
            PortPoolConfig {
                base_port: 65_500,
                stride: 10,
                max_slots: 4,
            },
        ];
        for cfg in invalid_cases {
            assert!(matches!(
                PortAllocator::new(cfg),
                Err(RuntimeError::InvalidConfig { .. })
            ));
        }

        let exact_ceiling = PortPoolConfig {
            base_port: EPHEMERAL_PORT_MIN,
            stride: 1024,
            max_slots: 16,
        };
        exact_ceiling.validate().unwrap();
        assert_eq!(exact_ceiling.slot_base_port(15), Some(64_512));
    }

    #[test]
    fn allocate_drop_exhaust_and_reserve_slot_behavior() {
        let allocator = PortAllocator::new(PortPoolConfig {
            base_port: 52_000,
            stride: 10,
            max_slots: 3,
        })
        .unwrap();

        let l0 = allocator.allocate().unwrap();
        let l1 = allocator.allocate().unwrap();
        assert_eq!(l0.slot(), 0);
        assert_eq!(l0.base_port(), 52_000);
        assert_eq!(l0.end_port_inclusive(), 52_009);
        assert_eq!(l0.port_range(), 52_000..=52_009);
        assert_eq!(l1.slot(), 1);
        assert_eq!(l1.base_port(), 52_010);
        assert_eq!(allocator.allocated_count(), 2);
        assert_eq!(allocator.available_count(), 1);
        assert_eq!(allocator.snapshot_allocated_slots(), vec![0, 1]);

        drop(l0);
        assert_eq!(allocator.snapshot_allocated_slots(), vec![1]);

        let l0_reused = allocator.allocate().unwrap();
        assert_eq!(l0_reused.slot(), 0);

        let l2 = allocator.reserve_slot(2).unwrap();
        assert_eq!(l2.base_port(), 52_020);
        assert!(matches!(
            allocator.allocate(),
            Err(RuntimeError::PortsExhausted { max_slots: 3 })
        ));
        assert!(matches!(
            allocator.reserve_slot(2),
            Err(RuntimeError::PortSlotInUse { slot: 2 })
        ));
        assert!(matches!(
            allocator.reserve_slot(3),
            Err(RuntimeError::PortSlotOutOfBounds {
                slot: 3,
                max_slots: 3
            })
        ));
        assert_eq!(
            l2.env_pairs(),
            [
                (FOREMAN_PORT_BASE_ENV, "52020".to_owned()),
                (FOREMAN_PORT_COUNT_ENV, "10".to_owned()),
            ]
        );

        drop(l1);
        drop(l0_reused);
        drop(l2);
        assert_eq!(allocator.allocated_count(), 0);
        assert_eq!(allocator.available_count(), 3);
    }

    #[test]
    fn concurrent_allocations_issue_disjoint_slots() {
        let allocator = PortAllocator::new(PortPoolConfig {
            base_port: 55_000,
            stride: 10,
            max_slots: 32,
        })
        .unwrap();

        let mut handles = Vec::new();
        for _ in 0..8 {
            let alloc = allocator.clone();
            handles.push(thread::spawn(move || {
                let mut leases = Vec::new();
                for _ in 0..4 {
                    leases.push(alloc.allocate().unwrap());
                }
                leases
            }));
        }

        let mut all_leases = Vec::new();
        for handle in handles {
            all_leases.extend(handle.join().unwrap());
        }
        assert_eq!(all_leases.len(), 32);
        let unique_slots: BTreeSet<u16> = all_leases.iter().map(PortLease::slot).collect();
        assert_eq!(unique_slots.len(), 32);
        assert_eq!(allocator.available_count(), 0);

        drop(all_leases);
        assert_eq!(allocator.allocated_count(), 0);
    }
}
