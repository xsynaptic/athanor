use schemars::JsonSchema;
use serde::Serialize;

#[derive(Serialize, JsonSchema, Clone, Debug, PartialEq, Eq)]
#[schemars(rename = "{Code}Notice")]
pub struct Notice<Code> {
    pub code: Code,
    pub detail: String,
}

impl<Code> Notice<Code> {
    pub(crate) fn new(code: Code, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

pub type Refusal = Notice<RefusalCode>;
pub type Warning = Notice<WarningCode>;

#[derive(Serialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    TooLarge,
    UnsupportedFormat,
    LossyCodec,
    TooManyChannels,
    SampleRateTooLow,
    SampleRateTooHigh,
    BitDepthTooLow,
    TooLong,
    DecodeTooSlow,
    Truncated,
    Corrupt,
    Empty,
}

#[derive(Serialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum WarningCode {
    Mono,
    ChecksumAbsent,
    TruncatedTail,
    GainReduced,
    ResolutionReduced,
    Clipping,
    NearSilent,
}
