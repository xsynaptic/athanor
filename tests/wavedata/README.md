# Wavedata references

`golden.json` and `overall.wavedata` are copied unchanged from `fixtures/v2/` in [`@xsynaptic/plazmoid-wavedata`](https://github.com/xsynaptic/plazmoid/tree/main/packages/plazmoid-wavedata), the reference writer for the format. `src/measure/wavedata.rs` checks its reduction against them.

They start after the crossover, which `tests/pipeline.rs` checks against the format's own rule instead: a tone inside a band reads in that band alone, and a tone on an edge reads 6 dB down in both neighbours.
