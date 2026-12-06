WITH recovery AS (
               SELECT p.segment_id,p.part,p.document_id,p.creating,p.linking,
                   CASE
                     WHEN j.key IS NULL THEN NULL
                     WHEN NOT json_valid(j.value) THEN 'journal_unreadable'
                     WHEN json_type(j.value)!='object' OR json_type(j.value,'$.text') IS NOT 'text'
                         THEN 'journal_unreadable'
                     WHEN json_type(j.value,'$.pending') IS NOT NULL THEN
                         CASE WHEN json_type(j.value,'$.pending')='object'
                                   AND json_type(j.value,'$.pending.id')='text'
                                   AND json_type(j.value,'$.pending.text')='text'
                                   AND json_type(j.value,'$.repair') IS NULL
                              THEN 'write_unconfirmed' ELSE 'journal_unreadable' END
                     WHEN json_type(j.value,'$.repair') IS NOT NULL THEN
                         CASE WHEN json_type(j.value,'$.repair')='true'
                              THEN 'repair_unconfirmed' ELSE 'journal_unreadable' END
                   END AS journal_state,
                   (SELECT j.failure_phase FROM sync_jobs j WHERE j.segment_id=p.segment_id
                    AND j.error='docs_web_reconciliation_required'
                    AND j.stage NOT IN ('done','superseded','missing')
                    ORDER BY j.id DESC LIMIT 1) AS last_reconciliation_observation
               FROM google_docs_parts p JOIN segments s ON s.id=p.segment_id
               LEFT JOIN checkpoints j ON j.key='docs-web:' || p.document_id
               WHERE s.state!='retired' AND (? IS NULL OR p.segment_id=?)
           )
           SELECT * FROM recovery WHERE creating=1 OR linking=1 OR journal_state IS NOT NULL
           ORDER BY segment_id,part LIMIT 4097
