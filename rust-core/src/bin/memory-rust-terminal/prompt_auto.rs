//! Ordinary local auto-sync preference action, with no provider effects.

use crate::{
    chat_session::{LocalOwner, provider_unbound},
    live_show::{disable_cli_auto_checked, enable_cli_auto_idle_checked},
};

const HANDOFF_UNCERTAIN: &str = "Auto sync change unconfirmed. Check /auto; not retried.";
pub(super) const OFF_UNBOUND: &str =
    "Auto sync тохиргоо унтраалттай · NotebookLM-ээ /setup-аар холбоно уу";

pub(super) fn turn_off(owner: &LocalOwner) -> Result<(), &'static str> {
    set(owner, false)
}

pub(super) fn turn_on(owner: &LocalOwner) -> Result<(), &'static str> {
    if !owner.allow_idle_auto {
        return Err(HANDOFF_UNCERTAIN);
    }
    set(owner, true)
}

fn set(owner: &LocalOwner, enabled: bool) -> Result<(), &'static str> {
    owner.check()?;
    let admit = |tx: &rusqlite::Transaction<'_>, identity| {
        if identity != owner.identity {
            return Err(HANDOFF_UNCERTAIN);
        }
        let raw_instance: String = tx
            .query_row(
                "SELECT value FROM main.settings WHERE key='archive_instance_id'",
                [],
                |row| row.get(0),
            )
            .map_err(|_| HANDOFF_UNCERTAIN)?;
        if serde_json::from_str::<String>(&raw_instance)
            .ok()
            .as_deref()
            != Some(owner.instance.as_str())
        {
            return Err(HANDOFF_UNCERTAIN);
        }
        provider_unbound(tx, owner.allow_idle_auto).map_err(|_| HANDOFF_UNCERTAIN)?;
        let bound: bool = tx
            .query_row(
                r#"SELECT EXISTS(SELECT 1 FROM main.settings
                   WHERE key IN ('notebook_login_profile','cold_archive_plan')
                   AND value NOT IN ('null','false','""','{}'))"#,
                [],
                |row| row.get(0),
            )
            .map_err(|_| HANDOFF_UNCERTAIN)?;
        if bound {
            return Err(HANDOFF_UNCERTAIN);
        }
        tx.prepare("SELECT id FROM main.conversations LIMIT 0")
            .map_err(|_| HANDOFF_UNCERTAIN)?;
        Ok(())
    };
    let result = if enabled {
        enable_cli_auto_idle_checked(&owner.path, admit, |_| Ok(()))
    } else {
        disable_cli_auto_checked(&owner.path, admit, |_| Ok(()))
    };
    result
        .ok_or(HANDOFF_UNCERTAIN)?
        .map_err(|_| HANDOFF_UNCERTAIN)?;
    owner.check().map_err(|_| HANDOFF_UNCERTAIN)
}
