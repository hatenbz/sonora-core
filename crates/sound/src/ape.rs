//! Frame-by-frame Monkey's Audio playback over a seekable input.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use ape_decoder::ApeDecoder;
use rodio::source::SeekError;

use crate::decode::Media;

/// A decoder that keeps at most one frame of PCM and seeks by the file's frame table.
pub(super) struct Ape {
    decoder: ApeDecoder<Media>,
    pcm: Vec<u8>,
    offset: usize,
    next_frame: u32,
}

impl Ape {
    pub(super) fn new(media: Media) -> Result<Self> {
        let decoder = ApeDecoder::new(media).context("cannot read monkey's audio header")?;
        let info = decoder.info();
        ensure!(
            info.channels != 0 && info.sample_rate != 0 && info.blocks_per_frame != 0,
            "invalid monkey's audio stream"
        );
        // Frame decoding returns little-endian integer PCM before source-format post-processing.
        ensure!(
            !info.is_floating_point && matches!(info.bits_per_sample, 8 | 16 | 24 | 32),
            "unsupported monkey's audio sample format"
        );
        let mut source = Self {
            decoder,
            pcm: Vec::new(),
            offset: 0,
            next_frame: 0,
        };
        source
            .read_frame()
            .context("cannot decode first monkey's audio frame")?;
        Ok(source)
    }

    pub(super) fn channels(&self) -> u16 {
        self.decoder.info().channels
    }

    pub(super) fn sample_rate(&self) -> u32 {
        self.decoder.info().sample_rate
    }

    pub(super) fn duration(&self) -> Duration {
        Duration::from_secs_f64(
            self.decoder.info().total_samples as f64 / f64::from(self.sample_rate()),
        )
    }

    fn read_frame(&mut self) -> Result<()> {
        self.pcm = self.decoder.decode_frame(self.next_frame)?;
        self.offset = 0;
        self.next_frame += 1;
        Ok(())
    }

    pub(super) fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        let info = self.decoder.info();
        let sample = position.as_nanos() * u128::from(info.sample_rate) / 1_000_000_000;
        if sample >= u128::from(info.total_samples) {
            self.pcm.clear();
            self.offset = 0;
            self.next_frame = info.total_frames;
            return Ok(());
        }
        let block_align = usize::from(info.block_align);
        let locate = |source: &mut Self| -> Result<()> {
            let at = source.decoder.seek(sample as u64)?;
            let pcm = source.decoder.decode_frame(at.frame_index)?;
            source.pcm = pcm;
            source.offset = at.skip_samples as usize * block_align;
            source.next_frame = at.frame_index + 1;
            Ok(())
        };
        locate(self).map_err(|error| SeekError::Other(Arc::new(io::Error::other(error))))
    }
}

impl Iterator for Ape {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset >= self.pcm.len() {
            if self.next_frame >= self.decoder.total_frames() {
                return None;
            }
            if let Err(error) = self.read_frame() {
                log::warn!("ape: cannot decode frame: {error:#}");
                self.next_frame = self.decoder.total_frames();
                return None;
            }
        }
        let width = usize::from(self.decoder.info().bytes_per_sample);
        let bytes = self.pcm.get(self.offset..self.offset + width)?;
        self.offset += width;
        let sample = match *bytes {
            [a] => (f32::from(a) - 128.) / 128.,
            [a, b] => f32::from(i16::from_le_bytes([a, b])) / 32768.,
            [a, b, c] => i32::from_le_bytes([0, a, b, c]) as f32 / 2147483648.,
            [a, b, c, d] => i32::from_le_bytes([a, b, c, d]) as f32 / 2147483648.,
            _ => return None,
        };
        Some(sample)
    }
}
