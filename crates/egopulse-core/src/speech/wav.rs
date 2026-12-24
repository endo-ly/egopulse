//! Concatenation of WAVE chunks produced by speech providers.

use crate::error::SpeechError;
use crate::ports::speech::{MAX_AUDIO_BYTES, SynthesizedAudio};

/// Audio format codes accepted for concatenation.
const FORMAT_PCM: u16 = 1;
const FORMAT_IEEE_FLOAT: u16 = 3;

/// Gap inserted between concatenated chunks, in milliseconds.
const GAP_MS: u64 = 150;

/// Length of the canonical RIFF/WAVE header written before the samples.
const HEADER_LEN: u64 = 44;

/// `data` size written by encoders that stream before the length is known.
const STREAMING_DATA_LEN: u32 = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WavFormat {
    audio_format: u16,
    num_channels: u16,
    sample_rate: u32,
    block_align: u16,
    bits_per_sample: u16,
}

impl WavFormat {
    /// Integer PCM of up to 8 bits is unsigned, so its zero level is mid-scale.
    fn silence_byte(self) -> u8 {
        if self.audio_format == FORMAT_PCM && self.bits_per_sample <= 8 {
            0x80
        } else {
            0
        }
    }
}

struct ParsedWav<'a> {
    format: WavFormat,
    data: &'a [u8],
}

/// Concatenates WAV chunks into a single WAVE file.
///
/// A single chunk is returned unchanged. With multiple chunks every chunk
/// must have extension `wav`, a supported PCM or IEEE-float format, and
/// identical format parameters; a 150 ms silence gap is inserted between
/// chunks.
///
/// # Errors
///
/// Returns [`SpeechError::InvalidWav`] for empty or structurally broken
/// input, [`SpeechError::IncompatibleAudioFormat`] for format mismatches or
/// unsupported format codes (including `WAVE_FORMAT_EXTENSIBLE`),
/// [`SpeechError::ConcatenationUnsupportedFormat`] for non-WAV chunks, and
/// [`SpeechError::PayloadTooLarge`] when the resulting file would exceed
/// [`MAX_AUDIO_BYTES`].
pub fn concat_wav_chunks(chunks: &[SynthesizedAudio]) -> Result<SynthesizedAudio, SpeechError> {
    if let [single] = chunks {
        return Ok(single.clone());
    }
    let parsed = chunks
        .iter()
        .map(|chunk| {
            if chunk.extension != "wav" {
                return Err(SpeechError::ConcatenationUnsupportedFormat {
                    extension: chunk.extension.clone(),
                });
            }
            parse_wav(&chunk.bytes)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let Some(format) = parsed.first().map(|wav| wav.format) else {
        return Err(SpeechError::InvalidWav(
            "no audio chunks to concatenate".to_string(),
        ));
    };
    if let Some(other) = parsed.iter().find(|wav| wav.format != format) {
        return Err(SpeechError::IncompatibleAudioFormat(format!(
            "wav chunks have differing formats: {format:?} vs {:?}",
            other.format
        )));
    }

    let silence_len = u64::from(format.sample_rate) * GAP_MS / 1000 * u64::from(format.block_align);
    let data_len = parsed.iter().map(|wav| wav.data.len() as u64).sum::<u64>()
        + silence_len * (parsed.len() as u64 - 1);
    let padding = data_len % 2;
    let too_large = || SpeechError::PayloadTooLarge {
        max_bytes: MAX_AUDIO_BYTES,
    };
    if HEADER_LEN + data_len + padding > MAX_AUDIO_BYTES as u64 {
        return Err(too_large());
    }
    let data_len = u32::try_from(data_len).map_err(|_| too_large())?;

    let mut bytes = Vec::with_capacity(HEADER_LEN as usize + data_len as usize + 1);
    write_header(&mut bytes, format, data_len);
    for (index, wav) in parsed.iter().enumerate() {
        if index > 0 {
            bytes.resize(bytes.len() + silence_len as usize, format.silence_byte());
        }
        bytes.extend_from_slice(wav.data);
    }
    if padding == 1 {
        bytes.push(0);
    }
    Ok(SynthesizedAudio {
        bytes,
        mime_type: "audio/wav".to_string(),
        extension: "wav".to_string(),
    })
}

fn write_header(out: &mut Vec<u8>, format: WavFormat, data_len: u32) {
    // validate_format guarantees this product fits in a u32.
    let byte_rate = format.sample_rate * format.block_align as u32;
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(HEADER_LEN as u32 - 8 + data_len + data_len % 2).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&format.audio_format.to_le_bytes());
    out.extend_from_slice(&format.num_channels.to_le_bytes());
    out.extend_from_slice(&format.sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&format.block_align.to_le_bytes());
    out.extend_from_slice(&format.bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn parse_wav(bytes: &[u8]) -> Result<ParsedWav<'_>, SpeechError> {
    let invalid = |detail: &str| SpeechError::InvalidWav(detail.to_string());
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(invalid("missing RIFF/WAVE header"));
    }
    let mut format = None;
    let mut data = None;
    let mut rest = &bytes[12..];
    while rest.len() >= 8 && (format.is_none() || data.is_none()) {
        let (id, declared_len) = (&rest[..4], read_u32(rest, 4));
        let body = &rest[8..];
        let len = if id == b"data" && declared_len == STREAMING_DATA_LEN {
            body.len()
        } else {
            declared_len as usize
        };
        let payload = body
            .get(..len)
            .ok_or_else(|| invalid("chunk declares more data than the file contains"))?;
        match id {
            b"fmt " => format = Some(parse_format(payload)?),
            b"data" => data = Some(payload),
            _ => {}
        }
        // RIFF pads odd-sized chunks to an even boundary.
        rest = body.get(len + (len & 1)..).unwrap_or_default();
    }

    let format = format.ok_or_else(|| invalid("missing fmt chunk"))?;
    let data = data.ok_or_else(|| invalid("missing data chunk"))?;
    if !data.len().is_multiple_of(usize::from(format.block_align)) {
        return Err(invalid("data size is not a multiple of block_align"));
    }
    Ok(ParsedWav { format, data })
}

fn parse_format(payload: &[u8]) -> Result<WavFormat, SpeechError> {
    if payload.len() < 16 {
        return Err(SpeechError::InvalidWav(
            "fmt chunk is too short".to_string(),
        ));
    }
    let format = WavFormat {
        audio_format: read_u16(payload, 0),
        num_channels: read_u16(payload, 2),
        sample_rate: read_u32(payload, 4),
        block_align: read_u16(payload, 12),
        bits_per_sample: read_u16(payload, 14),
    };
    validate_format(format)?;
    Ok(format)
}

fn validate_format(format: WavFormat) -> Result<(), SpeechError> {
    if format.audio_format != FORMAT_PCM && format.audio_format != FORMAT_IEEE_FLOAT {
        return Err(SpeechError::IncompatibleAudioFormat(format!(
            "unsupported audio_format {}",
            format.audio_format
        )));
    }
    if format.num_channels == 0
        || format.sample_rate == 0
        || format.block_align == 0
        || format.bits_per_sample == 0
    {
        return Err(SpeechError::InvalidWav(format!(
            "invalid fmt fields: channels={}, sample_rate={}, block_align={}, bits_per_sample={}",
            format.num_channels, format.sample_rate, format.block_align, format.bits_per_sample
        )));
    }
    let bytes_per_sample = (format.bits_per_sample as u32).div_ceil(8);
    if format
        .sample_rate
        .checked_mul(format.block_align as u32)
        .is_none()
    {
        return Err(SpeechError::InvalidWav(
            "sample_rate and block_align overflow the RIFF byte_rate field".to_string(),
        ));
    }
    let expected_block_align = format.num_channels as u32 * bytes_per_sample;
    if expected_block_align != format.block_align as u32 {
        return Err(SpeechError::InvalidWav(format!(
            "block_align {} does not match channels {} and bits_per_sample {}",
            format.block_align, format.num_channels, format.bits_per_sample
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct WavSpec {
        audio_format: u16,
        channels: u16,
        sample_rate: u32,
        bits_per_sample: u16,
        payload: Vec<u8>,
        extra_odd_chunk: bool,
        declared_data_len: Option<u32>,
    }

    impl WavSpec {
        fn pcm(payload: Vec<u8>) -> Self {
            Self {
                audio_format: 1,
                channels: 1,
                sample_rate: 8000,
                bits_per_sample: 16,
                payload,
                extra_odd_chunk: false,
                declared_data_len: None,
            }
        }

        fn build(&self) -> Vec<u8> {
            let block_align = self.channels * self.bits_per_sample.div_ceil(8);
            let byte_rate = self.sample_rate * block_align as u32;
            let declared = self.declared_data_len.unwrap_or(self.payload.len() as u32);
            let mut body = Vec::new();
            body.extend_from_slice(b"WAVE");
            body.extend_from_slice(b"fmt ");
            body.extend_from_slice(&16u32.to_le_bytes());
            body.extend_from_slice(&self.audio_format.to_le_bytes());
            body.extend_from_slice(&self.channels.to_le_bytes());
            body.extend_from_slice(&self.sample_rate.to_le_bytes());
            body.extend_from_slice(&byte_rate.to_le_bytes());
            body.extend_from_slice(&block_align.to_le_bytes());
            body.extend_from_slice(&self.bits_per_sample.to_le_bytes());
            if self.extra_odd_chunk {
                body.extend_from_slice(b"LIST");
                body.extend_from_slice(&3u32.to_le_bytes());
                body.extend_from_slice(b"abc");
                body.push(0);
            }
            body.extend_from_slice(b"data");
            body.extend_from_slice(&declared.to_le_bytes());
            body.extend_from_slice(&self.payload);
            let mut out = Vec::new();
            out.extend_from_slice(b"RIFF");
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&body);
            out
        }

        fn audio(&self) -> SynthesizedAudio {
            SynthesizedAudio {
                bytes: self.build(),
                mime_type: "audio/wav".to_string(),
                extension: "wav".to_string(),
            }
        }
    }

    fn chunk_data(audio: &SynthesizedAudio) -> &[u8] {
        let data_at = audio
            .bytes
            .windows(4)
            .position(|w| w == b"data")
            .expect("data chunk");
        let size =
            u32::from_le_bytes(audio.bytes[data_at + 4..data_at + 8].try_into().unwrap()) as usize;
        &audio.bytes[data_at + 8..data_at + 8 + size]
    }

    #[test]
    fn concat_rejects_empty_input() {
        // Arrange / Act
        let result = concat_wav_chunks(&[]);

        // Assert
        assert!(matches!(result, Err(SpeechError::InvalidWav(_))));
    }

    #[test]
    fn concat_returns_single_chunk_unchanged() {
        // Arrange
        let audio = SynthesizedAudio {
            bytes: vec![1, 2, 3],
            mime_type: "audio/mpeg".to_string(),
            extension: "mp3".to_string(),
        };

        // Act
        let result = concat_wav_chunks(std::slice::from_ref(&audio)).expect("single chunk");

        // Assert
        assert_eq!(result.bytes, audio.bytes);
        assert_eq!(result.extension, "mp3");
    }

    #[test]
    fn concat_joins_pcm_chunks_with_150ms_silence() {
        // Arrange
        let first = WavSpec::pcm(vec![1, 2, 3, 4]).audio();
        let second = WavSpec::pcm(vec![5, 6]).audio();

        // Act
        let joined = concat_wav_chunks(&[first, second]).expect("concat");

        // Assert
        let data = chunk_data(&joined);
        let silence_len = (8000 * 150 / 1000) * 2;
        assert_eq!(joined.extension, "wav");
        assert_eq!(joined.mime_type, "audio/wav");
        assert_eq!(data.len(), 4 + silence_len + 2);
        assert_eq!(&data[..4], &[1, 2, 3, 4]);
        assert!(data[4..4 + silence_len].iter().all(|b| *b == 0));
        assert_eq!(&data[4 + silence_len..], &[5, 6]);
        let riff_size = u32::from_le_bytes(joined.bytes[4..8].try_into().unwrap());
        assert_eq!(riff_size as usize, joined.bytes.len() - 8);
    }

    #[test]
    fn concat_supports_ieee_float_and_skips_odd_chunks() {
        // Arrange
        let mut spec = WavSpec::pcm(vec![0x00, 0x00, 0x80, 0x3f]);
        spec.audio_format = 3;
        spec.bits_per_sample = 32;
        spec.extra_odd_chunk = true;
        let first = spec.audio();
        let second = spec.audio();

        // Act
        let joined = concat_wav_chunks(&[first, second]).expect("concat float");

        // Assert
        let data = chunk_data(&joined);
        assert_eq!(&data[..4], &[0x00, 0x00, 0x80, 0x3f]);
        assert_eq!(&data[data.len() - 4..], &[0x00, 0x00, 0x80, 0x3f]);
    }

    #[test]
    fn concat_rejects_non_wav_extension() {
        // Arrange
        let mut mp3 = WavSpec::pcm(vec![1, 2]).audio();
        mp3.extension = "mp3".to_string();
        let wav = WavSpec::pcm(vec![1, 2]).audio();

        // Act
        let result = concat_wav_chunks(&[mp3, wav]);

        // Assert
        assert!(matches!(
            result,
            Err(SpeechError::ConcatenationUnsupportedFormat { extension }) if extension == "mp3"
        ));
    }

    #[test]
    fn concat_rejects_incompatible_formats() {
        // Arrange
        let first = WavSpec::pcm(vec![1, 2]).audio();
        let mut other = WavSpec::pcm(vec![1, 2]);
        other.sample_rate = 16000;
        let second = other.audio();

        // Act
        let result = concat_wav_chunks(&[first, second]);

        // Assert
        assert!(matches!(
            result,
            Err(SpeechError::IncompatibleAudioFormat(_))
        ));
    }

    #[test]
    fn concat_rejects_extensible_format() {
        // Arrange
        let mut spec = WavSpec::pcm(vec![1, 2]);
        spec.audio_format = 0xfffe;
        let first = spec.audio();
        let second = WavSpec::pcm(vec![1, 2]).audio();

        // Act
        let result = concat_wav_chunks(&[first, second]);

        // Assert
        assert!(matches!(
            result,
            Err(SpeechError::IncompatibleAudioFormat(_))
        ));
    }

    #[test]
    fn concat_rejects_zero_fmt_fields() {
        // Arrange
        for mutate in [
            (|s: &mut WavSpec| s.sample_rate = 0) as fn(&mut WavSpec),
            (|s: &mut WavSpec| s.channels = 0),
            (|s: &mut WavSpec| s.bits_per_sample = 0),
        ] {
            let mut spec = WavSpec::pcm(vec![1, 2]);
            mutate(&mut spec);
            let first = spec.audio();
            let second = WavSpec::pcm(vec![1, 2]).audio();

            // Act
            let result = concat_wav_chunks(&[first, second]);

            // Assert
            assert!(
                matches!(result, Err(SpeechError::InvalidWav(_))),
                "expected InvalidWav, got {result:?}"
            );
        }
    }

    #[test]
    fn concat_rejects_truncated_data_without_panicking() {
        // Arrange
        let mut spec = WavSpec::pcm(vec![1, 2]);
        spec.declared_data_len = Some(100);
        let first = spec.audio();
        let second = WavSpec::pcm(vec![1, 2]).audio();

        // Act
        let result = concat_wav_chunks(&[first, second]);

        // Assert
        assert!(matches!(result, Err(SpeechError::InvalidWav(_))));
    }

    #[test]
    fn concat_rejects_data_not_aligned_to_block() {
        // Arrange
        let first = WavSpec::pcm(vec![1, 2, 3]).audio();
        let second = WavSpec::pcm(vec![1, 2]).audio();

        // Act
        let result = concat_wav_chunks(&[first, second]);

        // Assert
        assert!(matches!(result, Err(SpeechError::InvalidWav(_))));
    }

    #[test]
    fn concat_rejects_byte_rate_overflow() {
        // Arrange
        let mut first = WavSpec::pcm(vec![1, 2]).audio();
        // sample_rate field of the canonical header.
        first.bytes[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut second = WavSpec::pcm(vec![1, 2]).audio();
        second.bytes[24..28].copy_from_slice(&u32::MAX.to_le_bytes());

        // Act
        let result = concat_wav_chunks(&[first, second]);

        // Assert
        assert!(matches!(result, Err(SpeechError::InvalidWav(_))));
    }

    #[test]
    fn concat_rejects_input_without_a_riff_header() {
        // Arrange
        let garbage = SynthesizedAudio {
            bytes: b"not a wav file at all".to_vec(),
            mime_type: "audio/wav".to_string(),
            extension: "wav".to_string(),
        };
        let valid = WavSpec::pcm(vec![1, 2]).audio();

        // Act
        let result = concat_wav_chunks(&[garbage, valid]);

        // Assert
        assert!(matches!(result, Err(SpeechError::InvalidWav(_))));
    }

    #[test]
    fn concat_rejects_output_larger_than_the_audio_limit() {
        // Arrange
        let half = WavSpec::pcm(vec![0; MAX_AUDIO_BYTES / 2]).audio();

        // Act
        let result = concat_wav_chunks(&[half.clone(), half]);

        // Assert
        assert!(matches!(
            result,
            Err(SpeechError::PayloadTooLarge { max_bytes }) if max_bytes == MAX_AUDIO_BYTES
        ));
    }

    #[test]
    fn concat_reads_streamed_wav_with_unknown_data_length() {
        // Arrange
        let mut streamed = WavSpec::pcm(vec![1, 2, 3, 4]);
        streamed.declared_data_len = Some(u32::MAX);
        let second = WavSpec::pcm(vec![5, 6]).audio();

        // Act
        let joined = concat_wav_chunks(&[streamed.audio(), second]).expect("concat");

        // Assert
        let data = chunk_data(&joined);
        assert_eq!(&data[..4], &[1, 2, 3, 4]);
        assert_eq!(&data[data.len() - 2..], &[5, 6]);
    }

    #[test]
    fn concat_uses_mid_scale_silence_and_padding_for_8_bit_pcm() {
        // Arrange
        let mut spec = WavSpec::pcm(vec![1, 2, 3]);
        spec.bits_per_sample = 8;
        let first = spec.audio();
        spec.payload = vec![4, 5];
        let second = spec.audio();

        // Act
        let joined = concat_wav_chunks(&[first, second]).expect("concat");

        // Assert
        let data = chunk_data(&joined);
        assert_eq!(data.len(), 3 + 1200 + 2);
        assert!(data[3..1203].iter().all(|byte| *byte == 0x80));
        assert_eq!(joined.bytes.len(), 44 + data.len() + 1);
        let riff_size = u32::from_le_bytes(joined.bytes[4..8].try_into().unwrap());
        assert_eq!(riff_size as usize, joined.bytes.len() - 8);
    }
}
