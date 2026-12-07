//! Read-only ordinal facts shared by process and scalar reconciliation.
#[derive(Clone, Copy)]
pub struct Observation {
    pub state: u8,
    pub exact: bool,
}

/// Drive: 0 matching or not required; 1 undisclosed; 2 conflicting.
pub fn observation(readiness: Option<bool>, drive: u8) -> Option<Observation> {
    let state = match (readiness, drive) {
        (None, 0) | (Some(_), 2) => 0,
        (Some(false), 0 | 1) => 1,
        (Some(true), 0 | 1) => 2,
        _ => return None,
    };
    Some(Observation {
        state,
        exact: readiness == Some(true) && drive == 0,
    })
}
