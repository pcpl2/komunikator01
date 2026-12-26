//! Who is speaking right now, for the UI: written by the audio threads, polled by the
//! UI thread. Fixed atomic slots, so the audio threads never lock or allocate.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU8, Ordering};

use protocol::MemberId;

const SLOTS: usize = 32;
/// A voice counts as speaking for this many frames (300 ms) after it was last heard.
const SPEAKING_FRAMES: u32 = 15;
/// Percent of lost frames that Opus can no longer hide well.
const NOTICEABLE_LOSS: u8 = 5;
/// The loss stays shown for this many frames (10 s) after the voice was last heard.
pub const LOSS_SHOWN_FRAMES: u32 = 500;

/// How the stream to a microphone or speakers is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DeviceState {
    /// Open, or not tried yet.
    Ok,
    /// The chosen device cannot be opened; the default one is used in its place.
    Fallback,
    /// Nothing could be opened.
    Missing,
}

impl DeviceState {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => DeviceState::Fallback,
            2 => DeviceState::Missing,
            _ => DeviceState::Ok,
        }
    }
}

/// Speaking state of everyone else (written by render) and of the local microphone
/// (written by capture). Id 0 is never a member and marks a free slot.
pub struct Activity {
    ids: [AtomicU16; SLOTS],
    last_frame: [AtomicU32; SLOTS],
    /// Lost frames of this voice, in percent.
    loss: [AtomicU8; SLOTS],
    frame: AtomicU32,
    me_speaking: AtomicBool,
    mic_level_bits: AtomicU32,
    mic: AtomicU8,
    speakers: AtomicU8,
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

impl Activity {
    pub fn new() -> Activity {
        Activity {
            ids: std::array::from_fn(|_| AtomicU16::new(0)),
            last_frame: std::array::from_fn(|_| AtomicU32::new(0)),
            loss: std::array::from_fn(|_| AtomicU8::new(0)),
            frame: AtomicU32::new(0),
            me_speaking: AtomicBool::new(false),
            mic_level_bits: AtomicU32::new((-100.0f32).to_bits()),
            mic: AtomicU8::new(DeviceState::Ok as u8),
            speakers: AtomicU8::new(DeviceState::Ok as u8),
        }
    }

    /// Render thread: `id` produced audio in this frame. A full table drops its stalest entry.
    pub fn heard(&self, id: MemberId) {
        let now = self.frame.load(Ordering::Relaxed);
        let mut free = None;
        let mut stalest = (0, 0u32);
        for i in 0..SLOTS {
            let slot_id = self.ids[i].load(Ordering::Relaxed);
            if slot_id == id {
                self.last_frame[i].store(now, Ordering::Relaxed);
                return;
            }
            if slot_id == 0 {
                free.get_or_insert(i);
            } else {
                let age = now.wrapping_sub(self.last_frame[i].load(Ordering::Relaxed));
                if age >= stalest.1 {
                    stalest = (i, age);
                }
            }
        }
        let i = free.unwrap_or(stalest.0);
        // Frame and loss first, so a reader that sees the id also sees what belongs to it.
        self.loss[i].store(0, Ordering::Relaxed);
        self.last_frame[i].store(now, Ordering::Relaxed);
        self.ids[i].store(id, Ordering::Release);
    }

    /// Render thread: how much of `id`'s voice is being lost, in percent; after `heard`.
    pub fn set_loss(&self, id: MemberId, percent: u8) {
        if let Some(i) = self.ids.iter().position(|s| s.load(Ordering::Relaxed) == id) {
            self.loss[i].store(percent, Ordering::Relaxed);
        }
    }

    /// Fills `out` with the voices heard within the last 10 s that lose enough to notice.
    pub fn stuttering(&self, out: &mut Vec<(MemberId, u8)>) {
        out.clear();
        let now = self.frame.load(Ordering::Relaxed);
        for i in 0..SLOTS {
            let id = self.ids[i].load(Ordering::Acquire);
            let loss = self.loss[i].load(Ordering::Relaxed);
            let age = now.wrapping_sub(self.last_frame[i].load(Ordering::Relaxed));
            if id != 0 && loss >= NOTICEABLE_LOSS && age < LOSS_SHOWN_FRAMES {
                out.push((id, loss));
            }
        }
    }

    /// Render thread: one 20 ms frame has passed.
    pub fn tick(&self) {
        self.frame.fetch_add(1, Ordering::Relaxed);
    }

    /// Capture thread: whether the local microphone is transmitting, and its level.
    pub fn set_me(&self, speaking: bool, level_dbfs: f32) {
        self.me_speaking.store(speaking, Ordering::Relaxed);
        self.mic_level_bits.store(level_dbfs.to_bits(), Ordering::Relaxed);
    }

    /// Fills `out` with the ids heard within the last 300 ms.
    pub fn speaking(&self, out: &mut Vec<MemberId>) {
        out.clear();
        let now = self.frame.load(Ordering::Relaxed);
        for i in 0..SLOTS {
            let id = self.ids[i].load(Ordering::Acquire);
            if id != 0 && now.wrapping_sub(self.last_frame[i].load(Ordering::Relaxed)) < SPEAKING_FRAMES {
                out.push(id);
            }
        }
    }

    pub fn me_speaking(&self) -> bool {
        self.me_speaking.load(Ordering::Relaxed)
    }

    /// Capture thread: the outcome of opening the microphone.
    pub fn set_mic(&self, s: DeviceState) {
        self.mic.store(s as u8, Ordering::Relaxed);
    }

    /// Render thread: the outcome of opening the speakers.
    pub fn set_speakers(&self, s: DeviceState) {
        self.speakers.store(s as u8, Ordering::Relaxed);
    }

    pub fn mic(&self) -> DeviceState {
        DeviceState::from_u8(self.mic.load(Ordering::Relaxed))
    }

    pub fn speakers(&self) -> DeviceState {
        DeviceState::from_u8(self.speakers.load(Ordering::Relaxed))
    }

    pub fn mic_level_dbfs(&self) -> f32 {
        f32::from_bits(self.mic_level_bits.load(Ordering::Relaxed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speaking(a: &Activity) -> Vec<MemberId> {
        let mut v = Vec::new();
        a.speaking(&mut v);
        v.sort();
        v
    }

    #[test]
    fn activity_reports_recent_speakers() {
        let a = Activity::new();
        a.tick();
        a.heard(7);
        for _ in 0..10 {
            a.tick();
        }
        assert_eq!(speaking(&a), [7]);
        for _ in 0..10 {
            a.tick();
        }
        assert!(speaking(&a).is_empty());
    }

    #[test]
    fn activity_full_table_overwrites_stalest() {
        let a = Activity::new();
        a.heard(1);
        a.tick();
        for id in 2..=SLOTS as MemberId {
            a.heard(id);
        }
        // Id 1 was heard longest ago; a newcomer takes its slot.
        a.heard(100);
        let heard = speaking(&a);
        assert!(heard.contains(&100));
        assert!(!heard.contains(&1));
        assert_eq!(heard.len(), SLOTS);
    }

    #[test]
    fn stuttering_lists_recent_voices_with_noticeable_loss() {
        let a = Activity::new();
        let stuttering = || {
            let mut v = Vec::new();
            a.stuttering(&mut v);
            v.sort();
            v
        };
        for (id, loss) in [(1, 12), (2, 4), (3, 5)] {
            a.heard(id);
            a.set_loss(id, loss);
        }
        assert_eq!(stuttering(), [(1, 12), (3, 5)]);
        a.set_loss(1, 0);
        assert_eq!(stuttering(), [(3, 5)]);
        // Shown on through a pause, but not for ever.
        for _ in 0..499 {
            a.tick();
        }
        assert_eq!(stuttering(), [(3, 5)]);
        a.tick();
        assert!(stuttering().is_empty());
    }

    #[test]
    fn a_reused_slot_does_not_inherit_the_loss() {
        let a = Activity::new();
        a.heard(1);
        a.set_loss(1, 50);
        a.tick();
        for id in 2..=SLOTS as MemberId + 1 {
            a.heard(id);
        }
        let mut v = Vec::new();
        a.stuttering(&mut v);
        assert!(v.is_empty(), "{v:?}");
    }

    #[test]
    fn device_states_are_kept_apart() {
        let a = Activity::new();
        assert_eq!((a.mic(), a.speakers()), (DeviceState::Ok, DeviceState::Ok));
        a.set_mic(DeviceState::Fallback);
        a.set_speakers(DeviceState::Missing);
        assert_eq!((a.mic(), a.speakers()), (DeviceState::Fallback, DeviceState::Missing));
        a.set_mic(DeviceState::Ok);
        assert_eq!((a.mic(), a.speakers()), (DeviceState::Ok, DeviceState::Missing));
    }

    #[test]
    fn mic_level_roundtrip() {
        let a = Activity::new();
        assert!(!a.me_speaking());
        a.set_me(true, -23.5);
        assert!(a.me_speaking());
        assert_eq!(a.mic_level_dbfs(), -23.5);
    }
}
