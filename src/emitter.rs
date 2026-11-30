use crate::events::{EventDetails, EventHandler, EventName};
use crate::Unsubscribe;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

struct Listener {
    id: u64,
    callback: EventHandler,
}

#[derive(Clone, Default)]
pub(crate) struct Emitter {
    listeners: Arc<Mutex<HashMap<EventName, Vec<Listener>>>>,
    next_id: Arc<AtomicU64>,
}

impl Emitter {
    pub fn on(&self, event: EventName, callback: EventHandler) -> Unsubscribe {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.listeners
            .lock()
            .unwrap()
            .entry(event)
            .or_default()
            .push(Listener { id, callback });
        let listeners = Arc::downgrade(&self.listeners);
        let active = Arc::new(AtomicBool::new(true));
        let active_for_closure = Arc::clone(&active);
        Box::new(move || {
            if !active_for_closure.swap(false, Ordering::AcqRel) {
                return;
            }
            if let Some(listeners) = listeners.upgrade() {
                let removed = listeners.lock().ok().and_then(|mut listeners| {
                    listeners.values_mut().find_map(|values| {
                        values
                            .iter()
                            .position(|listener| listener.id == id)
                            .map(|index| values.remove(index))
                    })
                });
                drop(removed);
            }
        })
    }

    pub fn emit(&self, event: EventName, details: EventDetails) {
        let callbacks: Vec<EventHandler> = self
            .listeners
            .lock()
            .ok()
            .and_then(|listeners| {
                listeners.get(&event).map(|values| {
                    values
                        .iter()
                        .map(|listener| Arc::clone(&listener.callback))
                        .collect()
                })
            })
            .unwrap_or_default();
        for callback in callbacks {
            let _ = catch_unwind(AssertUnwindSafe(|| callback(&details)));
        }
    }

    /// Whether an event has a listener, so details only listeners read can be skipped otherwise.
    pub fn has_listeners(&self, event: EventName) -> bool {
        self.listeners.lock().is_ok_and(|listeners| {
            listeners
                .get(&event)
                .is_some_and(|values| !values.is_empty())
        })
    }

    pub fn clear(&self) {
        let removed = self
            .listeners
            .lock()
            .ok()
            .map(|mut listeners| std::mem::take(&mut *listeners));
        drop(removed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ReenterOnDrop(Emitter, Arc<AtomicU64>);
    impl Drop for ReenterOnDrop {
        fn drop(&mut self) {
            assert!(self.0.listeners.try_lock().is_ok());
            self.0.clear();
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn unsubscribe_and_clear_release_callbacks_outside_the_listener_lock() {
        for clear in [false, true] {
            let emitter = Emitter::default();
            let drops = Arc::new(AtomicU64::new(0));
            let probe = ReenterOnDrop(emitter.clone(), Arc::clone(&drops));
            let cleanup = emitter.on(
                EventName::Error,
                Arc::new(move |_| {
                    let _ = &probe;
                }),
            );
            if clear {
                emitter.clear();
            }
            cleanup();
            assert_eq!(drops.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn a_retained_unsubscribe_function_does_not_keep_listeners_alive() {
        let emitter = Emitter::default();
        let weak = Arc::downgrade(&emitter.listeners);
        let cleanup = emitter.on(EventName::Error, Arc::new(|_| {}));
        drop(emitter);
        assert!(weak.upgrade().is_none());
        cleanup();
    }
}
