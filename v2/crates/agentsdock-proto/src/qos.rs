use crate::codec::{AdkFrame, FrameFlags, Priority};
use std::collections::{HashMap, VecDeque};

#[derive(Debug, Clone)]
pub struct QueuedFrame {
    pub frame: AdkFrame,
    /// Optional key for coalescable frames (e.g. "term:sess_1" or "reasoning:sess_1").
    /// Newer frames with the same key replace older unsent frames in O(1), preventing
    /// slow-link buffer bloat without disabling backpressure.
    pub coalesce_key: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QosMetrics {
    pub enqueued: [u64; 5],
    pub dequeued: [u64; 5],
    pub coalesced: u64,
    pub dropped_over_cap: u64,
    pub queued_bytes: usize,
}

/// 5-tier strict/weighted priority multiplexer with bounded per-connection queues and
/// in-place coalescing for transient frames.
pub struct QosScheduler {
    queues: [VecDeque<QueuedFrame>; 5],
    /// Maps coalesce_key -> (priority_idx, frame_seq) for active latest-wins replacement.
    coalesce_latest: HashMap<String, (usize, u64)>,
    max_queued_bytes: usize,
    /// Anti-starvation: after sending `starvation_burst` consecutive higher-priority frames,
    /// allow 1 frame from the highest non-empty lower tier (except P0 always preempts).
    starvation_burst: u32,
    high_tier_streak: u32,
    metrics: QosMetrics,
}

impl QosScheduler {
    pub fn new(max_queued_bytes: usize) -> Self {
        Self {
            queues: std::array::from_fn(|_| VecDeque::new()),
            coalesce_latest: HashMap::new(),
            max_queued_bytes: max_queued_bytes.max(64 * 1024),
            starvation_burst: 8,
            high_tier_streak: 0,
            metrics: QosMetrics::default(),
        }
    }

    pub fn enqueue(&mut self, item: QueuedFrame) -> bool {
        let prio_idx = item.frame.header.priority as usize;
        let frame_bytes = item.frame.payload.len();

        // Coalescable frame: replace existing unsent entry in-place if present.
        if item.frame.header.flags.has(FrameFlags::COALESCABLE) {
            if let Some(ref key) = item.coalesce_key {
                if let Some(&(old_prio, _)) = self.coalesce_latest.get(key) {
                    if let Some(pos) = self.queues[old_prio]
                        .iter()
                        .position(|q| q.coalesce_key.as_deref() == Some(key.as_str()))
                    {
                        let old = self.queues[old_prio].remove(pos).unwrap();
                        self.metrics.queued_bytes = self
                            .metrics
                            .queued_bytes
                            .saturating_sub(old.frame.payload.len());
                        self.metrics.coalesced += 1;
                    }
                }
                self.coalesce_latest
                    .insert(key.clone(), (prio_idx, item.frame.header.seq));
            }
        }

        // Enforce per-connection memory bound: shed lowest-priority coalescable/bulk frames first,
        // never dropping P0 control frames.
        while self.metrics.queued_bytes + frame_bytes > self.max_queued_bytes
            && prio_idx < Priority::P4BackgroundBulk as usize
        {
            if !self.evict_lowest_priority(prio_idx) {
                break;
            }
        }

        if self.metrics.queued_bytes + frame_bytes > self.max_queued_bytes
            && prio_idx != Priority::P0Control as usize
        {
            self.metrics.dropped_over_cap += 1;
            return false;
        }

        self.metrics.queued_bytes += frame_bytes;
        self.metrics.enqueued[prio_idx] += 1;
        self.queues[prio_idx].push_back(item);
        true
    }

    fn evict_lowest_priority(&mut self, incoming_prio: usize) -> bool {
        for p in (incoming_prio + 1..5).rev() {
            if let Some(evicted) = self.queues[p].pop_front() {
                self.metrics.queued_bytes = self
                    .metrics
                    .queued_bytes
                    .saturating_sub(evicted.frame.payload.len());
                if let Some(ref key) = evicted.coalesce_key {
                    self.coalesce_latest.remove(key);
                }
                self.metrics.dropped_over_cap += 1;
                return true;
            }
        }
        false
    }

    pub fn pop_next(&mut self) -> Option<AdkFrame> {
        // P0 always preempts unconditionally.
        if let Some(item) = self.pop_from(0) {
            return Some(item);
        }

        // Anti-starvation across P1..P4.
        if self.high_tier_streak >= self.starvation_burst {
            self.high_tier_streak = 0;
            for p in (2..5).rev() {
                if let Some(item) = self.pop_from(p) {
                    return Some(item);
                }
            }
        }

        for p in 1..5 {
            if let Some(item) = self.pop_from(p) {
                if p <= 2 {
                    self.high_tier_streak += 1;
                } else {
                    self.high_tier_streak = 0;
                }
                return Some(item);
            }
        }
        None
    }

    fn pop_from(&mut self, prio_idx: usize) -> Option<AdkFrame> {
        let item = self.queues[prio_idx].pop_front()?;
        self.metrics.queued_bytes = self
            .metrics
            .queued_bytes
            .saturating_sub(item.frame.payload.len());
        self.metrics.dequeued[prio_idx] += 1;
        if let Some(ref key) = item.coalesce_key {
            if self
                .coalesce_latest
                .get(key)
                .map(|&(_, seq)| seq == item.frame.header.seq)
                .unwrap_or(false)
            {
                self.coalesce_latest.remove(key);
            }
        }
        Some(item.frame)
    }

    pub fn is_empty(&self) -> bool {
        self.queues.iter().all(|q| q.is_empty())
    }

    pub fn len(&self) -> usize {
        self.queues.iter().map(|q| q.len()).sum()
    }

    pub fn metrics(&self) -> &QosMetrics {
        &self.metrics
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[test]
    fn p0_control_preempts_saturated_p4_bulk_queue() {
        let mut sched = QosScheduler::new(1024 * 1024);
        for i in 0..50 {
            sched.enqueue(QueuedFrame {
                frame: AdkFrame::new(
                    Priority::P4BackgroundBulk,
                    FrameFlags::NONE,
                    4,
                    i,
                    Bytes::from(vec![b'x'; 4096]),
                ),
                coalesce_key: None,
            });
        }
        sched.enqueue(QueuedFrame {
            frame: AdkFrame::new(
                Priority::P0Control,
                FrameFlags::NONE,
                0,
                999,
                Bytes::from_static(b"ctrl-c"),
            ),
            coalesce_key: None,
        });
        let first = sched.pop_next().unwrap();
        assert_eq!(first.header.priority, Priority::P0Control);
        assert_eq!(first.payload.as_ref(), b"ctrl-c");
    }

    #[test]
    fn coalescable_terminal_frames_keep_only_latest_state() {
        let mut sched = QosScheduler::new(1024 * 1024);
        for i in 0..100u64 {
            sched.enqueue(QueuedFrame {
                frame: AdkFrame::new(
                    Priority::P1ActiveStream,
                    FrameFlags::COALESCABLE,
                    1,
                    i,
                    Bytes::from(format!("screen-gen-{}", i)),
                ),
                coalesce_key: Some("term:sess_1".into()),
            });
        }
        assert_eq!(sched.len(), 1);
        assert_eq!(sched.metrics().coalesced, 99);
        let next = sched.pop_next().unwrap();
        assert_eq!(next.payload.as_ref(), b"screen-gen-99");
    }
}
