-- A17 first-publication, known-ID ambiguous recovery only. Execute inside
-- the existing owner_transaction, after strict binding and inventory checks.
SELECT EXISTS (
    SELECT 1 FROM main.sync_jobs j
    JOIN main.segments s ON s.id=j.segment_id AND s.revision=j.revision
    JOIN main.outbound_revisions o ON o.segment_id=j.segment_id AND o.revision=j.revision
    WHERE j.id=:job AND j.segment_id=:segment AND j.revision=:revision
      AND j.title=:title AND j.new_source_id=:source AND j.stage=:stage
      AND j.failure_phase IS :phase AND j.error IS :error
      AND j.attempts=:attempts AND j.next_attempt=:retry
      AND j.old_source_ids='[]' AND j.prior_source_ids=:prior
      AND s.state IN ('open','sealed') AND s.content_hash<>''
      AND o.masking_policy=json_extract(:marker,'$.masking_policy') AND o.sha256=:sha AND o.snapshot=:bytes
      AND EXISTS(SELECT 1 FROM main.checkpoints WHERE key='markdown-attempt-binding:'||j.id AND value=:marker)
      AND EXISTS(SELECT 1 FROM main.settings WHERE key='archive_instance_id' AND value=:instance)
      AND EXISTS(SELECT 1 FROM main.settings WHERE key='notebook_id' AND value=:notebook)
      AND EXISTS(SELECT 1 FROM main.settings WHERE key='notebook_identity' AND value=:identity)
      AND (CASE WHEN :adopted=1 THEN
          EXISTS(SELECT 1 FROM main.checkpoints WHERE key='source-adoption:'||j.new_source_id AND value='discovered')
          AND NOT EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=j.new_source_id)
        ELSE
          EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=j.new_source_id)
          AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key='source-adoption:'||j.new_source_id)
        END)
      AND NOT EXISTS(SELECT 1 FROM main.sync_jobs h WHERE h.id<>j.id AND
          (h.segment_id=j.segment_id OR h.new_source_id=j.new_source_id))
      AND NOT EXISTS(SELECT 1 FROM main.source_map WHERE source_id=j.new_source_id OR segment_id=j.segment_id)
      AND NOT EXISTS(SELECT 1 FROM main.source_receipts WHERE source_id=j.new_source_id OR segment_id=j.segment_id)
      AND NOT EXISTS(SELECT 1 FROM main.segment_parents WHERE segment_id=j.segment_id)
      AND NOT EXISTS(SELECT 1 FROM main.legacy_job_snapshots WHERE job_id=j.id)
      AND NOT EXISTS(SELECT 1 FROM main.checkpoints WHERE key IN
          ('markdown-upload-name:'||j.id,'docs-link-ownership:'||j.new_source_id))
      AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key IN
          ('docs_web_session','cold_archive_plan','cold_archive_enabled','notebook_source_names'))
      AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm JOIN main.messages m ON m.id=sm.message_id
          JOIN main.conversations c ON c.id=m.conversation_id WHERE sm.segment_id=j.segment_id
          AND c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
);
