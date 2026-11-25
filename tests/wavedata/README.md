# Wavedata references

- `golden.json` and `overall.wavedata` are `fixtures/v2/` from `@xsynaptic/plazmoid-wavedata` 0.3.0 (MIT, © 2026 Alexander Synaptic), unchanged. `src/measure/wavedata.rs` checks its reduction against them.
- `flac-s16.wavedata` and `beats-128.000.wavedata`, each with its descriptor facts as `.json`, are what that package's `writeSourceWavedata` (0.3.0, `hasBands: true`, `mode: 'overall'`) wrote in the toolbox from the fixtures of those names, the mono beat pattern given as an exact `L = R` stereo copy. `tests/pipeline.rs` compares the tool's files with them whole, which the golden set cannot, since it starts after the crossover.

To regenerate them, run `cargo xtask fixtures`, then in the toolbox, from the repo root:

```sh
docker run --rm -v "$PWD/../plazmoid/packages/plazmoid-wavedata:/pkg:ro" \
  -v "$PWD/target/fixtures:/fixtures:ro" -v "$PWD/tests/wavedata:/out" -w /out media-ingest-toolbox sh -c '
  ffmpeg -nostdin -v error -i /fixtures/beats-128.000.wav -af "pan=stereo|c0=c0|c1=c0" -c:a pcm_s16le -y /tmp/beats-stereo.wav
  node write.mjs /fixtures/flac-s16.flac flac-s16
  node write.mjs /tmp/beats-stereo.wav beats-128.000'
```
