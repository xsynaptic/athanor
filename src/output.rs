use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};

// etherloom names each object from its hash, so every file the tool writes is reported this way
#[derive(Serialize, JsonSchema, Debug)]
pub(crate) struct OutputFile {
    // Relative to `--out`
    pub(crate) name: &'static str,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}

impl OutputFile {
    pub(crate) fn read(out: &Path, name: &'static str) -> io::Result<Self> {
        let (bytes, sha256) = hash(&mut File::open(out.join(name))?)?;
        Ok(Self {
            name,
            bytes,
            sha256,
        })
    }
}

pub(crate) fn hash(file: &mut File) -> io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut chunk = vec![0_u8; 1 << 20];
    let mut bytes = 0_u64;
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        hasher.update(chunk.get(..read).unwrap_or_default());
    }
    Ok((bytes, hex(&hasher.finalize())))
}

pub(crate) fn hex(digest: &[u8]) -> String {
    digest
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0xf])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect()
}
