use bytes::Bytes;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitterPop {
    Packet(Bytes),
    /// Use the next packet's embedded Opus FEC data to reconstruct the missing frame.
    FecFromNext(Bytes),
    /// Trigger Opus PLC concealment when neither the packet nor its successor is available.
    PlcConceal,
}

#[inline]
fn seq_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
fn seq_ge(a: u32, b: u32) -> bool {
    !seq_lt(a, b)
}

/// Bounded 40–80ms audio jitter buffer supporting out-of-order reassembly, in-band FEC, PLC,
/// and silence/DTX resynchronization so clock drift during silence never causes permanent drops.
pub struct AudioJitterBuffer {
    packets: BTreeMap<u32, Bytes>,
    initialized: bool,
    started: bool,
    next_play_seq: u32,
    min_prefill_frames: usize,
    max_buffer_frames: usize,
    max_plc_frames: u32,
    consecutive_underrun: u32,
    pub total_pushed: u64,
    pub late_drops: u64,
    pub overflow_drops: u64,
    pub plc_count: u64,
    pub fec_count: u64,
    pub resync_count: u64,
}

impl AudioJitterBuffer {
    pub fn new(min_prefill_frames: usize, max_buffer_frames: usize) -> Self {
        Self {
            packets: BTreeMap::new(),
            initialized: false,
            started: false,
            next_play_seq: 0,
            min_prefill_frames: min_prefill_frames.clamp(1, 4),
            max_buffer_frames: max_buffer_frames.clamp(4, 16),
            max_plc_frames: 4,
            consecutive_underrun: 0,
            total_pushed: 0,
            late_drops: 0,
            overflow_drops: 0,
            plc_count: 0,
            fec_count: 0,
            resync_count: 0,
        }
    }

    pub fn reset(&mut self) {
        self.packets.clear();
        self.initialized = false;
        self.started = false;
        self.next_play_seq = 0;
        self.consecutive_underrun = 0;
    }

    pub fn push(&mut self, seq: u32, payload: Bytes) {
        self.total_pushed += 1;
        if !self.initialized {
            self.initialized = true;
            self.next_play_seq = seq;
            self.consecutive_underrun = 0;
        }
        if self.started && seq_lt(seq, self.next_play_seq) {
            self.late_drops += 1;
            return;
        }
        if !self.started && seq_lt(seq, self.next_play_seq) {
            self.next_play_seq = seq;
        }

        self.packets.insert(seq, payload);
        while self.packets.len() > self.max_buffer_frames {
            if let Some((oldest_seq, _)) = self.packets.pop_first() {
                self.overflow_drops += 1;
                if seq_ge(oldest_seq, self.next_play_seq) {
                    self.next_play_seq = oldest_seq.wrapping_add(1);
                }
            }
        }
    }

    pub fn pop_next(&mut self) -> Option<JitterPop> {
        if !self.initialized {
            return None;
        }
        if !self.started {
            if self.packets.len() < self.min_prefill_frames {
                return None;
            }
            if let Some(&first_seq) = self.packets.keys().next() {
                self.next_play_seq = first_seq;
            }
            self.started = true;
            self.consecutive_underrun = 0;
        }

        if let Some(pkt) = self.packets.remove(&self.next_play_seq) {
            self.next_play_seq = self.next_play_seq.wrapping_add(1);
            self.consecutive_underrun = 0;
            return Some(JitterPop::Packet(pkt));
        }

        if self.packets.is_empty() {
            // Buffer underrun / silence / DTX: emit at most `max_plc_frames` concealment frames,
            // then disarm `started`/`initialized` so next returning speech resyncs cleanly regardless
            // of host/controller clock drift during silence.
            if self.consecutive_underrun >= self.max_plc_frames {
                self.started = false;
                self.initialized = false;
                self.consecutive_underrun = 0;
                self.resync_count += 1;
                return None;
            }
            self.consecutive_underrun += 1;
            self.next_play_seq = self.next_play_seq.wrapping_add(1);
            self.plc_count += 1;
            return Some(JitterPop::PlcConceal);
        }

        // If buffered audio jumped ahead beyond our buffer window (e.g. after DTX silence gap),
        // fast-forward playout directly to the earliest buffered frame instead of emitting dead PLC.
        if let Some(&first_seq) = self.packets.keys().next() {
            let gap = first_seq.wrapping_sub(self.next_play_seq);
            if (gap as i32) > self.max_buffer_frames as i32 {
                if let Some(pkt) = self.packets.remove(&first_seq) {
                    self.next_play_seq = first_seq.wrapping_add(1);
                    self.consecutive_underrun = 0;
                    self.resync_count += 1;
                    return Some(JitterPop::Packet(pkt));
                }
            }
        }

        let seq_needed = self.next_play_seq;
        self.next_play_seq = self.next_play_seq.wrapping_add(1);
        if let Some(next_pkt) = self.packets.get(&seq_needed.wrapping_add(1)) {
            self.consecutive_underrun = 0;
            self.fec_count += 1;
            Some(JitterPop::FecFromNext(next_pkt.clone()))
        } else {
            self.consecutive_underrun += 1;
            self.plc_count += 1;
            Some(JitterPop::PlcConceal)
        }
    }

    pub fn buffered_frames(&self) -> usize {
        self.packets.len()
    }
}
