//! Cuts the encoder output into chunks a listener can start at.
//!
//! Sonos can connect, or reconnect, at any moment and begins with whatever
//! chunk comes next. For AAC that chunk has to start on an ADTS frame header.
//! For raw PCM it has to start on a whole sample frame, otherwise every sample
//! after it is misaligned and the speaker plays noise.

use crate::format::{Format, PCM_FRAME_BYTES};

const ADTS_HEADER_LEN: usize = 7;

pub enum Framer {
    /// Emits whole ADTS frames only.
    Adts { pending: Vec<u8> },
    /// Emits a multiple of `block` bytes and holds back the remainder.
    Aligned { block: usize, pending: Vec<u8> },
    /// MP3 decoders find the next frame header on their own.
    Passthrough,
}

impl Framer {
    pub fn for_format(format: Format) -> Self {
        match format {
            Format::Aac => Framer::Adts { pending: Vec::new() },
            Format::Wav => Framer::Aligned {
                block: PCM_FRAME_BYTES,
                pending: Vec::new(),
            },
            Format::Mp3 => Framer::Passthrough,
        }
    }

    /// Feeds encoder output and returns what can be published now.
    pub fn push(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        match self {
            Framer::Passthrough => (!data.is_empty()).then(|| data.to_vec()),
            Framer::Aligned { block, pending } => {
                pending.extend_from_slice(data);
                let usable = pending.len() - pending.len() % *block;
                if usable == 0 {
                    return None;
                }
                let rest = pending.split_off(usable);
                Some(std::mem::replace(pending, rest))
            }
            Framer::Adts { pending } => {
                pending.extend_from_slice(data);
                let mut out = Vec::new();
                let mut pos = 0;
                while pending.len() - pos >= ADTS_HEADER_LEN {
                    let frame = &pending[pos..];
                    let len = adts_frame_len(frame);
                    if !is_adts_sync(frame) || len < ADTS_HEADER_LEN {
                        pos += 1; // not a header: skip ahead to resynchronise
                        continue;
                    }
                    if frame.len() < len {
                        break; // wait for the rest of this frame
                    }
                    out.extend_from_slice(&frame[..len]);
                    pos += len;
                }
                pending.drain(..pos);
                (!out.is_empty()).then_some(out)
            }
        }
    }
}

/// Splits a chunk of whole ADTS frames, as the framer publishes them, into
/// the individual frames, plus whatever trailing bytes did not parse.
pub fn adts_frames(mut data: &[u8]) -> (Vec<&[u8]>, &[u8]) {
    let mut frames = Vec::new();
    while data.len() >= ADTS_HEADER_LEN && is_adts_sync(data) {
        let len = adts_frame_len(data);
        if len < ADTS_HEADER_LEN || len > data.len() {
            break;
        }
        let (frame, rest) = data.split_at(len);
        frames.push(frame);
        data = rest;
    }
    (frames, data)
}

fn is_adts_sync(b: &[u8]) -> bool {
    // 12-bit syncword plus layer bits that are always zero.
    b[0] == 0xFF && (b[1] & 0xF6) == 0xF0
}

/// Total frame length, header included, from bits 30..43 of the header.
fn adts_frame_len(b: &[u8]) -> usize {
    (usize::from(b[3] & 0x03) << 11) | (usize::from(b[4]) << 3) | (usize::from(b[5]) >> 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adts_frame(payload: u8, payload_len: usize) -> Vec<u8> {
        let total = ADTS_HEADER_LEN + payload_len;
        let mut frame = vec![
            0xFF,
            0xF1,
            0x50,
            0x80 | ((total >> 11) & 0x03) as u8,
            ((total >> 3) & 0xFF) as u8,
            (((total & 0x07) << 5) | 0x1F) as u8,
            0xFC,
        ];
        frame.extend(std::iter::repeat_n(payload, payload_len));
        frame
    }

    #[test]
    fn reads_the_frame_length() {
        let frame = adts_frame(0, 683);
        assert_eq!(adts_frame_len(&frame), 690);
    }

    #[test]
    fn emits_only_whole_adts_frames() {
        let a = adts_frame(1, 300);
        let b = adts_frame(2, 2000); // longer than 2^11 to exercise the high bits
        let stream: Vec<u8> = a.iter().chain(&b).copied().collect();

        let mut framer = Framer::for_format(Format::Aac);
        assert_eq!(framer.push(&stream[..5]), None);
        assert_eq!(framer.push(&stream[5..a.len() + 10]), Some(a.clone()));
        assert_eq!(framer.push(&stream[a.len() + 10..stream.len() - 1]), None);
        assert_eq!(framer.push(&stream[stream.len() - 1..]), Some(b.clone()));
    }

    #[test]
    fn skips_garbage_before_a_header() {
        let frame = adts_frame(7, 40);
        let mut input = vec![0x00, 0xFF, 0x12, 0x34];
        input.extend(&frame);
        let mut framer = Framer::for_format(Format::Aac);
        assert_eq!(framer.push(&input), Some(frame));
    }

    #[test]
    fn pcm_is_kept_on_sample_frame_boundaries() {
        let mut framer = Framer::for_format(Format::Wav);
        assert_eq!(framer.push(&[1, 2, 3]), None);
        assert_eq!(framer.push(&[4, 5, 6]), Some(vec![1, 2, 3, 4]));
        assert_eq!(framer.push(&[7, 8, 9, 10, 11]), Some(vec![5, 6, 7, 8]));
        assert_eq!(framer.push(&[12]), Some(vec![9, 10, 11, 12]));
    }

    #[test]
    fn mp3_passes_through() {
        let mut framer = Framer::for_format(Format::Mp3);
        assert_eq!(framer.push(&[1, 2, 3]), Some(vec![1, 2, 3]));
        assert_eq!(framer.push(&[]), None);
    }
}
