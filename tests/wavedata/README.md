# Wavedata references

Expected waveform files from [`@xsynaptic/plazmoid-wavedata`](https://github.com/xsynaptic/plazmoid/tree/main/packages/plazmoid-wavedata), the reference writer for the format.

- `golden.json` and `overall.wavedata` are copied unchanged from the package's `fixtures/v2/`. `src/measure/wavedata.rs` checks its reduction against them.
- `flac-s16` and `beats-128.000` were written by the package from the fixtures of those names, the mono beat pattern first copied to both channels. `tests/pipeline.rs` compares whole files with them, which covers the crossover that the golden set leaves out.

To regenerate the second pair, build plazmoid in a checkout beside this repo. Run `cargo xtask test-full` to build the toolbox image and `cargo xtask fixtures` to write the fixtures, then from the repo root:

```sh
docker run --rm -v "$PWD/../plazmoid/packages/plazmoid-wavedata:/pkg:ro" \
  -v "$PWD/target/fixtures:/fixtures:ro" -v "$PWD/tests/wavedata:/out" -w /out athanor-toolbox sh -c '
  ffmpeg -nostdin -v error -i /fixtures/beats-128.000.wav -af "pan=stereo|c0=c0|c1=c0" -c:a pcm_s16le -y /tmp/beats-stereo.wav
  node write.mjs /fixtures/flac-s16.flac flac-s16
  node write.mjs /tmp/beats-stereo.wav beats-128.000'
```
