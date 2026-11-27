//! Dynamic table ranges held by more than one list. Descriptors are made
//! before a range is offered, and its last holder gives the slots back.

use std::collections::HashMap;

pub(crate) type Key = (u64, u32, u64);

struct Entry {
    n: u32,
    refs: u32,
    key: Key,
    frame: u64,
}

#[derive(Default)]
pub(crate) struct SharedTables {
    by_key: HashMap<Key, u32>,
    by_first: HashMap<u32, Entry>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Leave {
    NotShared,
    Held,
    Last,
}

impl SharedTables {
    pub(crate) fn join(&mut self, key: Key, frame: u64, window: u64) -> Option<(u32, u32)> {
        let &first = self.by_key.get(&key)?;
        let entry = self.by_first.get_mut(&first)?;
        if frame.saturating_sub(entry.frame) > window {
            return None;
        }
        entry.refs += 1;
        Some((first, entry.n))
    }

    pub(crate) fn offer(&mut self, key: Key, first: u32, n: u32, frame: u64) -> bool {
        if self.by_first.contains_key(&first)
            || self
                .by_key
                .get(&key)
                .and_then(|first| self.by_first.get(first))
                .is_some_and(|entry| entry.frame == frame)
        {
            return false;
        }
        self.by_key.insert(key, first);
        self.by_first.insert(
            first,
            Entry {
                n,
                refs: 1,
                key,
                frame,
            },
        );
        true
    }

    pub(crate) fn leave(&mut self, first: u32) -> Leave {
        let Some(entry) = self.by_first.get_mut(&first) else {
            return Leave::NotShared;
        };
        entry.refs -= 1;
        if entry.refs != 0 {
            return Leave::Held;
        }
        let key = entry.key;
        self.by_first.remove(&first);
        if self.by_key.get(&key) == Some(&first) {
            self.by_key.remove(&key);
        }
        Leave::Last
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.by_first.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Key = (0x1000, 8, 42);

    #[test]
    fn joins_hold_a_range_until_the_last_leave() {
        let mut tables = SharedTables::default();
        assert!(tables.offer(KEY, 100, 8, 5));
        assert_eq!(tables.join(KEY, 5, 0), Some((100, 8)));
        assert_eq!(tables.join(KEY, 5, 0), Some((100, 8)));
        assert_eq!(tables.len(), 1);
        assert_eq!(tables.leave(100), Leave::Held);
        assert_eq!(tables.leave(100), Leave::Held);
        assert_eq!(tables.leave(100), Leave::Last);
        assert_eq!(tables.join(KEY, 5, 0), None);
        assert_eq!(tables.len(), 0);
    }

    #[test]
    fn only_the_last_holder_frees_a_range_in_either_order() {
        for owner_first in [true, false] {
            let mut tables = SharedTables::default();
            let owner = 100;
            assert!(tables.offer(KEY, owner, 8, 5));
            let (joiner, _) = tables.join(KEY, 5, 0).unwrap();
            let order = if owner_first {
                [owner, joiner]
            } else {
                [joiner, owner]
            };
            assert_eq!(tables.leave(order[0]), Leave::Held);
            assert_eq!(tables.len(), 1);
            assert_eq!(tables.leave(order[1]), Leave::Last);
            assert_eq!(tables.len(), 0);
        }
    }

    #[test]
    fn joins_stay_within_the_frame_window() {
        let mut tables = SharedTables::default();
        assert!(tables.offer(KEY, 100, 8, 5));
        assert_eq!(tables.join(KEY, 5, 0), Some((100, 8)));
        assert_eq!(tables.join(KEY, 6, 0), None);
        assert_eq!(tables.join(KEY, 6, 1), Some((100, 8)));
        assert_eq!(tables.join(KEY, 7, 1), None);
        assert_eq!(tables.leave(100), Leave::Held);
        assert_eq!(tables.leave(100), Leave::Held);
        assert_eq!(tables.leave(100), Leave::Last);
    }

    #[test]
    fn leaving_an_old_range_keeps_the_new_key_mapping() {
        let mut tables = SharedTables::default();
        assert!(tables.offer(KEY, 100, 8, 5));
        assert!(tables.offer(KEY, 200, 8, 6));
        assert_eq!(tables.len(), 2);
        assert_eq!(tables.leave(100), Leave::Last);
        assert_eq!(tables.join(KEY, 6, 0), Some((200, 8)));
        assert_eq!(tables.leave(200), Leave::Held);
        assert_eq!(tables.leave(200), Leave::Last);
        assert_eq!(tables.len(), 0);
    }

    #[test]
    fn a_second_maker_in_the_same_frame_keeps_its_own_range() {
        let mut tables = SharedTables::default();
        assert!(tables.offer(KEY, 100, 8, 5));
        assert!(!tables.offer(KEY, 200, 8, 5));
        assert_eq!(tables.len(), 1);
        assert_eq!(tables.leave(200), Leave::NotShared);
        assert_eq!(tables.join(KEY, 5, 0), Some((100, 8)));
        assert_eq!(tables.leave(100), Leave::Held);
        assert_eq!(tables.leave(100), Leave::Last);
    }

    #[test]
    fn an_unknown_range_is_not_shared() {
        let mut tables = SharedTables::default();
        assert_eq!(tables.leave(100), Leave::NotShared);
        assert_eq!(tables.len(), 0);
    }

    #[test]
    fn an_offered_first_cannot_be_registered_again() {
        let mut tables = SharedTables::default();
        let other = (0x2000, 8, 43);
        assert!(tables.offer(KEY, 100, 8, 5));
        assert!(!tables.offer(other, 100, 8, 6));
        assert_eq!(tables.join(other, 6, 0), None);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables.leave(100), Leave::Last);
        assert_eq!(tables.join(KEY, 5, 0), None);
    }
}
