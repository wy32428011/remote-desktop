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

/// Bounded 40–80ms audio jitter buffer supporting out-of-order reassembly, in-band FEC, and PLC.
pub struct AudioJitterBuffer {
    packets: BTreeMap<u32, Bytes>,
    initialized: bool,
    started: bool,
    next_play_seq: u32,
    min_prefill_frames: usize,
    max_buffer_frames: usize,
    pub total_pushed: u64,
    pub late_drops: u64,
    pub overflow_drops: u64,
    pub plc_count: u64,
    pub fec_count: u64,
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
            total_pushed: 0,
            late_drops: 0,
            overflow_drops: 0,
            plc_count: 0,
            fec_count: 0,
        }
    }

    pub fn reset(&mut self) {
        self.packets.clear();
        self.initialized = false;
        self.started = false;
        self.next_play_seq = 0;
    }

    pub fn push(&mut self, seq: u32, payload: Bytes) {
        self.total_pushed += 1;
        if !self.initialized {
            self.initialized = true;
            self.next_play_seq = seq;
        }
        if self.started && seq < self.next_play_seq {
            self.late_drops += 1;
            return;
        }
        if seq < self.next_play_seq {
            self.next_play_seq = seq;
        }

        self.packets.insert(seq, payload);
        while self.packets.len() > self.max_buffer_frames {
            if let Some((oldest_seq, _)) = self.packets.pop_first() {
                self.overflow_drops += 1;
                if oldest_seq >= self.next_play_seq {
                    self.next_play_seq = oldest_seq + 1;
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
        }

        if let Some(pkt) = self.packets.remove(&self.next_play_seq) {
            self.next_play_seq += 1;
            return Some(JitterPop::Packet(pkt));
        }

        if self.packets.is_empty() {
            // Buffer underrun: emit up to a couple PLC frames, or return None if prolonged silence
            self.next_play_seq += 1;
            self.plc_count += 1;
            return Some(JitterPop::PlcConceal);
        }

        let seq_needed = self.next_play_seq;
        self.next_play_seq += 1;
        if let Some(next_pkt) = self.packets.get(&(seq_needed + 1)) {
            self.fec_count += 1;
            Some(JitterPop::FecFromNext(next_pkt.clone()))
        } else {
            self.plc_count += 1;
            Some(JitterPop::PlcConceal)
        }
    }

    pub fn buffered_frames(&self) -> usize {
        self.packets.len()
    }
}
