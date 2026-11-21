use flacenc::bitsink::ByteSink;
use flacenc::component::BitRepr;
use flacenc::error::Verify;
use flacenc::source::MemSource;

use crate::Error;
use crate::pcm::{Pcm, Samples};

#[derive(Clone, Copy)]
pub(crate) enum TotalFrames {
    Actual,
    // STREAMINFO claims this many frames whatever the stream holds
    Claimed(usize),
}

#[derive(Clone, Copy)]
pub(crate) enum Md5 {
    Set,
    // As an unfinalized libFLAC encode leaves it
    Unset,
    // Set, but to the digest of other samples
    Wrong,
}

pub(crate) fn flac(pcm: &Pcm, total_frames: TotalFrames, md5: Md5) -> Result<Vec<u8>, Error> {
    let Samples::Int { bits, values } = &pcm.samples else {
        return Err("FLAC stores integer samples only".into());
    };
    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|(_, error)| error)?;
    let source = MemSource::from_samples(
        values,
        usize::from(pcm.channels),
        usize::from(*bits),
        usize::try_from(pcm.sample_rate)?,
    );
    let mut stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size)
        .map_err(|error| error.to_string())?;
    // flacenc 0.5.1 counts the short last block as the minimum, which reads as variable blocksize
    stream
        .stream_info_mut()
        .set_block_sizes(config.block_size, config.block_size)?;
    if let TotalFrames::Claimed(frames) = total_frames {
        stream.stream_info_mut().set_total_samples(frames);
    }
    match md5 {
        Md5::Set => {}
        Md5::Unset => stream.stream_info_mut().set_md5_digest(&[0; 16]),
        Md5::Wrong => stream.stream_info_mut().set_md5_digest(&[0x5a; 16]),
    }

    let mut sink = ByteSink::new();
    stream.write(&mut sink)?;
    Ok(sink.into_inner())
}
