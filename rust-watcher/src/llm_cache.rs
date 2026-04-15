//! LLM result cache to avoid re-summarizing unchanged window content.
//!
//! Sitting on one window with unchanged content used to burn ~4s of LLM per
//! 5s enrichment cycle indefinitely. This cache keys by (app, title, content_hash)
//! and reuses cached summaries when the same window shows the same OCR text.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::time::Instant;

use crate::llm::LlmSummary;

pub struct LlmCache {
    entries: HashMap<(String, String, u64), (LlmSummary, Instant)>,
    ttl_secs: u64,
    max_entries: usize,
    pub hits: u64,
    pub misses: u64,
}

impl LlmCache {
    pub fn new(ttl_secs: u64, max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            ttl_secs,
            max_entries,
            hits: 0,
            misses: 0,
        }
    }

    /// Compute content hash for OCR text.
    pub fn hash_content(text: &str) -> u64 {
        let mut h = DefaultHasher::new();
        text.hash(&mut h);
        h.finish()
    }

    /// Look up a cached summary. Returns None on miss.
    pub fn get(&mut self, app: &str, title: &str, content_hash: u64) -> Option<LlmSummary> {
        let key = (app.to_string(), title.to_string(), content_hash);
        if let Some((summary, _)) = self.entries.get(&key) {
            self.hits += 1;
            Some(summary.clone())
        } else {
            self.misses += 1;
            None
        }
    }

    /// Store a summary in the cache.
    pub fn insert(&mut self, app: &str, title: &str, content_hash: u64, summary: LlmSummary) {
        let key = (app.to_string(), title.to_string(), content_hash);
        self.entries.insert(key, (summary, Instant::now()));
        self.evict_if_needed();
    }

    /// Evict expired entries and trim to max_entries if over capacity.
    pub fn evict_if_needed(&mut self) {
        let now = Instant::now();
        let ttl = self.ttl_secs;
        self.entries
            .retain(|_, (_, t)| now.duration_since(*t).as_secs() < ttl);

        if self.entries.len() > self.max_entries {
            // Drop oldest half to bound memory
            let mut items: Vec<_> = self.entries.drain().collect();
            items.sort_by_key(|(_, (_, t))| *t);
            let keep_n = self.max_entries / 2;
            for (k, v) in items.into_iter().rev().take(keep_n) {
                self.entries.insert(k, v);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn hit_rate_pct(&self) -> u64 {
        let total = self.hits + self.misses;
        if total == 0 {
            0
        } else {
            (self.hits * 100) / total
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(text: &str) -> LlmSummary {
        LlmSummary {
            keywords: vec![text.into()],
            summary: Some(text.into()),
            ..Default::default()
        }
    }

    #[test]
    fn test_hash_content_deterministic() {
        assert_eq!(
            LlmCache::hash_content("hello world"),
            LlmCache::hash_content("hello world")
        );
        assert_ne!(
            LlmCache::hash_content("hello world"),
            LlmCache::hash_content("hello world!")
        );
    }

    #[test]
    fn test_cache_miss_then_hit() {
        let mut cache = LlmCache::new(300, 64);
        let h = LlmCache::hash_content("screen text");

        assert!(cache.get("Code", "main.rs", h).is_none());
        assert_eq!(cache.misses, 1);
        assert_eq!(cache.hits, 0);

        cache.insert("Code", "main.rs", h, summary("coding in rust"));

        let hit = cache.get("Code", "main.rs", h).unwrap();
        assert_eq!(hit.summary.as_deref(), Some("coding in rust"));
        assert_eq!(cache.hits, 1);
    }

    #[test]
    fn test_cache_miss_on_different_content() {
        let mut cache = LlmCache::new(300, 64);
        cache.insert(
            "Code",
            "main.rs",
            LlmCache::hash_content("first"),
            summary("a"),
        );

        // Same app + title but different content → miss
        let h2 = LlmCache::hash_content("second");
        assert!(cache.get("Code", "main.rs", h2).is_none());
    }

    #[test]
    fn test_cache_miss_on_different_window() {
        let mut cache = LlmCache::new(300, 64);
        let h = LlmCache::hash_content("same text");
        cache.insert("Code", "main.rs", h, summary("a"));

        // Different app → miss
        assert!(cache.get("Claude", "main.rs", h).is_none());
        // Different title → miss
        assert!(cache.get("Code", "lib.rs", h).is_none());
    }

    #[test]
    fn test_cache_respects_max_entries() {
        let mut cache = LlmCache::new(300, 4);
        for i in 0..10 {
            cache.insert(
                &format!("app{i}"),
                "title",
                i as u64,
                summary(&format!("s{i}")),
            );
        }
        // After exceeding max, eviction keeps at most max_entries/2 = 2
        // (the "keep newest half" policy)
        assert!(cache.len() <= 4);
    }

    #[test]
    fn test_hit_rate_calculation() {
        let mut cache = LlmCache::new(300, 64);
        let h = LlmCache::hash_content("x");

        cache.get("a", "b", h); // miss
        cache.insert("a", "b", h, summary("s"));
        cache.get("a", "b", h); // hit
        cache.get("a", "b", h); // hit
        cache.get("c", "d", h); // miss

        assert_eq!(cache.hits, 2);
        assert_eq!(cache.misses, 2);
        assert_eq!(cache.hit_rate_pct(), 50);
    }
}
