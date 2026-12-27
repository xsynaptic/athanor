use flacenc::bitsink::ByteSink;
use flacenc::component::{BitRepr, Stream};
use flacenc::error::Verify;
use flacenc::source::MemSource;

use crate::Error;
use crate::ogg::{self, Packet};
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

const STREAMINFO_OFFSET: usize = 8;

pub(crate) fn flac(pcm: &Pcm, total_frames: TotalFrames, md5: Md5) -> Result<Vec<u8>, Error> {
    written(&encode(pcm, total_frames, md5)?)
}

pub(crate) fn ogg_flac(pcm: &Pcm) -> Result<Vec<u8>, Error> {
    let stream = encode(pcm, TotalFrames::Actual, Md5::Set)?;
    let native = written(&stream)?;
    let mut packets = Vec::new();
    for index in 0..stream.frame_count() {
        let frame = stream.frame(index).ok_or("FLAC stream lost a frame")?;
        packets.push(Packet {
            bytes: written(frame)?,
            frames: frame.block_size(),
        });
    }
    let streaminfo = native
        .get(STREAMINFO_OFFSET..)
        .ok_or("FLAC has no STREAMINFO")?;
    ogg::ogg_flac(streaminfo, &packets)
}

fn encode(pcm: &Pcm, total_frames: TotalFrames, md5: Md5) -> Result<Stream, Error> {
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
    Ok(stream)
}

fn written(component: &impl BitRepr) -> Result<Vec<u8>, Error> {
    let mut sink = ByteSink::new();
    component.write(&mut sink)?;
    Ok(sink.into_inner())
}
