SELECT j.id,j.segment_id AS segment,j.revision,j.title,j.stage,j.new_source_id AS new_source,
       j.old_source_ids AS old_sources,j.prior_source_ids AS prior_sources,
       j.attempts,j.next_attempt,j.error,j.failure_phase AS phase,
       s.revision AS active_revision,s.state AS active_state,
       m.source_id AS mapped_source,m.revision AS mapped_revision,
       (SELECT segment_id FROM main.source_map WHERE source_id=?2) AS source_owner,
       r.masking_policy AS policy,r.sha256 AS digest,r.verified_at,r.remote_state,
       (SELECT value FROM main.settings WHERE key='notebook_id') AS notebook,
       (SELECT value FROM main.settings WHERE key='notebook_identity') AS identity,
       (SELECT value FROM main.settings WHERE key='storage_path') AS storage,
       EXISTS(SELECT 1 FROM main.registered_sources WHERE source_id=?2) AS registered,
       EXISTS(SELECT 1 FROM main.checkpoints WHERE key='source-adoption:'||?2) AS adopted,
       (EXISTS(SELECT 1 FROM main.sync_jobs h WHERE h.segment_id=j.segment_id AND h.stage='missing')
        OR EXISTS(SELECT 1 FROM main.settings WHERE key IN ('docs_web_session','cold_archive_plan'))
        OR EXISTS(SELECT 1 FROM main.checkpoints
             WHERE key='sync-attempt-account-v1:'||j.id||':'||j.segment_id||':'||j.revision
                OR (key>='remote-absence:'||j.segment_id||':'
                    AND key<'remote-absence:'||j.segment_id||':~'))) AS held
FROM main.sync_jobs j
JOIN main.segments s ON s.id=j.segment_id
LEFT JOIN main.source_map m ON m.segment_id=j.segment_id
JOIN main.source_receipts r ON r.source_id=?2 AND r.segment_id=j.segment_id AND r.revision=j.revision
JOIN main.outbound_revisions o ON o.segment_id=r.segment_id AND o.revision=r.revision
     AND o.sha256=r.sha256 AND o.masking_policy=r.masking_policy
WHERE j.id=?1
