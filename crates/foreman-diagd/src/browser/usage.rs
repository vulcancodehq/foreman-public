use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::watch;

#[derive(Default)]
struct TabUse {
    open: bool,
    pending: usize,
    opening: bool,
}

impl TabUse {
    fn is_active(&self) -> bool {
        self.open || self.pending > 0
    }
}

#[derive(Default)]
struct UsageState {
    generation: u64,
    leases: usize,
    tabs: HashMap<String, TabUse>,
    closed: bool,
}

impl UsageState {
    fn is_idle(&self) -> bool {
        self.leases == 0 && !self.tabs.values().any(TabUse::is_active)
    }

    fn retire(&mut self) {
        self.generation += 1;
        self.leases = 0;
        self.tabs.clear();
    }

    fn update_tab(&mut self, tab_id: &str, change: impl FnOnce(&mut TabUse)) {
        if let Some(tab) = self.tabs.get_mut(tab_id) {
            change(tab);
            if !tab.is_active() && !tab.opening {
                self.tabs.remove(tab_id);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Usage(Arc<watch::Sender<UsageState>>);

impl Usage {
    pub(super) fn is_idle(&self) -> bool {
        self.0.borrow().is_idle()
    }

    pub(super) fn is_closed(&self) -> bool {
        self.0.borrow().closed
    }

    pub(super) async fn wait_idle(&self) {
        let _ = self.0.subscribe().wait_for(UsageState::is_idle).await;
    }

    pub(super) fn lease(&self) -> WarmShimLease {
        let mut generation = 0;
        self.0.send_modify(|state| {
            state.leases += 1;
            generation = state.generation;
        });
        WarmShimLease(ProcessUsage(Some((Arc::clone(&self.0), generation))))
    }

    pub(super) fn release_tab(&self, tab_id: &str) {
        self.0
            .send_modify(|state| state.update_tab(tab_id, |tab| tab.open = false));
    }

    pub(super) fn retire(&self) {
        self.0.send_modify(UsageState::retire);
    }

    pub(super) fn close(&self) {
        self.0.send_modify(|state| {
            state.closed = true;
            state.retire();
        });
    }
}

#[derive(Clone, Default)]
struct ProcessUsage(Option<(Arc<watch::Sender<UsageState>>, u64)>);

impl ProcessUsage {
    fn update(&self, change: impl FnOnce(&mut UsageState)) {
        if let Some((usage, generation)) = &self.0 {
            usage.send_if_modified(|state| {
                let current = state.generation == *generation;
                if current {
                    change(state);
                }
                current
            });
        }
    }
}

/// Keeps one warm shim process in use. A lease on a process that has since exited has no effect.
#[derive(Default)]
#[must_use]
pub struct WarmShimLease(ProcessUsage);

impl WarmShimLease {
    /// Returns `None` while the id is open, an operation on it is pending or the shim has yet to
    /// answer an abandoned open of it, so late cleanup of one tab can never reach another.
    pub(super) fn open_tab(&self, tab_id: &str) -> Option<TabOperation<'_>> {
        let mut vacant = true;
        self.0.update(|state| {
            vacant = !state.tabs.contains_key(tab_id);
            if vacant {
                let tab = TabUse {
                    open: true,
                    pending: 0,
                    opening: true,
                };
                state.tabs.insert(tab_id.to_owned(), tab);
            }
        });
        vacant.then(|| {
            let mut operation = self.use_tab(tab_id, true);
            operation.opening = Some(TabOpening {
                usage: self.0.clone(),
                tab_id: tab_id.to_owned(),
            });
            operation
        })
    }

    pub(super) fn use_tab(&self, tab_id: &str, ends_tab: bool) -> TabOperation<'_> {
        self.0
            .update(|state| state.tabs.entry(tab_id.to_owned()).or_default().pending += 1);
        TabOperation {
            lease: self,
            tab_id: tab_id.to_owned(),
            ends_tab,
            opening: None,
        }
    }
}

impl Drop for WarmShimLease {
    fn drop(&mut self) {
        self.0.update(|state| state.leases -= 1);
    }
}

/// Reserves a tab id until the shim answers its open, without keeping the shim in use.
pub(super) struct TabOpening {
    usage: ProcessUsage,
    tab_id: String,
}

impl Drop for TabOpening {
    fn drop(&mut self) {
        self.usage
            .update(|state| state.update_tab(&self.tab_id, |tab| tab.opening = false));
    }
}

/// Reserves a tab id until the operation on it ends, including any timeout recovery.
pub(super) struct TabOperation<'a> {
    lease: &'a WarmShimLease,
    tab_id: String,
    ends_tab: bool,
    opening: Option<TabOpening>,
}

impl TabOperation<'_> {
    pub(super) fn take_opening(&mut self) -> Option<TabOpening> {
        self.opening.take()
    }

    pub(super) fn tab_id(&self) -> &str {
        &self.tab_id
    }

    pub(super) fn set_ends_tab(&mut self, ends_tab: bool) {
        self.ends_tab = ends_tab;
    }
}

impl Drop for TabOperation<'_> {
    fn drop(&mut self) {
        self.lease.0.update(|state| {
            state.update_tab(&self.tab_id, |tab| {
                tab.pending -= 1;
                tab.open &= !self.ends_tab;
            });
        });
    }
}
