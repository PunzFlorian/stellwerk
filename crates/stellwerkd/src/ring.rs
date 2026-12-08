//! Serial output buffer: the last 64 KiB a board sent, addressed by absolute offsets.

use std::collections::VecDeque;

use tokio::sync::watch;

pub const CAPACITY: usize = 64 * 1024;

pub struct Ring {
    buf: VecDeque<u8>,
    /// Absolute offset of `buf[0]`. Offsets never go back, also across a clear.
    start: u64,
    /// Whether the bytes in `buf` were written under a live private lease.
    pub private: bool,
    /// Counts clears, so a writer can tell that a lease changed during its read.
    pub epoch: u64,
    /// Publishes the end offset, and changes on every append and clear.
    pub end_tx: watch::Sender<u64>,
}

impl Default for Ring {
    fn default() -> Self {
        Self {
            buf: VecDeque::new(),
            start: 0,
            private: false,
            epoch: 0,
            end_tx: watch::Sender::new(0),
        }
    }
}

impl Ring {
    pub fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend(data);
        let excess = self.buf.len().saturating_sub(CAPACITY);
        self.buf.drain(..excess);
        self.start += excess as u64;
        self.end_tx.send_replace(self.end());
    }

    pub fn clear(&mut self) {
        self.start = self.end();
        self.buf.clear();
        self.epoch += 1;
        self.end_tx.send_modify(|_| {});
    }

    /// Bytes from `since` to the end, with the offset of the first byte. `since` is
    /// clamped into the buffered range.
    pub fn read(&self, since: u64) -> (u64, Vec<u8>) {
        let from = since.clamp(self.start, self.end());
        let skip = (from - self.start) as usize;
        (from, self.buf.range(skip..).copied().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_survive_overflow_and_clear() {
        let mut r = Ring::default();
        r.push(&[1; CAPACITY]);
        r.push(&[2; 10]);
        assert_eq!(r.end(), CAPACITY as u64 + 10);
        let (start, data) = r.read(0);
        assert_eq!(start, 10);
        assert_eq!(data.len(), CAPACITY);
        assert_eq!(r.read(r.end() - 2), (r.end() - 2, vec![2, 2]));
        assert_eq!(r.read(u64::MAX), (r.end(), vec![]));
        r.clear();
        assert_eq!(r.read(0), (CAPACITY as u64 + 10, vec![]));
        r.push(b"x");
        assert_eq!(r.read(0), (CAPACITY as u64 + 10, b"x".to_vec()));
    }
}
