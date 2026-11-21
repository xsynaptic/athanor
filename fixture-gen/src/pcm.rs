use crate::Error;

// The exact samples a fixture stores, so a lossless decode can be compared bit for bit
#[derive(Clone, Debug, PartialEq)]
pub struct Pcm {
    pub sample_rate: u32,
    pub channels: u16,
    pub samples: Samples,
}

// Interleaved; `Int` values sit in the low `bits` of each i32, sign-extended
#[derive(Clone, Debug, PartialEq)]
pub enum Samples {
    Int { bits: u16, values: Vec<i32> },
    F32(Vec<f32>),
    F64(Vec<f64>),
}

#[derive(Clone, Copy)]
pub(crate) enum Endian {
    Big,
    Little,
}

impl Pcm {
    #[must_use]
    pub fn frames(&self) -> usize {
        self.samples.count() / usize::from(self.channels)
    }

    #[must_use]
    pub fn bits(&self) -> u16 {
        match &self.samples {
            Samples::Int { bits, .. } => *bits,
            Samples::F32(_) => 32,
            Samples::F64(_) => 64,
        }
    }

    #[must_use]
    pub fn is_float(&self) -> bool {
        match &self.samples {
            Samples::Int { .. } => false,
            Samples::F32(_) | Samples::F64(_) => true,
        }
    }

    pub(crate) fn bytes_per_sample(&self) -> u16 {
        self.bits().div_ceil(8)
    }

    pub(crate) fn block_align(&self) -> u16 {
        self.bytes_per_sample() * self.channels
    }

    pub(crate) fn to_bytes(&self, endian: Endian) -> Result<Vec<u8>, Error> {
        let mut bytes =
            Vec::with_capacity(self.samples.count() * usize::from(self.bytes_per_sample()));
        match &self.samples {
            Samples::Int { bits, values } => {
                for value in values {
                    push_int(&mut bytes, *value, *bits, endian)?;
                }
            }
            Samples::F32(values) => {
                for value in values {
                    bytes.extend(match endian {
                        Endian::Big => value.to_be_bytes(),
                        Endian::Little => value.to_le_bytes(),
                    });
                }
            }
            Samples::F64(values) => {
                for value in values {
                    bytes.extend(match endian {
                        Endian::Big => value.to_be_bytes(),
                        Endian::Little => value.to_le_bytes(),
                    });
                }
            }
        }
        Ok(bytes)
    }
}

impl Samples {
    #[must_use]
    pub fn count(&self) -> usize {
        match self {
            Self::Int { values, .. } => values.len(),
            Self::F32(values) => values.len(),
            Self::F64(values) => values.len(),
        }
    }
}

fn push_int(bytes: &mut Vec<u8>, value: i32, bits: u16, endian: Endian) -> Result<(), Error> {
    let [b0, b1, b2, b3] = value.to_le_bytes();
    match (bits, endian) {
        // WAV stores 8-bit samples unsigned
        (8, Endian::Little) => bytes.push(u8::try_from(value + 128)?),
        (16, Endian::Little) => bytes.extend([b0, b1]),
        (16, Endian::Big) => bytes.extend([b1, b0]),
        (24, Endian::Little) => bytes.extend([b0, b1, b2]),
        (24, Endian::Big) => bytes.extend([b2, b1, b0]),
        (32, Endian::Little) => bytes.extend([b0, b1, b2, b3]),
        (32, Endian::Big) => bytes.extend([b3, b2, b1, b0]),
        _ => return Err(format!("no byte layout for {bits}-bit samples").into()),
    }
    Ok(())
}
