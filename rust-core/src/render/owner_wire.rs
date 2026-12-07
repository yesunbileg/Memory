//! Local wire for owner-masked fields and explicitly native-proved prose.
use super::{
    ConversationMeta, MaskedText, OutboundMessage, OutboundSchema, OutboundSegment, RenderError,
    render_outbound,
};
use crate::detector::prose_negative;
use serde::Deserialize;

#[path = "publication_compare.rs"]
mod publication_compare;
#[path = "publication_counts.rs"]
mod publication_counts;

pub const MAX_OWNER_PACKET: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    version: u8,
    schema: u8,
    segment_id: String,
    receipt: String,
    metadata: Vec<Metadata>,
    messages: Vec<Message>,
    proof_policy: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    id: String,
    platform: Option<String>,
    title: Option<String>,
    models: Vec<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    conversation_id: String,
    sequence: u64,
    heading: String,
    body: String,
    body_admission: Option<BodyAdmission>,
}

#[derive(Clone, Copy, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BodyAdmission {
    OwnerMasked,
    ProvePlain,
}

/// Only explicitly marked v2 body fields can be proved natively. Metadata,
/// headings and all other bodies remain masked by the caller; no provider I/O.
pub fn render_masked_owner_packet(input: &[u8]) -> Result<String, RenderError> {
    if input.len() > MAX_OWNER_PACKET {
        return Err(RenderError::OutputTooLarge);
    }
    let packet: Envelope = match serde_json::from_slice(input) {
        Ok(packet) => packet,
        // Strict read-only publication envelopes emit only structural IDs/counts.
        Err(_) => {
            return publication_compare::compare_packet(input)
                .or_else(|_| publication_counts::count_packet(input));
        }
    };
    match packet.version {
        1 if packet.proof_policy.is_none()
            && packet.messages.iter().all(|m| m.body_admission.is_none()) => {}
        2 if packet.proof_policy.as_deref() == Some(prose_negative::POLICY_GRAMMAR)
            && packet
                .messages
                .iter()
                .any(|m| m.body_admission == Some(BodyAdmission::ProvePlain)) =>
        {
            // Validate all proof-tagged fields before producing any output.
            // A missing tag can never turn a v2 body into owner-masked.
            if packet.messages.iter().any(|m| match m.body_admission {
                Some(BodyAdmission::ProvePlain) => !prose_negative::clear(&m.body),
                Some(BodyAdmission::OwnerMasked) => false,
                None => true,
            }) {
                return Err(RenderError::InvalidStructure);
            }
        }
        _ => return Err(RenderError::InvalidStructure),
    }
    let schema = match packet.schema {
        1 => OutboundSchema::V1,
        2 => OutboundSchema::V2,
        _ => return Err(RenderError::InvalidStructure),
    };
    let metadata = packet
        .metadata
        .into_iter()
        .map(|m| ConversationMeta {
            id: m.id,
            platform: m.platform.map(MaskedText),
            title: m.title.map(MaskedText),
            models: m.models.into_iter().map(MaskedText).collect(),
            created_at: m.created_at.map(MaskedText),
            updated_at: m.updated_at.map(MaskedText),
        })
        .collect();
    let messages = packet
        .messages
        .into_iter()
        .map(|m| OutboundMessage {
            conversation_id: m.conversation_id,
            sequence: m.sequence,
            heading: MaskedText(m.heading),
            body: MaskedText(m.body),
        })
        .collect();
    render_outbound(&OutboundSegment {
        schema,
        segment_id: packet.segment_id,
        receipt: packet.receipt,
        max_bytes: MAX_OWNER_PACKET,
        metadata,
        messages,
    })
}
