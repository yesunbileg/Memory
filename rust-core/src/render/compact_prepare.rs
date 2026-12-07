//! Structural schema-2 heading preparation. The owner must mask the result.
use super::super::{CompactClock, MASKING_POLICY, RenderError, compact_heading_text};
use serde::Deserialize;
use sha2::{Digest, Sha256};

const MAX_ROWS: usize = 65_536;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Platform {
    Chatgpt,
    Claude,
    Gemini,
    Codex,
    Opencode,
    Other,
}

impl Platform {
    fn label(&self) -> &'static str {
        match self {
            Self::Chatgpt => "chatgpt",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
            Self::Codex => "codex",
            Self::Opencode => "opencode",
            Self::Other => "other",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Progress,
    ThinkingSummary,
    Other,
}

impl Kind {
    fn label(&self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::ThinkingSummary => "thinking_summary",
            Self::Other => "other",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    operation: String,
    masking_policy: usize,
    facts: Vec<(bool, Platform, Kind, Option<[u8; 4]>)>,
}

pub(super) fn prepare_packet(input: &[u8]) -> Result<String, RenderError> {
    let request: Request =
        serde_json::from_slice(input).map_err(|_| RenderError::InvalidStructure)?;
    if request.version != 6
        || request.operation != "prepare_compact_outbound_headings"
        || request.masking_policy != MASKING_POLICY
        || request.facts.is_empty()
        || request.facts.len() > MAX_ROWS
    {
        return Err(RenderError::InvalidStructure);
    }
    let mut headings = Vec::with_capacity(request.facts.len());
    for (user, platform, kind, clock) in request.facts {
        let clock = clock.map(|[month, day, hour, minute]| CompactClock {
            month,
            day,
            hour,
            minute,
        });
        headings.push(compact_heading_text(
            if user { "user" } else { "other" },
            platform.label(),
            kind.label(),
            clock,
        )?);
    }
    serde_json::to_string(&(6_u8, format!("{:x}", Sha256::digest(input)), headings))
        .map_err(|_| RenderError::InvalidStructure)
}
