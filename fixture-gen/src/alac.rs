use alac_encoder::{AlacEncoder, FormatDescription};

use crate::Error;
use crate::pcm::{Pcm, Samples};

pub(crate) const FRAMES_PER_PACKET: usize = 4096;

const ELEMENT_SINGLE: u32 = 0;
const ELEMENT_PAIR: u32 = 1;
const ELEMENT_END: u32 = 7;

pub(crate) struct AlacStream {
    pub(crate) cookie: Vec<u8>,
    pub(crate) packets: Vec<Vec<u8>>,
}

#[derive(Clone, Copy)]
pub(crate) enum Encoding {
    // Apple's reference encoder; alac-encoder 0.3 accepts 16-bit input only
    Compressed,
    // Escape frames hold samples verbatim, which Apple's encoder also emits when prediction does not pay
    Verbatim,
}

pub(crate) fn alac(pcm: &Pcm, encoding: Encoding) -> Result<AlacStream, Error> {
    let Samples::Int { bits, values } = &pcm.samples else {
        return Err("ALAC stores integer samples only".into());
    };
    if !matches!(pcm.channels, 1 | 2) {
        return Err("only mono and stereo ALAC fixtures are written".into());
    }
    match encoding {
        Encoding::Compressed if *bits == 16 => compressed(pcm, values),
        Encoding::Compressed => Err("alac-encoder writes 16-bit ALAC only".into()),
        Encoding::Verbatim => verbatim(pcm, *bits, values),
    }
}

fn compressed(pcm: &Pcm, values: &[i32]) -> Result<AlacStream, Error> {
    let sample_rate = f64::from(pcm.sample_rate);
    let channels = u32::from(pcm.channels);
    let input_format = FormatDescription::pcm::<i16>(sample_rate, channels);
    let output_format =
        FormatDescription::alac(sample_rate, u32::try_from(FRAMES_PER_PACKET)?, channels);
    let mut encoder = AlacEncoder::new(&output_format);

    // The encoder reads its input as native-endian i16
    let mut input = Vec::with_capacity(values.len() * 2);
    for value in values {
        input.extend(i16::try_from(*value)?.to_ne_bytes());
    }

    let mut output = vec![0_u8; output_format.max_packet_size()];
    let mut packets = Vec::new();
    for chunk in input.chunks(FRAMES_PER_PACKET * usize::from(pcm.channels) * 2) {
        // The encoder casts this slice to &[i16] without checking alignment
        if chunk.as_ptr().align_offset(align_of::<i16>()) != 0 {
            return Err("ALAC input chunk is not aligned for i16".into());
        }
        let size = encoder.encode(&input_format, chunk, &mut output);
        packets.push(
            output
                .get(..size)
                .ok_or("ALAC packet overran its buffer")?
                .to_vec(),
        );
    }
    Ok(AlacStream {
        cookie: encoder.magic_cookie(),
        packets,
    })
}

fn verbatim(pcm: &Pcm, bits: u16, values: &[i32]) -> Result<AlacStream, Error> {
    let channels = usize::from(pcm.channels);
    let element = if channels == 2 {
        ELEMENT_PAIR
    } else {
        ELEMENT_SINGLE
    };

    let mut packets = Vec::new();
    for chunk in values.chunks(FRAMES_PER_PACKET * channels) {
        let frames = chunk.len() / channels;
        let partial = frames < FRAMES_PER_PACKET;
        let mut writer = BitWriter::default();
        writer.write(element, 3);
        writer.write(0, 4);
        writer.write(0, 12);
        writer.write(u32::from(partial), 1);
        writer.write(0, 2);
        writer.write(1, 1);
        if partial {
            writer.write(u32::try_from(frames)?, 32);
        }
        for value in chunk {
            writer.write(value.cast_unsigned(), u32::from(bits));
        }
        writer.write(ELEMENT_END, 3);
        packets.push(writer.finish());
    }

    let max_frame_bytes = packets.iter().map(Vec::len).max().unwrap_or(0);
    Ok(AlacStream {
        cookie: cookie(pcm, bits, u32::try_from(max_frame_bytes)?)?,
        packets,
    })
}

// ALACSpecificConfig with the tuning values Apple's encoder writes
fn cookie(pcm: &Pcm, bits: u16, max_frame_bytes: u32) -> Result<Vec<u8>, Error> {
    let mut cookie = Vec::with_capacity(24);
    cookie.extend(u32::try_from(FRAMES_PER_PACKET)?.to_be_bytes());
    cookie.push(0);
    cookie.push(u8::try_from(bits)?);
    cookie.extend([40, 10, 14]);
    cookie.push(u8::try_from(pcm.channels)?);
    cookie.extend(255_u16.to_be_bytes());
    cookie.extend(max_frame_bytes.to_be_bytes());
    cookie.extend(0_u32.to_be_bytes());
    cookie.extend(pcm.sample_rate.to_be_bytes());
    Ok(cookie)
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    pending: u64,
    pending_bits: u32,
}

impl BitWriter {
    // Writes the low `bits` of `value`, most significant first
    fn write(&mut self, value: u32, bits: u32) {
        let mask = if bits == 32 {
            u32::MAX
        } else {
            (1_u32 << bits) - 1
        };
        self.pending = (self.pending << bits) | u64::from(value & mask);
        self.pending_bits += bits;
        while self.pending_bits >= 8 {
            self.pending_bits -= 8;
            self.bytes.push(low_byte(self.pending >> self.pending_bits));
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.pending_bits > 0 {
            self.bytes
                .push(low_byte(self.pending << (8 - self.pending_bits)));
        }
        self.bytes
    }
}

fn low_byte(value: u64) -> u8 {
    let [byte, ..] = value.to_le_bytes();
    byte
}
