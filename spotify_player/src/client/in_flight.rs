use std::{collections::HashMap, sync::Arc};

use parking_lot::Mutex;

use super::request::RequestKey;

#[derive(Clone, Default)]
pub(super) struct InFlightRequests(Arc<Mutex<HashMap<RequestKey, ActiveRequest>>>);

#[derive(Default)]
struct ActiveRequest {
    owner: Arc<()>,
    refresh_pending: bool,
}

pub(super) struct RequestGuard {
    requests: InFlightRequests,
    key: RequestKey,
    owner: Arc<()>,
}

impl InFlightRequests {
    pub(super) fn try_begin(&self, key: RequestKey) -> Option<RequestGuard> {
        let mut requests = self.0.lock();
        if let Some(active) = requests.get_mut(&key) {
            active.refresh_pending |= key.refresh_on_duplicate();
            return None;
        }

        let active = ActiveRequest::default();
        let owner = active.owner.clone();
        requests.insert(key.clone(), active);
        Some(RequestGuard {
            requests: self.clone(),
            key,
            owner,
        })
    }

    pub(super) fn refresh_if_active(&self, key: &RequestKey) {
        if let Some(active) = self.0.lock().get_mut(key) {
            active.refresh_pending = true;
        }
    }

    pub(super) fn invalidate(&self, key: &RequestKey) {
        self.0.lock().remove(key);
    }

    pub(super) fn clear(&self) {
        self.0.lock().clear();
    }
}

impl RequestGuard {
    /// Check under the same data write lock used for invalidation and publication.
    pub(super) fn can_commit(&self) -> bool {
        self.requests.0.lock().get(&self.key).is_some_and(|active| {
            Arc::ptr_eq(&active.owner, &self.owner) && !active.refresh_pending
        })
    }

    /// Consume a pending refresh or release the key atomically, so no request is lost
    /// between checking for a follow-up and dropping the guard.
    pub(super) fn finish_or_repeat(&self) -> bool {
        let mut requests = self.requests.0.lock();
        let Some(active) = requests.get_mut(&self.key) else {
            return false;
        };
        if !Arc::ptr_eq(&active.owner, &self.owner) {
            return false;
        }
        if std::mem::take(&mut active.refresh_pending) {
            return true;
        }
        requests.remove(&self.key);
        false
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        let mut requests = self.requests.0.lock();
        if requests
            .get(&self.key)
            .is_some_and(|active| Arc::ptr_eq(&active.owner, &self.owner))
        {
            requests.remove(&self.key);
        }
    }
}
