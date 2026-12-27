# athanor

Athanor prepares lossless audio for publishing. It checks a source file, normalizes it to a 16-bit 44.1 kHz FLAC (the base), measures it, and makes an Opus stream and tagged FLAC, AIFF and MP3 files from the base. Each command writes a JSON manifest of what it found and made.

It is a synchronous Rust command-line tool with no network access and no database. Encoding settings are compiled in, apart from the stream's bitrate, which the caller picks from a fixed list.

## Commands

| Command | Input | Output |
| --- | --- | --- |
| `probe` | a source file | whether the file is accepted, and why not if it is refused |
| `ingest` | a source file | the base, its loudness and clipping, and any of a waveform, fingerprint, tempo and key |
| `album` | the ingest manifests of an album's tracks | album loudness |
| `derive` | a base and a JSON job | the tagged stream and downloads the job asks for, the downloads with cover art and ReplayGain |
| `recipes` | none | the current recipe of each output |
| `schema` | none | JSON Schema for the manifests, the job, the progress events and the recipes |

Source files can be WAV, AIFF, FLAC, Ogg FLAC, ALAC or CAF, in mono or stereo, at 16 bits or more and 44.1 to 192 kHz, up to 12 hours and 4 GiB. Loudness (EBU R 128), true peak and clipping are always measured. `--analyses` takes a comma-separated list of what else to run: `waveform`, `fingerprint` (AcoustID), `bpm` and `key`.

A job lists the renditions to make, each once. The stream takes a bitrate of 128 or 160:

```json
{
  "base_sha256": "…",
  "renditions": [{ "rendition": "stream", "bitrate_kbps": 128 }, { "rendition": "flac" }],
  "tags": { "title": "Title", "artist": "Artist" }
}
```

A tag that one of the renditions cannot hold as given is refused rather than dropped. The stream holds title, artist, album artist, album, track, disc and date.

## Design

- **Source files are untrusted.** Only Rust code reads them, with limits on the CPU and memory a file can claim. ffmpeg only sees PCM that athanor decoded or files that athanor wrote. The code contains no `unsafe`.
- **The base is reproducible.** The same source gives the same bytes on arm64 and amd64, and tests check them against committed hashes.
- **Stale files are easy to find.** Each output's manifest entry carries a `recipe`, a short hash of its settings, so a caller can tell what to regenerate after an update. `athanor recipes` prints them before any work starts.
- **Failures are explicit.** Exit codes distinguish a refused file, a caller's mistake, an internal fault and a host problem worth retrying, and errors are logged to stderr as JSON. A refusal leaves a manifest that says why; a run that fails leaves none.

## Usage

The Docker image includes ffmpeg and the analyzers at pinned versions, and is tagged with the crate version:

```sh
cargo xtask image
docker run --rm --init --network none -v "$PWD:/work" -w /work athanor:0.4.2 ingest track.wav --analyses waveform --out out
```

This writes `base.flac`, `waveform.wavedata` and `manifest.json` to `out/`.

## Development

```sh
cargo xtask check      # format, dependency and lint checks, then the tests that need no Docker
cargo xtask fix        # autofix what it can, then check
cargo xtask test-full  # every test, in Docker
cargo xtask soak       # a minute of randomly damaged files, before a decoder upgrade
```

`check` needs [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) and [cargo-shear](https://github.com/Boshen/cargo-shear). Test audio is generated in memory, including the EBU Tech 3341 and 3342 signals used to verify the loudness meter.

## License

[MIT](LICENSE). The Docker image also contains third-party tools under their own licences, including GPL analyzers built on [libkeyfinder](https://github.com/mixxxdj/libkeyfinder) and [qm-dsp](https://github.com/c4dm/qm-dsp).
