use std::io::Cursor;

use aifc::{AifcError, AifcWriteInfo, AifcWriter, FileFormat, SampleFormat};

use crate::Error;
use crate::pcm::{Pcm, Samples};

#[derive(Clone, Copy)]
pub(crate) enum Container {
    Aiff,
    Aifc,
    // AIFF-C `sowt`, the little-endian 16-bit layout Apple's tools write
    AifcSowt,
}

pub(crate) fn aiff(pcm: &Pcm, container: Container) -> Result<Vec<u8>, Error> {
    let sample_format = match (&pcm.samples, container) {
        (Samples::Int { bits: 16, .. }, Container::AifcSowt) => SampleFormat::I16LE,
        (Samples::Int { bits: 16, .. }, Container::Aiff | Container::Aifc) => SampleFormat::I16,
        (Samples::Int { bits: 24, .. }, Container::Aiff | Container::Aifc) => SampleFormat::I24,
        (Samples::Int { bits: 32, .. }, Container::Aiff | Container::Aifc) => SampleFormat::I32,
        (Samples::F32(_), Container::Aifc) => SampleFormat::F32,
        (Samples::F64(_), Container::Aifc) => SampleFormat::F64,
        (Samples::Int { .. } | Samples::F32(_) | Samples::F64(_), _) => {
            return Err("no AIFF layout for this sample format".into());
        }
    };
    let info = AifcWriteInfo {
        file_format: match container {
            Container::Aiff => FileFormat::Aiff,
            Container::Aifc | Container::AifcSowt => FileFormat::Aifc,
        },
        channels: i16::try_from(pcm.channels)?,
        sample_rate: f64::from(pcm.sample_rate),
        sample_format,
    };

    let mut buffer = Cursor::new(Vec::new());
    write_samples(&mut buffer, &info, &pcm.samples).map_err(|error| format!("aifc: {error:?}"))?;
    Ok(buffer.into_inner())
}

// AifcError implements only Debug, so its mapping happens once at the call
fn write_samples(
    buffer: &mut Cursor<Vec<u8>>,
    info: &AifcWriteInfo,
    samples: &Samples,
) -> Result<(), AifcError> {
    let mut writer = AifcWriter::new(buffer, info)?;
    match samples {
        Samples::Int { bits: 16, values } => {
            let values: Vec<i16> = values
                .iter()
                .map(|value| i16::try_from(*value).unwrap_or(i16::MAX))
                .collect();
            writer.write_samples_i16(&values)?;
        }
        Samples::Int { bits: 24, values } => writer.write_samples_i24(values)?,
        Samples::Int { values, .. } => writer.write_samples_i32(values)?,
        Samples::F32(values) => writer.write_samples_f32(values)?,
        Samples::F64(values) => writer.write_samples_f64(values)?,
    }
    writer.finalize()
}
