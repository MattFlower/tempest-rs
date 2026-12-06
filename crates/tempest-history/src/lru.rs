//! A small map that forgets what was used longest ago.

use std::collections::HashMap;

pub(crate) struct Lru<V> {
    limit: usize,
    tick: u64,
    entries: HashMap<String, (u64, V)>,
}

impl<V> Lru<V> {
    pub fn new(limit: usize) -> Self {
        Self { limit, tick: 0, entries: HashMap::new() }
    }

    /// Look an entry up without updating its recency.
    pub fn peek(&self, key: &str) -> Option<&V> {
        self.entries.get(key).map(|(_, value)| value)
    }

    /// Look an entry up, which counts as using it.
    pub fn get(&mut self, key: &str) -> Option<&V> {
        self.tick += 1;
        let entry = self.entries.get_mut(key)?;
        entry.0 = self.tick;
        Some(&entry.1)
    }

    pub fn insert(&mut self, key: String, value: V) {
        self.tick += 1;
        self.entries.insert(key, (self.tick, value));
        self.prune();
    }

    /// Take an entry out, to change it and put it back.
    pub fn remove(&mut self, key: &str) -> Option<V> {
        self.entries.remove(key).map(|(_, value)| value)
    }

    /// Keep only the entries whose key passes.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn retain(&mut self, mut keep: impl FnMut(&str) -> bool) {
        self.entries.retain(|key, _| keep(key));
    }

    /// Keep only the entries whose key passes, returning displaced values so
    /// callers can drop them outside a lock.
    pub fn retain_returning_dropped(&mut self, mut keep: impl FnMut(&str) -> bool) -> Vec<V> {
        let dead: Vec<String> = self.entries.keys().filter(|key| !keep(key)).cloned().collect();
        dead.into_iter()
            .filter_map(|key| self.entries.remove(&key).map(|(_, value)| value))
            .collect()
    }

    fn prune(&mut self) {
        while self.entries.len() > self.limit {
            let oldest = self.entries.iter().min_by_key(|(_, (used, _))| *used);
            let Some(key) = oldest.map(|(key, _)| key.clone()) else {
                break;
            };
            self.entries.remove(&key);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entry_used_longest_ago_goes_first() {
        let mut lru = Lru::new(2);
        lru.insert("a".into(), 1);
        lru.insert("b".into(), 2);
        assert_eq!(lru.get("a"), Some(&1));
        lru.insert("c".into(), 3);
        assert!(lru.contains("a") && lru.contains("c") && !lru.contains("b"));
        lru.retain(|key| key != "a");
        assert_eq!(lru.len(), 1);
        assert_eq!(lru.get("missing"), None);
    }
}
