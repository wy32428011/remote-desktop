//! Bounded multi-priority transmission queues matching spec section 5.7:
//! - Control commands: 128
//! - Keyboard & mouse buttons: 256 (ordered, never silently drop release events)
//! - Mouse absolute position: 1 latest slot (coalesce stale positions)
//! - Video outgoing queue: 2-3 frames
//! - Audio queue: ~40-80 ms
//! - File transfer budget: 4 MiB / adaptive rate control

use parking_lot::Mutex;
use rd_core::{RdError, Result};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundClass {
    Control,
    KeyboardButton,
    PointerAbsolute,
    Video,
    Audio,
    File,
}

pub struct BoundedScheduler<T> {
    control_cap: usize,
    key_cap: usize,
    video_cap: usize,
    audio_cap: usize,
    control: Mutex<VecDeque<T>>,
    key_btn: Mutex<VecDeque<T>>,
    pointer_latest: Mutex<Option<T>>,
    video: Mutex<VecDeque<(Instant, T)>>,
    audio: Mutex<VecDeque<(Instant, T)>>,
}

impl<T> Default for BoundedScheduler<T> {
    fn default() -> Self {
        Self::new(128, 256, 3, 4)
    }
}

impl<T> BoundedScheduler<T> {
    pub fn new(control_cap: usize, key_cap: usize, video_cap: usize, audio_cap: usize) -> Self {
        Self {
            control_cap: control_cap.max(16),
            key_cap: key_cap.max(32),
            video_cap: video_cap.clamp(2, 5),
            audio_cap: audio_cap.max(2),
            control: Mutex::new(VecDeque::with_capacity(control_cap.max(16))),
            key_btn: Mutex::new(VecDeque::with_capacity(key_cap.max(32))),
            pointer_latest: Mutex::new(None),
            video: Mutex::new(VecDeque::with_capacity(video_cap.clamp(2, 5))),
            audio: Mutex::new(VecDeque::with_capacity(audio_cap.max(2))),
        }
    }

    pub fn push_control(&self, item: T) -> Result<()> {
        let mut q = self.control.lock();
        if q.len() >= self.control_cap {
            return Err(RdError::Network("控制命令发送队列满载，触发背压保护".into()));
        }
        q.push_back(item);
        Ok(())
    }

    /// Reliable keyboard/button queue: never silently drops release events.
    pub fn push_key_button(&self, item: T) -> Result<()> {
        let mut q = self.key_btn.lock();
        if q.len() >= self.key_cap {
            return Err(RdError::Input("可靠输入队列已满，停止接受新输入并触发清理".into()));
        }
        q.push_back(item);
        Ok(())
    }

    /// Coalesces stale absolute pointer updates into a single latest slot.
    pub fn set_latest_pointer(&self, item: T) {
        *self.pointer_latest.lock() = Some(item);
    }

    /// Bounded video queue; returns number of dropped older items when overflowing.
    pub fn push_video(&self, item: T, is_keyframe: bool) -> usize {
        let mut q = self.video.lock();
        let mut dropped = 0usize;
        if is_keyframe {
            dropped += q.len();
            q.clear();
        } else if q.len() >= self.video_cap && q.pop_front().is_some() {
            dropped += 1;
        }
        q.push_back((Instant::now(), item));
        dropped
    }

    pub fn push_audio(&self, item: T) -> usize {
        let mut q = self.audio.lock();
        let mut dropped = 0usize;
        while q.len() >= self.audio_cap {
            q.pop_front();
            dropped += 1;
        }
        q.push_back((Instant::now(), item));
        dropped
    }

    pub fn flush_stale_media(&self, max_video_age: Duration, max_audio_age: Duration) -> (usize, usize) {
        let now = Instant::now();
        let mut v_dropped = 0usize;
        {
            let mut q = self.video.lock();
            while let Some((ts, _)) = q.front() {
                if now.duration_since(*ts) > max_video_age {
                    q.pop_front();
                    v_dropped += 1;
                } else {
                    break;
                }
            }
        }
        let mut a_dropped = 0usize;
        {
            let mut q = self.audio.lock();
            while let Some((ts, _)) = q.front() {
                if now.duration_since(*ts) > max_audio_age {
                    q.pop_front();
                    a_dropped += 1;
                } else {
                    break;
                }
            }
        }
        (v_dropped, a_dropped)
    }

    pub fn pop_next(&self) -> Option<(OutboundClass, T)> {
        if let Some(c) = self.control.lock().pop_front() {
            return Some((OutboundClass::Control, c));
        }
        if let Some(k) = self.key_btn.lock().pop_front() {
            return Some((OutboundClass::KeyboardButton, k));
        }
        if let Some(p) = self.pointer_latest.lock().take() {
            return Some((OutboundClass::PointerAbsolute, p));
        }
        if let Some((_, a)) = self.audio.lock().pop_front() {
            return Some((OutboundClass::Audio, a));
        }
        if let Some((_, v)) = self.video.lock().pop_front() {
            return Some((OutboundClass::Video, v));
        }
        None
    }

    pub fn clear_all(&self) {
        self.control.lock().clear();
        self.key_btn.lock().clear();
        *self.pointer_latest.lock() = None;
        self.video.lock().clear();
        self.audio.lock().clear();
    }
}
