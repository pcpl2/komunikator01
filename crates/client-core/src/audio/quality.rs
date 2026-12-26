//! How well the network carries the voice: the share of lost frames of a voice I hear, and
//! the ping and upload loss of my own connection.

use std::collections::VecDeque;
use std::time::Duration;

/// Frames per block and blocks kept: 10 s of someone's speech.
const BLOCK_FRAMES: u32 = 50;
const BLOCKS: usize = 10;
/// Less speech than this (2 s) says nothing about the loss.
const MIN_FRAMES: u32 = 100;

/// Loss in one voice over its last 10 s of speech. Never allocates.
#[derive(Default)]
pub struct LossMeter {
    /// (frames, lost of them) per finished block, and the one being filled.
    blocks: [(u32, u32); BLOCKS],
    next: usize,
    current: (u32, u32),
}

impl LossMeter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, played: u32, lost: u32) {
        self.current.0 += played + lost;
        self.current.1 += lost;
        if self.current.0 >= BLOCK_FRAMES {
            self.blocks[self.next] = std::mem::take(&mut self.current);
            self.next = (self.next + 1) % BLOCKS;
        }
    }

    /// Lost frames in percent; 0 until enough was heard.
    pub fn percent(&self) -> u8 {
        let (frames, lost) = self.blocks.iter().fold(self.current, |a, b| (a.0 + b.0, a.1 + b.1));
        if frames < MIN_FRAMES {
            return 0;
        }
        percent(lost.into(), frames.into())
    }
}

/// `part` of `whole` (not 0), rounded, at most 100.
fn percent(part: u64, whole: u64) -> u8 {
    ((part * 100 + whole / 2) / whole).min(100) as u8
}

/// My connection to the server, for the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkQuality {
    pub ping_ms: u32,
    /// Of the voice I sent lately; `None` when I hardly spoke.
    pub upload_loss: Option<u8>,
}

/// Samples kept by `LinkMeter`: taken every `LINK_SAMPLE_EVERY` they span 10 s.
const LINK_SAMPLES: usize = 6;
pub const LINK_SAMPLE_EVERY: Duration = Duration::from_secs(2);

/// Turns the connection's running totals into recent loss.
#[derive(Default)]
pub struct LinkMeter {
    /// (voice packets sent, packets lost) since the connection began, oldest first.
    samples: VecDeque<(u64, u64)>,
}

impl LinkMeter {
    /// `sent` voice packets and `lost` packets are the connection's totals so far.
    pub fn sample(&mut self, rtt: Duration, sent: u64, lost: u64) -> LinkQuality {
        if self.samples.len() == LINK_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((sent, lost));
        let (sent_before, lost_before) = self.samples[0];
        // A changed network path starts the lost count again, hence saturating.
        let (sent, lost) = (sent.saturating_sub(sent_before), lost.saturating_sub(lost_before));
        LinkQuality {
            ping_ms: u32::try_from(rtt.as_millis()).unwrap_or(u32::MAX),
            upload_loss: (sent >= MIN_FRAMES.into()).then(|| percent(lost, sent)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_is_the_share_of_missing_frames() {
        let mut m = LossMeter::new();
        for _ in 0..50 {
            m.add(9, 1);
        }
        assert_eq!(m.percent(), 10);
    }

    #[test]
    fn loss_needs_two_seconds_of_speech() {
        let mut m = LossMeter::new();
        m.add(45, 45);
        assert_eq!(m.percent(), 0);
        m.add(5, 5);
        assert_eq!(m.percent(), 50);
    }

    #[test]
    fn old_loss_is_forgotten() {
        let mut m = LossMeter::new();
        for _ in 0..100 {
            m.add(1, 1);
        }
        assert_eq!(m.percent(), 50);
        for _ in 0..600 {
            m.add(1, 0);
        }
        assert_eq!(m.percent(), 0);
    }

    #[test]
    fn upload_loss_covers_the_last_ten_seconds() {
        let mut m = LinkMeter::default();
        let ms = Duration::from_millis;
        assert_eq!(m.sample(ms(35), 1000, 400), LinkQuality { ping_ms: 35, upload_loss: None });
        // 100 packets every 2 s, 5 of them lost.
        assert_eq!(m.sample(ms(36), 1100, 405), LinkQuality { ping_ms: 36, upload_loss: Some(5) });
        for i in 2..=6 {
            m.sample(ms(36), 1000 + 100 * i, 405);
        }
        // The loss is now more than 10 s old.
        assert_eq!(m.sample(ms(36), 1700, 405).upload_loss, Some(0));
        // Silent since: nothing sent, nothing known.
        for _ in 0..6 {
            m.sample(ms(36), 1700, 406);
        }
        assert_eq!(m.sample(ms(36), 1701, 407).upload_loss, None);
    }

    #[test]
    fn a_new_network_path_restarting_the_totals_is_no_loss() {
        let mut m = LinkMeter::default();
        m.sample(Duration::ZERO, 1000, 50);
        assert_eq!(m.sample(Duration::ZERO, 1200, 0).upload_loss, Some(0));
    }
}
