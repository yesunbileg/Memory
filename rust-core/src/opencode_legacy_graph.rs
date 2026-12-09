//! Closed legacy JSON session graph, never a directory discovery routine.
use super::*;

pub(in crate::import_writer) fn legacy_graph_image(
    source: &Path,
    mut consume: impl FnMut(&Path, Vec<u8>) -> Result<()>,
) -> Result<(String, String)> {
    if !source.is_absolute() || source.canonicalize().map_err(|_| NO)? != source {
        return Err(NO);
    }
    let sid = name(source, "ses_")?;
    let info = source.parent().ok_or(NO)?;
    let session = info.parent().ok_or(NO)?;
    let storage = session.parent().ok_or(NO)?;
    let project = storage.parent().ok_or(NO)?;
    let projects = project.parent().ok_or(NO)?;
    if info.file_name().and_then(|v| v.to_str()) != Some("info")
        || session.file_name().and_then(|v| v.to_str()) != Some("session")
        || storage.file_name().and_then(|v| v.to_str()) != Some("storage")
        || projects.file_name().and_then(|v| v.to_str()) != Some("project")
    {
        return Err(NO);
    }
    let message_root = session.join("message");
    let part_root = session.join("part");
    let messages = message_root.join(&sid);
    let parts = part_root.join(&sid);
    let mut directories = Vec::new();
    let mut watch = |path: &Path| -> Result<()> {
        directories.push((path.to_owned(), directory_stamp(path, false)?));
        Ok(())
    };
    for dir in [
        projects,
        project,
        storage,
        session,
        info,
        &message_root,
        &part_root,
        &messages,
        &parts,
    ] {
        watch(dir)?;
    }
    let mut remaining = MAX_BYTES;
    let mut stats = Vec::new();
    let mut content = Sha256::new_with_prefix(b"memory-opencode-legacy-json-graph-v1\0");
    consume(
        source,
        append_witness(source, &mut remaining, &mut stats, &mut content, false)?,
    )?;
    for message in children(&messages, "msg_")? {
        consume(
            &message,
            append_witness(&message, &mut remaining, &mut stats, &mut content, false)?,
        )?;
        let msg_parts = parts.join(name(&message, "msg_")?);
        watch(&msg_parts)?;
        for part in children(&msg_parts, "prt_")? {
            consume(
                &part,
                append_witness(&part, &mut remaining, &mut stats, &mut content, false)?,
            )?;
        }
    }
    let mut stamps = Vec::new();
    for (path, expected) in directories {
        if directory_stamp(&path, false)? != expected {
            return Err(NO);
        }
        stamps.push(json!([path.to_str().ok_or(NO)?, expected]));
    }
    content.update(python_json(&json!(stamps), false)?.as_bytes());
    // The portable importer hashes exactly these ordered source stat tuples.
    Ok((
        sha256(python_json(&json!(stats), false)?.as_bytes()),
        format!("{:x}", content.finalize()),
    ))
}
