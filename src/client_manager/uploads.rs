//! Pull finite in-memory requests directly from the QUIC owner. No body worker,
//! pending chunk queue, or completion inferred from a queue notification.
use super::response_manager::ResponseRegistration;
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc, Mutex,
};

const CHUNK: usize = 8192;
const MAX_REQUESTS: usize = 32;
// A 64 MiB catalogue transfer plus framing leaves room for smaller requests.
const MAX_CAPACITY: usize = 96 * 1024 * 1024;

const ACTIVE: u8 = 0;
const COMPLETE: u8 = 1;
const ABORT: u8 = 2;
const EXPIRED: u8 = 3;
const RELEASED: u8 = 4;
// Independent of response delivery: the peer answered before our FIN.
// Preserve this bit even if the waiter exits before the owner polls.
const EARLY: u8 = 0x80;

/// Kept by exactly one connection, never reused by a successor. Contains
/// neither payload nor a socket. Only the owner can reset a QUIC stream.
pub(crate) struct Watch {
    stream: Option<u64>,
    live: Arc<AtomicU8>,
    owner: ResponseRegistration,
}

impl Watch {
    pub(crate) fn retain(&mut self, abort: impl FnOnce(u64)) -> bool {
        let state = self.live.load(Ordering::Acquire);
        if state == ABORT || state & EARLY != 0 {
            if let Some(stream) = self.stream.take() {
                abort(stream);
            }
        }
        match state & !EARLY {
            ACTIVE => true,
            ABORT | EXPIRED => !self.owner.try_cancel_upload(),
            // The body and its budget are gone. Keep only the registration
            // until the ordinary waiter leaves, so a busy table can be retried.
            COMPLETE => !self.owner.streamable && self.owner.current_generation(),
            _ => false,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Uploads(Arc<Mutex<VecDeque<Slot>>>);

struct Cursor {
    data: Vec<u8>,
    offset: usize,
}

struct Slot {
    owner: ResponseRegistration,
    ids: Option<(u64, String)>,
    live: Arc<AtomicU8>,
    capacity: usize,
    // None while borrowed by the owner loop. The admission stays charged.
    cursor: Option<Cursor>,
}

pub(crate) struct Lease {
    pool: Uploads,
    owner: ResponseRegistration,
    live: Arc<AtomicU8>,
}

impl Lease {
    pub(crate) fn release(&self, expired: bool) {
        self.pool
            .retire(ABORT, |s| Arc::ptr_eq(&s.live, &self.live));
        let next = if expired && !self.owner.streamable {
            EXPIRED
        } else {
            RELEASED
        };
        if self
            .live
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state & !EARLY == COMPLETE).then_some(next | (state & EARLY))
            })
            .is_ok()
            && next == EXPIRED
        {
            self.owner.try_cancel_upload();
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A subscriber may still be waiting asynchronously after FIN.
        self.release(!self.owner.subscribed);
    }
}

pub(crate) struct Connection<'a> {
    uploads: &'a Uploads,
    generation: u64,
}

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        self.uploads
            .retire(ABORT, |s| s.owner.generation() == self.generation);
    }
}

impl Uploads {
    pub(crate) fn connection(&self, generation: u64) -> Connection<'_> {
        Connection {
            uploads: self,
            generation,
        }
    }

    pub(crate) fn reserve(&self, owner: &ResponseRegistration, data: Vec<u8>) -> Result<Lease, ()> {
        let capacity = data.capacity();
        let mut slots = self.0.lock().unwrap();
        let charged = slots.iter().map(|s| s.capacity).sum::<usize>();
        if data.is_empty()
            || slots.len() >= MAX_REQUESTS
            || capacity > MAX_CAPACITY - charged
            || !owner.current_generation()
        {
            return Err(());
        }
        let live = Arc::new(AtomicU8::new(ACTIVE));
        slots.push_back(Slot {
            owner: owner.clone(),
            ids: None,
            live: live.clone(),
            capacity,
            cursor: Some(Cursor { data, offset: 0 }),
        });
        Ok(Lease {
            pool: self.clone(),
            owner: owner.clone(),
            live,
        })
    }

    pub(crate) fn clear(&self) -> usize {
        self.retire(ABORT, |_| true)
    }

    fn retire(&self, state: u8, matches: impl Fn(&Slot) -> bool) -> usize {
        let mut retired = Vec::new();
        let mut cancelled = Vec::new();
        let mut count = 0;
        let mut slots = self.0.lock().unwrap();
        for _ in 0..slots.len() {
            let slot = slots.pop_front().unwrap();
            if matches(&slot)
                && slot
                    .live
                    .compare_exchange(ACTIVE, state, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                count += 1;
                if state == ABORT {
                    cancelled.push(slot.owner.clone());
                }
                if slot.cursor.is_some() {
                    retired.push(slot);
                    continue;
                }
            }
            slots.push_back(slot);
        }
        drop(slots);
        drop(retired);
        for owner in cancelled {
            owner.try_cancel_upload();
        }
        count
    }
}

impl Connection<'_> {
    pub(crate) fn opened(
        &self,
        owner: &ResponseRegistration,
        stream: u64,
        connection: &str,
    ) -> Option<Watch> {
        let mut slots = self.uploads.0.lock().unwrap();
        if let Some(slot) = slots.iter_mut().find(|s| s.owner.same_request(owner)) {
            if slot.owner.generation() == self.generation && slot.ids.is_none() {
                slot.ids = Some((stream, connection.to_owned()));
                return Some(Watch {
                    stream: Some(stream),
                    live: slot.live.clone(),
                    owner: owner.clone(),
                });
            }
        }
        None
    }

    pub(crate) fn finished(&self, stream: u64, connection: &str) {
        self.end(stream, connection, COMPLETE | EARLY);
    }

    pub(crate) fn closing(&self, stream: u64, connection: &str) {
        self.end(stream, connection, COMPLETE);
    }

    fn end(&self, stream: u64, connection: &str, state: u8) {
        self.uploads.retire(state, |s| {
            s.owner.generation() == self.generation
                && s.ids
                    .as_ref()
                    .is_some_and(|(id, name)| *id == stream && name == connection)
        });
    }

    /// Examine each candidate at most once. A blocked socket waits for IO.
    /// The caller wakes the loop on progress only. Quiche suppresses FIN
    /// itself on short writes, so request FIN again with the remaining suffix.
    pub(crate) fn drive(
        &self,
        connection: &str,
        mut write: impl FnMut(u64, &[u8], bool) -> Result<usize, ()>,
    ) -> bool {
        let pool = &self.uploads.0;
        let n = pool.lock().unwrap().len();
        for _ in 0..n {
            let (mut cursor, owner, ids, live) = {
                let mut slots = pool.lock().unwrap();
                let Some(slot) = slots.front_mut() else { break };
                let picked = match &slot.ids {
                    Some(ids)
                        if slot.owner.generation() == self.generation && ids.1 == connection =>
                    {
                        slot.cursor
                            .take()
                            .map(|c| (c, slot.owner.clone(), ids.clone(), slot.live.clone()))
                    }
                    _ => None,
                };
                slots.rotate_left(1);
                let Some(picked) = picked else { continue };
                picked
            };
            let end = (cursor.offset + CHUNK).min(cursor.data.len());
            let bytes = &cursor.data[cursor.offset..end];
            let wrote = match owner.upload_ready(&ids, self.generation) {
                Some(true) if live.load(Ordering::Acquire) == ACTIVE => {
                    write(ids.0, bytes, end == cursor.data.len())
                        .ok()
                        .filter(|v| *v <= bytes.len())
                }
                None => Some(0), // response table busy, retry on a subsequent poll
                _ => None,
            };
            cursor.offset += wrote.unwrap_or_default();
            let done = wrote.is_none() || cursor.offset == cursor.data.len();
            let mut slots = pool.lock().unwrap();
            let index = slots
                .iter()
                .position(|s| Arc::ptr_eq(&s.live, &live))
                .unwrap();
            if done || live.load(Ordering::Acquire) != ACTIVE || !owner.current_generation() {
                let state = if cursor.offset == cursor.data.len() {
                    COMPLETE
                } else {
                    ABORT
                };
                let _ = live.compare_exchange(ACTIVE, state, Ordering::AcqRel, Ordering::Acquire);
                let retired = slots.remove(index);
                drop(slots);
                drop(retired);
            } else {
                slots[index].cursor = Some(cursor);
                drop(slots);
            }
            if live.load(Ordering::Acquire) == ABORT {
                owner.try_cancel_upload();
            }
            if wrote.is_some_and(|n| n != 0) {
                return true;
            }
        }
        false
    }
}
