//! Bounded table of peer connections, kept apart from XPC so that it can be tested.
use std::collections::BTreeMap;

/// Entries are numbered in order of arrival. A pointer would not do as the key: XPC can
/// give a new connection the address of one that is gone.
pub struct Slots<T> {
    limit: usize,
    next: u64,
    entries: BTreeMap<u64, Slot<T>>,
}

struct Slot<T> {
    used: bool,
    _value: T,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    First,
    Repeated,
    /// The connection was closed or made room for another one.
    Gone,
}

impl<T> Slots<T> {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            next: 0,
            entries: BTreeMap::new(),
        }
    }

    /// Adds a connection. When all slots are taken, the oldest one without a request makes
    /// room: XPC drops messages of peers with a foreign signature, so theirs stay unused.
    pub fn insert(&mut self, value: T) -> Option<u64> {
        if self.entries.len() >= self.limit {
            let unused = self.entries.iter().find(|(_, slot)| !slot.used);
            let id = *unused?.0;
            self.entries.remove(&id);
        }
        let id = self.next;
        self.next += 1;
        self.entries.insert(
            id,
            Slot {
                used: false,
                _value: value,
            },
        );
        Some(id)
    }

    pub fn begin_request(&mut self, id: u64) -> Request {
        match self.entries.get_mut(&id) {
            None => Request::Gone,
            Some(slot) if slot.used => Request::Repeated,
            Some(slot) => {
                slot.used = true;
                Request::First
            }
        }
    }

    pub fn remove(&mut self, id: u64) {
        self.entries.remove(&id);
    }

    /// Removes a connection that never sent a request.
    pub fn expire(&mut self, id: u64) {
        if self.entries.get(&id).is_some_and(|slot| !slot.used) {
            self.entries.remove(&id);
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_connection_makes_room_and_a_working_one_does_not() {
        let mut slots = Slots::new(2);
        let first = slots.insert("first").unwrap();
        let second = slots.insert("second").unwrap();
        assert_eq!(slots.begin_request(first), Request::First);
        assert_eq!(slots.begin_request(first), Request::Repeated);

        let third = slots.insert("third").unwrap();
        assert_eq!(slots.begin_request(second), Request::Gone);
        assert_eq!(slots.begin_request(third), Request::First);
        assert_eq!(slots.insert("fourth"), None);
    }

    #[test]
    fn an_old_timer_cannot_close_a_later_connection() {
        let mut slots = Slots::new(2);
        let gone = slots.insert("same address").unwrap();
        slots.remove(gone);
        let current = slots.insert("same address").unwrap();
        slots.expire(gone);
        assert_eq!(slots.begin_request(current), Request::First);
        slots.expire(current);
        assert_eq!(slots.begin_request(current), Request::Repeated);
    }
}
