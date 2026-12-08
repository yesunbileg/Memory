//! Pure replacement cleanup planning after the owner has verified readiness.
//!
//! A cleanup plan never authorizes a remote deletion on its own. Its source
//! presence, ownership, readiness and document identities are observations
//! supplied by the owner, which must hold the archive lock and recheck them.

use std::collections::HashMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Predecessor<'a> {
    pub id: &'a str,
    pub owned: bool,
    pub present: bool,
    pub replacement: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DriveLink<'a> {
    pub source_id: &'a str,
    pub expected_document_id: Option<&'a str>,
    pub observed_document_id: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step<'a> {
    /// Re-prove ownership; remove and confirm absence before detaching locally.
    VerifyDeleteThenDetach(&'a str),
    /// The current complete inventory already confirmed absence.
    DetachAbsent(&'a str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hold {
    InvalidObservation,
    UnverifiedReplacementLink,
}

pub const fn should_detach(owned: bool, replacement: bool) -> bool {
    owned && !replacement
}

/// Preserve predecessor order and collapse identical repeated obligations.
/// An owned, present predecessor requires explicit matching Drive IDs for
/// every applicable replacement part. Missing disclosure is not identity proof.
pub fn plan<'a>(
    candidates: &[Predecessor<'a>],
    drive_links: &[DriveLink<'_>],
) -> Result<Vec<Step<'a>>, Hold> {
    let mut seen = HashMap::new();
    let mut steps = Vec::new();
    let mut remote_removal = false;
    for old in candidates {
        if old.id.is_empty() {
            return Err(Hold::InvalidObservation);
        }
        if let Some(prior) = seen.insert(old.id, old) {
            if old != prior {
                return Err(Hold::InvalidObservation);
            }
            continue;
        }
        if !should_detach(old.owned, old.replacement) {
            continue;
        }
        if old.present {
            remote_removal = true;
            steps.push(Step::VerifyDeleteThenDetach(old.id));
        } else {
            steps.push(Step::DetachAbsent(old.id));
        }
    }
    if remote_removal {
        let mut trusted_links = HashMap::new();
        for link in drive_links {
            if link.source_id.is_empty() {
                return Err(Hold::InvalidObservation);
            }
            if let Some(prior) = trusted_links.insert(link.source_id, link) {
                if prior != link {
                    return Err(Hold::InvalidObservation);
                }
            }
            if !matches!(
                (link.expected_document_id, link.observed_document_id),
                (Some(expected), Some(observed)) if !expected.is_empty() && expected == observed
            ) {
                return Err(Hold::UnverifiedReplacementLink);
            }
        }
    }
    Ok(steps)
}
