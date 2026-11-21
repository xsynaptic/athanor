use std::path::PathBuf;
use std::sync::LazyLock;

use fixture_gen::{Fixture, Kind};
use media_ingest::policy;
use proptest::prelude::*;
use proptest::sample::Index;
use proptest::test_runner::{Config, RngSeed};

// Container and codec headers sit in the first bytes of every fixture format but MP4, whose `moov` the flips reach
const HEADER_BYTES: usize = 128;
// 3.8 s in the step grade's debug build: about 1 s to build the fixtures, then 22 ms a case
const CASES: u32 = 128;

static FIXTURES: LazyLock<Vec<Fixture>> = LazyLock::new(|| {
    fixture_gen::entries()
        .filter(|(_, kind)| *kind == Kind::Valid)
        .map(|(name, _)| fixture_gen::build(name).unwrap())
        .collect()
});

#[derive(Clone, Debug)]
enum Mutation {
    Truncate(Index),
    FlipBit(Index, u8),
    OverwriteHeader(Index, u8),
}

impl Mutation {
    fn apply(&self, bytes: &mut Vec<u8>) {
        let length = bytes.len();
        if length == 0 {
            return;
        }
        match self {
            Self::Truncate(at) => bytes.truncate(at.index(length)),
            Self::FlipBit(at, bit) => bytes[at.index(length)] ^= 1 << bit,
            Self::OverwriteHeader(at, byte) => bytes[at.index(length.min(HEADER_BYTES))] = *byte,
        }
    }
}

fn mutation() -> impl Strategy<Value = Mutation> {
    prop_oneof![
        any::<Index>().prop_map(Mutation::Truncate),
        (any::<Index>(), 0..8_u8).prop_map(|(at, bit)| Mutation::FlipBit(at, bit)),
        (any::<Index>(), any::<u8>()).prop_map(|(at, byte)| Mutation::OverwriteHeader(at, byte)),
    ]
}

proptest! {
    // Seeded, so the step grade turns red on a change here and never on a lucky draw
    #![proptest_config(Config {
        cases: CASES,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x6d65_6469_6120),
        ..Config::default()
    })]

    #[test]
    fn probe_reports_on_any_damaged_upload(
        fixture in any::<Index>(),
        mutations in prop::collection::vec(mutation(), 1..=4),
    ) {
        let fixture = &FIXTURES[fixture.index(FIXTURES.len())];
        let mut bytes = fixture.bytes.clone();
        for mutation in &mutations {
            mutation.apply(&mut bytes);
        }
        let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("probe-mutation");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(fixture.name);
        #[expect(
            clippy::disallowed_methods,
            reason = "Probe reads a path, so the mutated fixture goes to a scratch file"
        )]
        std::fs::write(&path, &bytes).unwrap();
        let probed = media_ingest::probe::probe(&path, &policy::DEFAULT);
        prop_assert!(probed.is_ok(), "{}: {:?}", fixture.name, probed.err());
    }
}
