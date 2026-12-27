use schemars::{JsonSchema, Schema, schema_for};
use serde::Serialize;

use crate::base::Base;
use crate::derive::{Derived, Job};
use crate::measure::Measurements;
use crate::notice::{Refusal, Warning};
use crate::policy::{
    AnalyzerPolicy, BasePolicy, DecodeBudget, DerivePolicy, FingerprintPolicy, Policy,
    WaveformPolicy,
};
use crate::probe::Report;
use crate::progress::Event;
use crate::recipe::Recipes;

// Bumped on any change a consumer's parser would notice; the snapshot test shows each one
const SCHEMA_VERSION: u32 = 4;

#[derive(Serialize, JsonSchema)]
struct Tool {
    name: &'static str,
    // Provenance only; each output's `recipe` says whether a release moved its bytes
    version: &'static str,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "{Body}Manifest")]
pub(crate) struct Manifest<Body> {
    schema_version: u32,
    tool: Tool,
    #[serde(flatten)]
    body: Body,
}

impl<Body> Manifest<Body> {
    pub(crate) fn new(body: Body) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            tool: Tool {
                name: env!("CARGO_PKG_NAME"),
                version: env!("CARGO_PKG_VERSION"),
            },
            body,
        }
    }
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(crate) enum Probe {
    Accepted {
        warnings: Vec<Warning>,
        probe: Report,
    },
    Refused {
        refusal: Refusal,
        probe: Report,
    },
}

// Warnings from every stage, so the caller reads one list
#[derive(Serialize, JsonSchema)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "Built once per run and serialized in place"
)]
pub(crate) enum Ingest {
    Accepted {
        policy: IngestPolicy,
        warnings: Vec<Warning>,
        // The base holds the upload's samples exactly, so the original need not be kept
        original_redundant: bool,
        probe: Report,
        base: Base,
        measurements: Measurements,
    },
    Refused {
        policy: IngestPolicy,
        refusal: Refusal,
        probe: Report,
    },
}

#[derive(Serialize, JsonSchema, Clone, Copy)]
pub(crate) struct IngestPolicy {
    base: BasePolicy,
    waveform: WaveformPolicy,
    fingerprint: FingerprintPolicy,
    decode_budget: DecodeBudget,
    analyzers: AnalyzerPolicy,
}

impl IngestPolicy {
    pub(crate) fn of(policy: &Policy) -> Self {
        Self {
            base: policy.base,
            waveform: policy.waveform,
            fingerprint: policy.fingerprint,
            decode_budget: policy.decode_budget,
            analyzers: policy.analyzers,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Album {
    pub(crate) album: crate::album::Album,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Derive {
    pub(crate) policy: DerivePolicy,
    #[serde(flatten)]
    pub(crate) derived: Derived,
}

#[derive(Serialize)]
pub(crate) struct Schemas {
    probe: Schema,
    ingest: Schema,
    album: Schema,
    derive: Schema,
    derive_job: Schema,
    progress_event: Schema,
    recipes: Schema,
}

pub(crate) fn schemas() -> Schemas {
    Schemas {
        probe: schema_for!(Manifest<Probe>),
        ingest: schema_for!(Manifest<Ingest>),
        album: schema_for!(Manifest<Album>),
        derive: schema_for!(Manifest<Derive>),
        derive_job: schema_for!(Job),
        progress_event: schema_for!(Event),
        recipes: schema_for!(Recipes),
    }
}
