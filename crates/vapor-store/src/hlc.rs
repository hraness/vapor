//! Monotonic Hybrid Logical Clock (`<ms:13><counter:4>-<device:16hex>`).

use sha2::{Digest, Sha256};
use vapor_proto::HlcStamp;

/// Normalizes any host/device string into a deterministic 16-hex-character device identifier.
#[must_use]
pub fn normalize_device_hex16(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() == 16 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return trimmed.to_ascii_lowercase();
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Hybrid Logical Clock producing strictly monotonic 34-byte lexicographic [`HlcStamp`]s.
#[derive(Debug, Clone)]
pub struct HlcClock {
    device_hex16: String,
    last_ms: u64,
    counter: u16,
}

impl HlcClock {
    #[must_use]
    pub fn new(device_id: &str) -> Self {
        Self {
            device_hex16: normalize_device_hex16(device_id),
            last_ms: 0,
            counter: 0,
        }
    }

    #[must_use]
    pub fn device_hex16(&self) -> &str {
        &self.device_hex16
    }

    /// Generates the next local HLC stamp at `now_ms`.
    pub fn tick(&mut self, now_ms: u64) -> HlcStamp {
        if now_ms > self.last_ms {
            self.last_ms = now_ms;
            self.counter = 0;
        } else if self.counter < 9_999 {
            self.counter += 1;
        } else {
            self.last_ms = self.last_ms.saturating_add(1);
            self.counter = 0;
        }
        HlcStamp::format(self.last_ms, self.counter, &self.device_hex16)
    }

    /// Merges a received remote [`HlcStamp`] and advances the local clock past both local and remote.
    pub fn observe(&mut self, remote: &HlcStamp, now_ms: u64) -> HlcStamp {
        if let Some((remote_ms, remote_counter, _)) = remote.parse_parts() {
            let max_ms = now_ms.max(self.last_ms).max(remote_ms);
            if max_ms == self.last_ms && max_ms == remote_ms {
                let next = self.counter.max(remote_counter);
                if next < 9_999 {
                    self.counter = next + 1;
                } else {
                    self.last_ms = max_ms.saturating_add(1);
                    self.counter = 0;
                }
            } else if max_ms == self.last_ms {
                if self.counter < 9_999 {
                    self.counter += 1;
                } else {
                    self.last_ms = max_ms.saturating_add(1);
                    self.counter = 0;
                }
            } else if max_ms == remote_ms {
                self.last_ms = remote_ms;
                if remote_counter < 9_999 {
                    self.counter = remote_counter + 1;
                } else {
                    self.last_ms = remote_ms.saturating_add(1);
                    self.counter = 0;
                }
            } else {
                self.last_ms = max_ms;
                self.counter = 0;
            }
            HlcStamp::format(self.last_ms, self.counter, &self.device_hex16)
        } else {
            self.tick(now_ms)
        }
    }
}
