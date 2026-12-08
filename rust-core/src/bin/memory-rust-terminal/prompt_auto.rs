//! Ordinary local auto-sync preference action, with no provider effects.

use crate::{chat_session::LocalOwner, live_show::disable_cli_auto_checked};

const HANDOFF_UNCERTAIN: &str = "Auto sync change unconfirmed. Check /auto; not retried.";
pub(super) const OFF_UNBOUND: &str =
    "Auto sync тохиргоо унтраалттай · NotebookLM-ээ /setup-аар холбоно уу";

pub(super) fn turn_off(owner: &LocalOwner) -> Result<(), &'static str> {
    owner.check()?;
    disable_cli_auto_checked(
        &owner.path,
        |tx, identity| {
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
            let bound: bool = tx
                .query_row(
                    r#"SELECT EXISTS(SELECT 1 FROM main.settings
                       WHERE key IN ('notebook_id','storage_path','docs_web_session',
                                     'notebook_identity','tui_auto_sync',
                                     'notebook_login_profile','cold_archive_plan')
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
        },
        |_| Ok(()),
    )
    .ok_or(HANDOFF_UNCERTAIN)?
    .map_err(|_| HANDOFF_UNCERTAIN)?;
    owner.check().map_err(|_| HANDOFF_UNCERTAIN)
}
