//! Giving the replay store's memory back.
//!
//! Each tracker holds its session's whole history twice, the client's copy and
//! the forwarded one, as `serde_json::Value` trees, plus up to
//! [`MAX_ALTERNATE_PREFIXES`] other streams. Replaying 300 real prefixes into
//! a second proxy cost about 2.6 MB of RSS per tracker, some four times the
//! JSON. A tracker idle past the session TTL is never read again: every
//! accessor checks the TTL first, and its disk copy ages out on the same hour.
//! Yet nothing removed it. Only a later turn on the same key, or LRU pressure
//! at [`REPLAY_STORE_CAPACITY`] sessions, did, so a day of sessions stayed
//! resident (1.3 GB plus 3.7 GB swapped on 2026-12-19).
//!
//! A parked turn whose response never came (an upstream 4xx, a client that
//! hung up) holds two full message arrays the same way, until
//! [`PENDING_CAPACITY`] newer turns push it out.
//!
//! [`SessionReplayStore::release_idle`] runs on a timer and frees what no
//! session can still ask for. It hollows idle trackers rather than removing
//! them. The entry keeps its `last_activity`, so [`SessionReplayStore::idle_seconds`]
//! still answers for the cold-prefix gate, and the next turn on that key takes
//! the same `IdlePastTtl` path it always did. Under a byte cap it also drops
//! live trackers whose disk copy is current; [`SessionReplayStore::hydrate`]
//! loads those back on their next turn, the same path a restart takes.

use super::*;

/// What one [`SessionReplayStore::release_idle`] pass freed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ReleaseOutcome {
    /// Trackers idle past the TTL whose messages were dropped.
    pub idle_trackers_hollowed: usize,
    /// Live trackers dropped under the byte cap; each has a current disk copy.
    pub trackers_spilled: usize,
    /// Parked turns older than the TTL, whose response never came.
    pub stale_pending_dropped: usize,
    /// Persisted prefixes past [`PERSIST_MAX_AGE`] removed from disk.
    pub stale_files_removed: usize,
    /// Estimated heap the above held. See [`approx_heap_bytes`].
    pub approx_bytes_released: usize,
}

impl ReleaseOutcome {
    /// Whether the pass freed anything at all.
    pub fn released_anything(&self) -> bool {
        self.idle_trackers_hollowed + self.trackers_spilled + self.stale_pending_dropped > 0
    }
}

/// What the store holds right now, for `/debug/memory`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct ReplayMemoryStats {
    pub trackers: usize,
    /// Trackers inside the TTL that still hold messages.
    pub live_trackers: usize,
    /// Messages across every primary and alternate, both copies.
    pub tracker_messages: usize,
    pub tracker_approx_bytes: usize,
    pub pending_turns: usize,
    pub pending_approx_bytes: usize,
    pub head_index_entries: usize,
    pub persisted_heads: usize,
    pub fetched_sessions: usize,
}

/// Estimated heap behind one JSON value: string buffers, array slots, and per
/// entry of an object (`preserve_order` makes it an `IndexMap`) the key, the
/// value slot and about two words of table. An estimate for deciding and
/// reporting, never an allocator figure.
pub fn approx_heap_bytes(value: &Value) -> usize {
    match value {
        Value::String(s) => s.capacity(),
        Value::Array(items) => messages_heap_bytes(items),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                k.capacity()
                    + std::mem::size_of::<String>()
                    + std::mem::size_of::<Value>()
                    + 2 * std::mem::size_of::<usize>()
                    + approx_heap_bytes(v)
            })
            .sum(),
        _ => 0,
    }
}

fn messages_heap_bytes(messages: &Vec<Value>) -> usize {
    messages.capacity() * std::mem::size_of::<Value>()
        + messages.iter().map(approx_heap_bytes).sum::<usize>()
}

fn tracker_heap_bytes(tracker: &PrefixReplayTracker) -> usize {
    messages_heap_bytes(&tracker.last_original_messages)
        + messages_heap_bytes(&tracker.last_forwarded_messages)
        + tracker
            .alternates
            .iter()
            .map(|(_, o, f, _)| messages_heap_bytes(o) + messages_heap_bytes(f))
            .sum::<usize>()
}

fn pending_heap_bytes(turn: &PendingTurn) -> usize {
    messages_heap_bytes(&turn.original_messages) + messages_heap_bytes(&turn.forwarded_messages)
}

/// Whether `session_key`'s file on disk was written no earlier than the
/// tracker last changed, and is young enough for [`hydrate`] to load. Only
/// then does dropping the tracker lose nothing but its alternates, which the
/// caller has already ruled out. An adoption installs content without writing
/// it, so it moves `last_activity` past the file and fails this check.
///
/// The kernel stamps mtime from a coarse clock, one tick (up to 10 ms) behind,
/// so a file written right after the change can look older than it; the
/// test caught exactly that. [`MTIME_SLACK`] absorbs it.
///
/// [`hydrate`]: SessionReplayStore::hydrate
fn current_on_disk(dir: &std::path::Path, session_key: &str, idle: Duration) -> bool {
    let Ok(written) =
        std::fs::metadata(persisted_path(dir, session_key)).and_then(|m| m.modified())
    else {
        return false;
    };
    let Ok(file_age) = written.elapsed() else {
        // Written "in the future" by clock skew: the file is newer than
        // anything in memory.
        return true;
    };
    file_age <= idle + MTIME_SLACK && file_age <= PERSIST_MAX_AGE
}

/// See [`current_on_disk`].
const MTIME_SLACK: Duration = Duration::from_millis(50);

impl SessionReplayStore {
    /// Free what no session can still ask for. See the module docs.
    ///
    /// `byte_cap` bounds the estimated heap of live trackers; `0` means no cap.
    /// It only ever drops trackers that [`hydrate`](Self::hydrate) can load
    /// back whole, so it can fall short of the cap rather than lose a prefix.
    pub fn release_idle(&self, byte_cap: usize) -> ReleaseOutcome {
        let mut out = ReleaseOutcome::default();
        // Dropped after every lock is released: freeing a large `Value` tree
        // walks all of it, and requests wait on these mutexes.
        let mut garbage: Vec<Vec<Value>> = Vec::new();

        let mut in_flight = std::collections::HashSet::new();
        if let Ok(mut pending) = self.pending.lock() {
            let stale: Vec<String> = pending
                .iter()
                .filter(|(_, turn)| turn.parked_at.elapsed() > self.session_ttl)
                .map(|(id, _)| id.clone())
                .collect();
            for id in stale {
                if let Some(turn) = pending.pop(&id) {
                    out.stale_pending_dropped += 1;
                    out.approx_bytes_released += pending_heap_bytes(&turn);
                    garbage.push(turn.original_messages);
                    garbage.push(turn.forwarded_messages);
                }
            }
            in_flight.extend(pending.iter().map(|(_, turn)| turn.session_key.clone()));
        }

        let mut sized = self
            .sized
            .lock()
            .map(|mut m| std::mem::take(&mut *m))
            .unwrap_or_default();
        let mut still_sized = std::collections::HashMap::with_capacity(sized.len());
        if let Ok(mut trackers) = self.trackers.lock() {
            // Most recently used first, as the LRU iterates.
            let mut live: Vec<(String, usize, Duration)> = Vec::new();
            let mut live_bytes = 0usize;
            for (key, tracker) in trackers.iter_mut() {
                // Every change to a tracker's messages moves `last_activity`
                // except `invalidate`, which only shrinks them, so a stale size
                // errs high and at worst spills a tracker a pass early.
                let bytes = match sized.remove(key) {
                    Some((at, bytes)) if at == tracker.last_activity => bytes,
                    _ => tracker_heap_bytes(tracker),
                };
                if bytes == 0 {
                    continue;
                }
                let idle = tracker.last_activity.elapsed();
                if idle > self.session_ttl {
                    self.unindex_head(key, tracker);
                    garbage.push(std::mem::take(&mut tracker.last_original_messages));
                    garbage.push(std::mem::take(&mut tracker.last_forwarded_messages));
                    for (_, o, f, _) in std::mem::take(&mut tracker.alternates) {
                        garbage.push(o);
                        garbage.push(f);
                    }
                    out.idle_trackers_hollowed += 1;
                    out.approx_bytes_released += bytes;
                    continue;
                }
                live_bytes += bytes;
                still_sized.insert(key.clone(), (tracker.last_activity, bytes));
                let spillable = tracker.alternates.is_empty()
                    && !tracker.last_forwarded_messages.is_empty()
                    && !in_flight.contains(key);
                if spillable {
                    live.push((key.clone(), bytes, idle));
                }
            }
            if byte_cap > 0
                && live_bytes > byte_cap
                && let Some(dir) = self.persist_dir.as_deref()
            {
                for (key, bytes, idle) in live.into_iter().rev() {
                    if live_bytes <= byte_cap {
                        break;
                    }
                    if !current_on_disk(dir, &key, idle) {
                        continue;
                    }
                    if let Some(tracker) = trackers.pop(&key) {
                        self.unindex_head(&key, &tracker);
                        still_sized.remove(&key);
                        live_bytes -= bytes;
                        out.trackers_spilled += 1;
                        out.approx_bytes_released += bytes;
                        garbage.push(tracker.last_original_messages);
                        garbage.push(tracker.last_forwarded_messages);
                    }
                }
            }
        }

        if let Ok(mut map) = self.sized.lock() {
            *map = still_sized;
        }
        drop(sized);
        if out.released_anything()
            && let Ok(mut index) = self.head_index.lock()
        {
            index.shrink_to_fit();
        }
        if let Some(dir) = self.persist_dir.as_deref() {
            out.stale_files_removed = sweep_stale_prefixes(dir);
            if let Ok(mut heads) = self.persisted_heads.lock() {
                let before = heads.len();
                heads.retain(|path, _| path.exists());
                if heads.len() < before {
                    heads.shrink_to_fit();
                }
            }
        }
        drop(garbage);
        out
    }

    /// Entry counts and estimated heap, for `/debug/memory`. Walks every held
    /// message under the trackers lock, so it is for an operator's curl, not
    /// for a hot path.
    pub fn memory_stats(&self) -> ReplayMemoryStats {
        let mut stats = ReplayMemoryStats::default();
        if let Ok(trackers) = self.trackers.lock() {
            stats.trackers = trackers.len();
            for (_, tracker) in trackers.iter() {
                let bytes = tracker_heap_bytes(tracker);
                stats.tracker_approx_bytes += bytes;
                stats.tracker_messages += tracker.last_original_messages.len()
                    + tracker.last_forwarded_messages.len()
                    + tracker
                        .alternates
                        .iter()
                        .map(|(_, o, f, _)| o.len() + f.len())
                        .sum::<usize>();
                if bytes > 0 && tracker.last_activity.elapsed() <= self.session_ttl {
                    stats.live_trackers += 1;
                }
            }
        }
        if let Ok(pending) = self.pending.lock() {
            stats.pending_turns = pending.len();
            stats.pending_approx_bytes = pending.iter().map(|(_, t)| pending_heap_bytes(t)).sum();
        }
        stats.head_index_entries = self.head_index.lock().map(|i| i.len()).unwrap_or(0);
        stats.persisted_heads = self.persisted_heads.lock().map(|h| h.len()).unwrap_or(0);
        stats.fetched_sessions = self.fetched.lock().map(|f| f.len()).unwrap_or(0);
        stats
    }
}
