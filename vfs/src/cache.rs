// Modified in mcpmount, a project based on openai/mcpfs.
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use tokio::sync::{OnceCell, watch};

use crate::mcp::{self, Client};
use crate::tree::Resource;

pub(crate) const TTL: Duration = Duration::from_secs(30);
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ENTRIES: usize = 256;
const MAX_WATCHED: usize = 8;

pub(crate) type ReadInterests = watch::Receiver<VecDeque<Arc<str>>>;

#[derive(Clone, Debug)]
pub(crate) struct Data {
    pub(crate) bytes: Arc<[u8]>,
    pub(crate) mime: Option<String>,
    pub(crate) ttl: Duration,
    pub(crate) digest: [u8; 32],
    pub(crate) fetched: FetchTime,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct FetchTime {
    pub(crate) started: Instant,
    pub(crate) timestamp: SystemTime,
}

impl FetchTime {
    pub(crate) fn now() -> Self {
        Self {
            started: Instant::now(),
            timestamp: SystemTime::now(),
        }
    }
}

impl Data {
    fn retained_bytes(&self) -> usize {
        self.bytes.len() + self.mime.as_ref().map_or(0, String::capacity)
    }
}

#[derive(Debug)]
struct Entry {
    resource: Resource,
    data: Data,
    expires: Instant,
}

#[derive(Debug, Default)]
struct State {
    // Most recently used at the back. The queue is capped at MAX_ENTRIES.
    ready: VecDeque<Entry>,
    ready_bytes: usize,
    pending: HashMap<Resource, Arc<OnceCell<Data>>>,
}

struct PendingRead<'a> {
    state: &'a Mutex<State>,
    resource: &'a Resource,
    slot: Option<Arc<OnceCell<Data>>>,
}

impl PendingRead<'_> {
    fn finish(&mut self, data: Option<&Data>) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        let mut state = self.state.lock().unwrap();
        // Invalidation can detach an old fetch while its waiters still use it.
        if state
            .pending
            .get(self.resource)
            .is_some_and(|current| Arc::ptr_eq(current, &slot))
            && (data.is_some() || Arc::strong_count(&slot) == 2)
        {
            let (resource, _) = state.pending.remove_entry(self.resource).unwrap();
            if let Some(data) = data {
                state.insert(resource, data, Instant::now());
            }
        }
        // Release this waiter's reference before another waiter can count it.
        drop(slot);
    }
}

impl Drop for PendingRead<'_> {
    fn drop(&mut self) {
        self.finish(None);
    }
}

impl State {
    fn cached(&mut self, resource: &Resource, now: Instant) -> Option<Data> {
        let index = self
            .ready
            .iter()
            .rposition(|entry| &entry.resource == resource)?;
        let entry = self.ready.remove(index)?;
        if now >= entry.expires {
            self.ready_bytes -= entry.data.retained_bytes();
            return None;
        }
        let data = entry.data.clone();
        self.ready.push_back(entry);
        Some(data)
    }

    fn insert(&mut self, resource: Resource, data: &Data, now: Instant) {
        let size = data.retained_bytes();
        if data.ttl.is_zero() || size > MAX_BYTES {
            return;
        }
        let entry = Entry {
            resource,
            data: data.clone(),
            expires: now + data.ttl.min(TTL),
        };
        let size = entry.data.retained_bytes();
        while self.ready.len() >= MAX_ENTRIES || self.ready_bytes + size > MAX_BYTES {
            self.ready_bytes -= self.ready.pop_front().unwrap().data.retained_bytes();
        }
        self.ready_bytes += size;
        self.ready.push_back(entry);
    }
}

/// Private to a server session. Aliases with the same integrity requirements share reads.
#[derive(Clone, Debug, Default)]
pub(crate) struct Cache {
    state: Arc<Mutex<State>>,
    interests: Arc<OnceLock<watch::Sender<VecDeque<Arc<str>>>>>,
}

impl Cache {
    pub(crate) fn clear(&self) {
        let stale = std::mem::take(&mut *self.state.lock().unwrap());
        drop(stale);
    }

    pub(crate) fn invalidate(&self, uri: &str) {
        let mut state = self.state.lock().unwrap();
        state.pending.retain(|resource, _| resource.uri != uri);
        let mut removed = 0;
        state.ready.retain(|entry| {
            if entry.resource.uri == uri {
                removed += entry.data.retained_bytes();
                false
            } else {
                true
            }
        });
        state.ready_bytes -= removed;
    }

    pub(crate) fn track_reads(&self) -> ReadInterests {
        self.interests
            .get_or_init(|| watch::Sender::new(VecDeque::new()))
            .subscribe()
    }

    fn record_read(&self, uri: &str, data: &Data) {
        let Some(interests) = self.interests.get() else {
            return;
        };
        if data.ttl.is_zero() || data.retained_bytes() > MAX_BYTES || interests.is_closed() {
            return;
        }
        interests.send_if_modified(|recent| {
            if let Some(index) = recent.iter().position(|key| key.as_ref() == uri) {
                let key = recent.remove(index).unwrap();
                recent.push_back(key);
                return false;
            }
            if recent.len() == MAX_WATCHED {
                recent.pop_front();
            }
            recent.push_back(Arc::from(uri));
            true
        });
    }

    pub(crate) async fn read(
        &self,
        client: &Client,
        resource: &Resource,
        timeout: Duration,
    ) -> Result<Data> {
        let data = self
            .get(resource, mcp::read(client, resource, timeout))
            .await?;
        self.record_read(&resource.uri, &data);
        Ok(data)
    }

    async fn get(
        &self,
        resource: &Resource,
        load: impl Future<Output = Result<Data>>,
    ) -> Result<Data> {
        let slot = {
            let mut state = self.state.lock().unwrap();
            if let Some(data) = state.cached(resource, Instant::now()) {
                return Ok(data);
            }
            if let Some(slot) = state.pending.get(resource) {
                slot.clone()
            } else {
                let slot = Arc::new(OnceCell::new());
                state.pending.insert(resource.clone(), slot.clone());
                slot
            }
        };
        let mut pending = PendingRead {
            state: &self.state,
            resource,
            slot: Some(slot),
        };
        let result = pending
            .slot
            .as_ref()
            .unwrap()
            .get_or_try_init(|| load)
            .await
            .cloned();
        if let Ok(data) = &result {
            pending.finish(Some(data));
        }
        result
    }
}

#[cfg(test)]
mod tests;
