//! Terminal dispatch for sync shapes not handled by the local native owner.
//! Publication remains unavailable until an authenticated native transport
//! can bind inventory, claim, upload and completion to the same provider.
use super::output;
use memory_rust_catalog::prompt_sync_binding::{PUBLICATION_UNCONFIRMED_EXIT, Packet};
use std::{path::Path, process::ExitCode};

pub(super) const NATIVE_UNAVAILABLE: &[u8] = b"{\"error\":{\"code\":\"native_sync_transport_unavailable\",\"message\":\"Authenticated native sync transport unavailable; archive retained.\"}}\n";

pub(super) fn run(_path: &Path, _installed: &Path, _uid: u32) -> Option<ExitCode> {
    // The caller already tried the local unbound/stale/cleanup owners.
    // Do not stage raw policy-4 bytes or return a compatibility decline.
    Some(output(NATIVE_UNAVAILABLE, ExitCode::FAILURE))
}

pub(super) fn run_prompt(_packet: &Packet, _installed: &Path, _uid: u32) -> Option<ExitCode> {
    // Never grant a completion or a pre-effect compatibility handoff.
    eprintln!("Authenticated native sync transport unavailable; archive retained.");
    Some(ExitCode::from(PUBLICATION_UNCONFIRMED_EXIT))
}
