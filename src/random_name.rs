//! Short, readable names for new workspaces.
//!
//! A workspace created without a name gets one of these instead of the folder
//! it starts in: a workspace's first folder is often the same home directory
//! for every workspace, so folder-derived names would all read alike.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const ADJECTIVES: &[&str] = &[
    "amber", "brave", "calm", "clever", "coral", "crisp", "eager", "gentle", "golden", "hardy",
    "jolly", "keen", "lucky", "mellow", "nimble", "quiet", "rapid", "silver", "sunny", "tidy",
    "vivid", "warm", "wise", "young",
];

const NOUNS: &[&str] = &[
    "anchor", "badger", "beacon", "canyon", "cedar", "comet", "falcon", "garden", "harbor",
    "heron", "island", "juniper", "kettle", "lagoon", "meadow", "orbit", "otter", "pebble",
    "quill", "river", "saddle", "timber", "valley", "willow",
];

/// Shared generator state. Zero means "not seeded yet".
static STATE: AtomicU64 = AtomicU64::new(0);

/// A fresh `adjective-noun` name, such as `calm-otter`.
pub(crate) fn workspace_name() -> String {
    let mut state = STATE.load(Ordering::Relaxed);
    if state == 0 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0);
        state = (nanos ^ ((std::process::id() as u64) << 32)) | 1;
    }
    let (state, adjective) = step(state, ADJECTIVES.len());
    let (state, noun) = step(state, NOUNS.len());
    STATE.store(state, Ordering::Relaxed);
    format!("{}-{}", ADJECTIVES[adjective], NOUNS[noun])
}

/// One xorshift64 step, returning the next state and an index below `bound`.
fn step(mut state: u64, bound: usize) -> (u64, usize) {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    let index = ((state >> 33) as usize) % bound;
    (state | 1, index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_two_lowercase_words_and_keep_changing() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let name = workspace_name();
            let (adjective, noun) = name.split_once('-').expect("adjective-noun");
            assert!(ADJECTIVES.contains(&adjective), "{name}");
            assert!(NOUNS.contains(&noun), "{name}");
            assert!(
                name.chars()
                    .all(|character| character.is_ascii_lowercase() || character == '-'),
                "{name}"
            );
            seen.insert(name);
        }
        assert!(seen.len() > 100, "only {} distinct names", seen.len());
    }
}
