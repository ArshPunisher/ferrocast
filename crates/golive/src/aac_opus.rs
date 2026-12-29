//! AAC-to-Opus transcoder for WebRTC senders (`whip` and `ProducerWatch`). Decodes raw AAC
//! access units via Symphonia, linearly resamples mono/stereo PCM at 8–96 kHz to 48 kHz stereo,
//! and encodes fixed 20 ms Opus frames.

use symphonia_core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::packet::Packet;
use symphonia_core::units::{Duration as Dur, Timestamp};

/// Opus frames: 20 ms at 48 kHz.
pub const OPUS_FRAME: usize = 960;

/// The stream's AAC decoded and made Opus, 20 ms at a time, timed in 48 kHz samples.
pub struct Sound {
    aac: symphonia_codec_aac::AacDecoder,
    opus: opus::Encoder,
    /// Decoded, interleaved stereo waiting for a whole Opus frame.
    pcm: Vec<f32>,
    /// Samples sent (the RTP clock), from the first frame's time.
    samples: u64,
    channels: usize,
    /// The stream's sound rate (made 48 kHz on the way) and where the resampling is between
    /// the last two input frames.
    rate: u32,
    pos: f64,
    last: [f32; 2],
}

impl std::fmt::Debug for Sound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sound")
            .field("samples", &self.samples)
            .field("channels", &self.channels)
            .field("rate", &self.rate)
            .field("buffered_samples", &self.pcm.len())
            .finish()
    }
}

impl Sound {
    /// From AAC's AudioSpecificConfig (any rate: made 48 kHz).
    pub fn new(asc: &[u8], kbps: u32) -> Result<Self, String> {
        let mut p = AudioCodecParameters::new();
        p.for_codec(CODEC_ID_AAC).with_extra_data(asc.to_vec().into_boxed_slice());
        let aac = symphonia_codec_aac::AacDecoder::try_new(&p, &AudioDecoderOptions::default())
            .map_err(|e| format!("WebRTC's sound couldn't be made: {e}."))?;
        let rate = aac.codec_params().sample_rate.unwrap_or(0);
        if !(8_000..=96_000).contains(&rate) {
            return Err(format!("WebRTC's sound couldn't be made: the stream's sound is {rate} Hz."));
        }
        let channels = aac.codec_params().channels.as_ref().map_or(2, |c| c.count()).clamp(1, 2);
        let mut opus = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio)
            .map_err(|e| format!("WebRTC's sound couldn't be made: {e}."))?;
        let _ = opus.set_bitrate(opus::Bitrate::Bits((kbps.clamp(32, 256) * 1000) as i32));
        Ok(Self {
            aac,
            opus,
            pcm: Vec::with_capacity(OPUS_FRAME * 4),
            samples: 0,
            channels,
            rate,
            pos: 0.0,
            last: [0.0; 2],
        })
    }

    /// One AAC frame in → the Opus packets now whole, each with its RTP time.
    pub fn push(&mut self, frame: &[u8]) -> Vec<(u64, Vec<u8>)> {
        let packet = Packet::new(0, Timestamp::new(0), Dur::new(1024), frame.to_vec());
        let mut decoded: Vec<f32> = Vec::new();
        match self.aac.decode(&packet) {
            Ok(buf) => buf.copy_to_vec_interleaved(&mut decoded),
            // A frame that won't decode: left out (as a lost packet would be).
            Err(_) => return Vec::new(),
        }
        let stereo: Vec<f32> =
            if self.channels == 1 { decoded.iter().flat_map(|v| [*v, *v]).collect() } else { decoded };
        if self.rate == 48_000 {
            self.pcm.extend_from_slice(&stereo);
        } else {
            self.resample(&stereo);
        }
        let mut out = Vec::new();
        while self.pcm.len() >= OPUS_FRAME * 2 {
            let chunk: Vec<f32> = self.pcm.drain(..OPUS_FRAME * 2).collect();
            if let Ok(p) = self.opus.encode_vec_float(&chunk, 4000) {
                out.push((self.samples, p));
            }
            self.samples += OPUS_FRAME as u64;
        }
        out
    }

    /// Stereo at the stream's rate onto the 48 kHz queue, by straight lines between samples
    /// (carried across frames, so there's no seam).
    fn resample(&mut self, stereo: &[f32]) {
        let step = f64::from(self.rate) / 48_000.0;
        let frames = stereo.len() / 2;
        // Frame -1 is the last one of the frame before.
        let at = |i: isize, c: usize| if i < 0 { self.last[c] } else { stereo[i as usize * 2 + c] };
        while self.pos < frames as f64 - 1.0 {
            let i = self.pos.floor() as isize;
            let t = (self.pos - i as f64) as f32;
            for c in 0..2 {
                let (a, b) = (at(i, c), at(i + 1, c));
                self.pcm.push(a + (b - a) * t);
            }
            self.pos += step;
        }
        self.pos -= frames as f64;
        if frames > 0 {
            self.last = [stereo[(frames - 1) * 2], stereo[(frames - 1) * 2 + 1]];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_asc_and_converts_real_aac_frames() {
        assert!(Sound::new(&[], 128).is_err());
        let Some(tags) = crate::ts::tests::sample_tags_with(0) else {
            return;
        };
        let asc = tags
            .iter()
            .find(|(k, _, b)| *k == 8 && b.get(1) == Some(&0))
            .map(|(_, _, b)| b.get(2..).unwrap_or_default())
            .unwrap_or_else(|| panic!("expected AAC sequence header"));
        let mut sound = Sound::new(asc, 128).unwrap_or_else(|e| panic!("{e}"));
        let mut opus_packets = Vec::new();
        for (kind, _, body) in &tags {
            if *kind == 8 && body.get(1) == Some(&1) {
                opus_packets.extend(sound.push(body.get(2..).unwrap_or_default()));
            }
        }
        assert!(!opus_packets.is_empty(), "expected decoded AAC -> Opus 20 ms packets");
        for w in opus_packets.windows(2) {
            assert_eq!(w[1].0 - w[0].0, OPUS_FRAME as u64, "Opus timestamps must advance by 960 samples");
        }
    }
}
