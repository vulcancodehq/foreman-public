use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::Mutex as AsyncMutex;

/// Weak-referenced per-key async mutex map with bounded lazy pruning.
pub struct WeakLockMap<K> {
    map: Mutex<HashMap<K, Weak<AsyncMutex<()>>>>,
    prune_threshold: usize,
}

impl<K: Eq + Hash> WeakLockMap<K> {
    pub fn new(prune_threshold: usize) -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            prune_threshold,
        }
    }

    pub fn get(&self, key: K) -> Arc<AsyncMutex<()>> {
        let mut guard = crate::lock_unpoisoned(&self.map);
        if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        if guard.len() >= self.prune_threshold {
            guard.retain(|_, weak| weak.strong_count() > 0);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        guard.insert(key, Arc::downgrade(&lock));
        lock
    }

    pub fn active_holders<Q: ?Sized + Eq + Hash>(&self, key: &Q) -> usize
    where
        K: Borrow<Q>,
    {
        crate::lock_unpoisoned(&self.map)
            .get(key)
            .map_or(0, Weak::strong_count)
    }
}
