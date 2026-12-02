//! Zero-GC `/api/audio` binary stereo PCM decoder and `i16 LE -> f32` planar
//! converter for WebAudio playback (#462).
//!
//! Wire format from `core/src/control/ws.rs`:
//! `[u32 LE seq][u32 LE sample_rate_hz][i16 LE interleaved stereo PCM]`.

/// Header size of one `/api/audio` binary WebSocket frame (`seq` + `sample_rate_hz`).
pub const AUDIO_FRAME_HEADER_LEN: usize = 8;

/// Maximum PCM frames accepted in a single WS packet (1 second @ 96 kHz).
const MAX_AUDIO_FRAMES_PER_PACKET: usize = 96_000;

/// Click-free fade-in ramp length applied on startup, channel switch, sequence
/// discontinuity, or sample-rate change (~2.9 ms at 22,050 Hz).
pub const FADE_IN_RAMP_SAMPLES: usize = 64;

const I16_TO_F32_SCALE: f32 = 1.0 / 32_768.0;

/// Error returned when decoding a malformed `/api/audio` packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioError {
    TruncatedHeader,
    UnalignedPcmPayload,
    InvalidSampleRate,
    PacketTooLarge,
}

impl AudioError {
    #[must_use]
    pub const fn as_code(self) -> i32 {
        match self {
            Self::TruncatedHeader => -1,
            Self::UnalignedPcmPayload => -2,
            Self::InvalidSampleRate => -3,
            Self::PacketTooLarge => -4,
        }
    }
}

/// Decoded audio block summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedAudio {
    pub seq: u32,
    pub sample_rate_hz: u32,
    pub frames: usize,
    pub discontinuity: bool,
}

/// Reusable linear-memory stereo PCM decoder producing planar `f32` Left/Right
/// channel buffers for direct `AudioBuffer.copyToChannel` consumption.
#[derive(Debug)]
pub struct AudioDecoder {
    input: Vec<u8>,
    left: Vec<f32>,
    right: Vec<f32>,
    last_seq: Option<u32>,
    sample_rate_hz: u32,
    last_frames: usize,
    discontinuity: bool,
    total_frames: u64,
}

impl Default for AudioDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioDecoder {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            input: Vec::new(),
            left: Vec::new(),
            right: Vec::new(),
            last_seq: None,
            sample_rate_hz: 22_050,
            last_frames: 0,
            discontinuity: true,
            total_frames: 0,
        }
    }

    /// Ensure the reusable scratch input buffer holds at least `len` bytes and
    /// return its mutable linear-memory pointer.
    pub fn reserve_input(&mut self, len: usize) -> *mut u8 {
        if self.input.len() < len {
            self.input.resize(len, 0);
        }
        self.input.as_mut_ptr()
    }

    /// Reset continuity state (e.g. on channel switch or unmute) while keeping
    /// allocated buffer capacity for zero-GC reuse.
    pub fn reset(&mut self) {
        self.last_seq = None;
        self.last_frames = 0;
        self.discontinuity = true;
    }

    /// Process `input_len` bytes already written into the linear-memory input
    /// buffer.
    ///
    /// # Errors
    /// Returns [`AudioError`] if the frame header or PCM payload is invalid.
    pub fn process_input(&mut self, input_len: usize) -> Result<DecodedAudio, AudioError> {
        let Some(slice) = self.input.get(..input_len) else {
            return Err(AudioError::TruncatedHeader);
        };
        let hdr = slice
            .get(..AUDIO_FRAME_HEADER_LEN)
            .ok_or(AudioError::TruncatedHeader)?;
        let pcm = slice
            .get(AUDIO_FRAME_HEADER_LEN..)
            .ok_or(AudioError::TruncatedHeader)?;
        if !pcm.len().is_multiple_of(4) {
            return Err(AudioError::UnalignedPcmPayload);
        }

        let seq = u32::from_le_bytes([
            hdr.first().copied().unwrap_or(0),
            hdr.get(1).copied().unwrap_or(0),
            hdr.get(2).copied().unwrap_or(0),
            hdr.get(3).copied().unwrap_or(0),
        ]);
        let sample_rate_hz = u32::from_le_bytes([
            hdr.get(4).copied().unwrap_or(0),
            hdr.get(5).copied().unwrap_or(0),
            hdr.get(6).copied().unwrap_or(0),
            hdr.get(7).copied().unwrap_or(0),
        ]);
        if sample_rate_hz == 0 {
            return Err(AudioError::InvalidSampleRate);
        }

        let frames = pcm.len() / 4;
        if frames > MAX_AUDIO_FRAMES_PER_PACKET {
            return Err(AudioError::PacketTooLarge);
        }

        let discontinuity = match self.last_seq {
            None => true,
            Some(prev) => seq != prev.wrapping_add(1) || sample_rate_hz != self.sample_rate_hz,
        };

        self.left.resize(frames, 0.0);
        self.right.resize(frames, 0.0);

        let ramp_len = if discontinuity {
            FADE_IN_RAMP_SAMPLES.min(frames)
        } else {
            0
        };
        let inv_ramp = if ramp_len > 0 {
            1.0 / (ramp_len as f32)
        } else {
            1.0
        };

        let (pcm_frames, _) = pcm.as_chunks::<4>();
        for (idx, ((&[l0, l1, r0, r1], l_out), r_out)) in pcm_frames
            .iter()
            .zip(self.left.iter_mut())
            .zip(self.right.iter_mut())
            .enumerate()
        {
            let l_i16 = i16::from_le_bytes([l0, l1]);
            let r_i16 = i16::from_le_bytes([r0, r1]);
            let gain = if idx < ramp_len {
                ((idx + 1) as f32) * inv_ramp
            } else {
                1.0
            };
            *l_out = f32::from(l_i16) * I16_TO_F32_SCALE * gain;
            *r_out = f32::from(r_i16) * I16_TO_F32_SCALE * gain;
        }

        self.last_seq = Some(seq);
        self.sample_rate_hz = sample_rate_hz;
        self.last_frames = frames;
        self.discontinuity = discontinuity;
        self.total_frames = self.total_frames.saturating_add(frames as u64);

        Ok(DecodedAudio {
            seq,
            sample_rate_hz,
            frames,
            discontinuity,
        })
    }

    /// Convenience helper for native unit tests: copy `bytes` into the scratch
    /// buffer and decode.
    ///
    /// # Errors
    /// Returns [`AudioError`] if `bytes` is malformed.
    pub fn decode_slice(&mut self, bytes: &[u8]) -> Result<DecodedAudio, AudioError> {
        self.input.clear();
        self.input.extend_from_slice(bytes);
        self.process_input(bytes.len())
    }

    #[must_use]
    pub fn left(&self) -> &[f32] {
        self.left.get(..self.last_frames).unwrap_or(&[])
    }

    #[must_use]
    pub fn right(&self) -> &[f32] {
        self.right.get(..self.last_frames).unwrap_or(&[])
    }

    #[must_use]
    pub fn left_ptr(&self) -> *const f32 {
        self.left.as_ptr()
    }

    #[must_use]
    pub fn right_ptr(&self) -> *const f32 {
        self.right.as_ptr()
    }

    #[must_use]
    pub const fn last_frames(&self) -> usize {
        self.last_frames
    }

    #[must_use]
    pub const fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    #[must_use]
    pub fn last_seq(&self) -> u32 {
        self.last_seq.unwrap_or(0)
    }

    #[must_use]
    pub const fn discontinuity(&self) -> bool {
        self.discontinuity
    }

    #[must_use]
    pub const fn total_frames(&self) -> u64 {
        self.total_frames
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_audio(seq: u32, rate: u32, stereo_samples: &[(i16, i16)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(AUDIO_FRAME_HEADER_LEN + stereo_samples.len() * 4);
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        for &(l, r) in stereo_samples {
            out.extend_from_slice(&l.to_le_bytes());
            out.extend_from_slice(&r.to_le_bytes());
        }
        out
    }

    #[test]
    fn decodes_stereo_pcm_with_fade_in_on_first_frame_and_continuous_next_frame(
    ) -> Result<(), AudioError> {
        let mut dec = AudioDecoder::new();

        // 80 stereo frames of constant (+16384, -16384) = (+0.5, -0.5).
        let samples = vec![(16_384i16, -16_384i16); 80];
        let pkt1 = pack_audio(10, 22_050, &samples);
        let res1 = dec.decode_slice(&pkt1)?;
        assert_eq!(res1.seq, 10);
        assert_eq!(res1.sample_rate_hz, 22_050);
        assert_eq!(res1.frames, 80);
        assert!(res1.discontinuity);

        let left1 = dec.left();
        let right1 = dec.right();
        assert_eq!(left1.len(), 80);
        assert_eq!(right1.len(), 80);
        // Sample 0 is ramped down to 1/64 of +0.5; sample 64 is full +0.5.
        let first_l = left1.first().copied().unwrap_or(0.0);
        let first_r = right1.first().copied().unwrap_or(0.0);
        let steady_l = left1.get(64).copied().unwrap_or(0.0);
        let steady_r = right1.get(64).copied().unwrap_or(0.0);
        assert!((first_l - (0.5 / 64.0)).abs() < 1e-5);
        assert!((first_r - (-0.5 / 64.0)).abs() < 1e-5);
        assert!((steady_l - 0.5).abs() < 1e-6);
        assert!((steady_r - (-0.5)).abs() < 1e-6);

        // Consecutive seq=11: no discontinuity, sample 0 is full amplitude immediately.
        let pkt2 = pack_audio(11, 22_050, &[(32_767, i16::MIN); 4]);
        let res2 = dec.decode_slice(&pkt2)?;
        assert!(!res2.discontinuity);
        assert_eq!(res2.frames, 4);
        let l2 = dec.left().first().copied().unwrap_or(0.0);
        let r2 = dec.right().first().copied().unwrap_or(0.0);
        assert!((l2 - (32_767.0 / 32_768.0)).abs() < 1e-6);
        assert!((r2 - (-1.0)).abs() < 1e-6);

        // Channel switch resets seq back to 1 -> triggers discontinuity + fade-in!
        let pkt3 = pack_audio(1, 22_050, &[(16_384, 16_384); 10]);
        let res3 = dec.decode_slice(&pkt3)?;
        assert!(res3.discontinuity);
        let l3_first = dec.left().first().copied().unwrap_or(0.0);
        let l3_last = dec.left().get(9).copied().unwrap_or(0.0);
        assert!((l3_first - 0.05).abs() < 1e-5);
        assert!((l3_last - 0.5).abs() < 1e-5);
        Ok(())
    }

    #[test]
    fn rejects_malformed_audio_packets_cleanly() {
        let mut dec = AudioDecoder::new();
        assert_eq!(
            dec.decode_slice(&[0u8; 7]),
            Err(AudioError::TruncatedHeader)
        );
        // 2 stray PCM bytes (not a multiple of 4)
        assert_eq!(
            dec.decode_slice(&[1, 0, 0, 0, 0x22, 0x56, 0, 0, 1, 2]),
            Err(AudioError::UnalignedPcmPayload)
        );
        // Zero sample rate
        assert_eq!(
            dec.decode_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(AudioError::InvalidSampleRate)
        );
    }
}
