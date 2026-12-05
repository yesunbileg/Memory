WITH RECURSIVE
    edges(parent,child) AS (
        SELECT parent_id,segment_id FROM main.segment_parents
        UNION
        SELECT p.value,c.value FROM json_each(?2,'$.parents') p
        CROSS JOIN json_each(?2,'$.children') c
    ), held(id) AS (
        SELECT j.segment_id FROM main.sync_jobs j WHERE (j.stage='superseded' AND j.failure_phase='google_docs_cutover'
    AND j.new_source_id IS NULL) OR (
    j.stage IN ('uploading','uncertain')
    OR (j.stage='processing' AND j.failure_phase='finalize_uncertain')
    OR (j.stage IN ('processing','registered','ready') AND (
        EXISTS (SELECT 1 FROM main.checkpoints c WHERE c.key='source-adoption:' || j.new_source_id)
        OR NOT EXISTS (SELECT 1 FROM main.outbound_revisions o
            WHERE o.segment_id=j.segment_id AND o.revision=j.revision AND o.masking_policy=?1)
    ))
)
        UNION
        SELECT e.child FROM edges e JOIN held h ON e.parent=h.id
    ), missing(id) AS (
        SELECT DISTINCT j.segment_id FROM main.sync_jobs j WHERE j.stage='missing'
    ), local_only(id) AS (
        SELECT DISTINCT sm.segment_id FROM main.segment_messages sm
    JOIN main.messages m ON m.id=sm.message_id
    JOIN main.conversations c ON c.id=m.conversation_id WHERE (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')
    )
SELECT
    -- CASE guarantees the message probe is skipped on SQLite builds
    -- that eagerly evaluate both sides of AND inside an expression.
    CASE WHEN EXISTS(SELECT 1 FROM main.conversations c
        WHERE NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:'))
    THEN EXISTS(SELECT 1 FROM main.messages m
        WHERE NOT EXISTS(SELECT 1 FROM main.segment_messages sm
            WHERE sm.message_id=m.id AND sm.segment_id IN (
                SELECT s.id FROM main.segments s WHERE s.state!='retired'))
          AND EXISTS(SELECT 1 FROM main.conversations c WHERE c.id=m.conversation_id
            AND NOT (c.platform='chatgpt' AND substr(c.external_id,1,4)='dot:')))
    ELSE 0 END
    OR EXISTS(
        SELECT 1 FROM main.segments s LEFT JOIN main.source_map m ON m.segment_id=s.id
        WHERE s.state!='retired'
          AND NOT EXISTS(SELECT 1 FROM missing x WHERE x.id=s.id)
          AND NOT EXISTS(SELECT 1 FROM held x WHERE x.id=s.id)
          AND NOT EXISTS(SELECT 1 FROM local_only x WHERE x.id=s.id)
          AND (
              (s.id NOT IN (SELECT value FROM json_each(?3))
               AND (s.content_hash='' OR (
                  (m.source_id IS NULL OR m.revision!=s.revision)
                  AND NOT EXISTS(SELECT 1 FROM main.sync_jobs j
                      WHERE j.segment_id=s.id AND j.revision=s.revision))))
              OR (m.revision=s.revision AND NOT EXISTS(SELECT 1 FROM main.source_receipts r
                    WHERE r.source_id=m.source_id AND r.masking_policy=?1))
          )),
    (SELECT min(j.next_attempt) FROM main.sync_jobs j
        WHERE j.stage NOT IN ('done','superseded','missing')
          AND NOT EXISTS(SELECT 1 FROM missing x WHERE x.id=j.segment_id)
          AND NOT EXISTS(SELECT 1 FROM local_only x WHERE x.id=j.segment_id)
          AND (j.stage NOT IN ('pending','blocked')
               OR NOT EXISTS(SELECT 1 FROM held x WHERE x.id=j.segment_id))),
    EXISTS(SELECT 1 FROM main.sync_jobs j WHERE (j.stage='superseded' AND j.failure_phase='google_docs_cutover'
    AND j.new_source_id IS NULL))
