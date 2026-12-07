WITH mapped(segment,source,revision) AS (
    SELECT sm.segment_id,sm.source_id,sm.revision
      FROM main.source_map sm JOIN main.segments s ON s.id=sm.segment_id
     WHERE s.state!='retired'
    UNION ALL
    SELECT p.segment_id,p.source_id,m.revision FROM main.google_docs_parts p
      JOIN main.google_docs_publications d ON d.segment_id=p.segment_id
      JOIN main.source_map m ON m.segment_id=p.segment_id AND m.revision=d.ready_revision
      JOIN main.segments s ON s.id=p.segment_id
     WHERE s.state!='retired' AND p.part>0 AND p.part<d.part_count AND p.source_id IS NOT NULL
)
SELECT m.segment,m.source,m.revision,p.document_id,o.sha256,r.verified_at
  FROM mapped m
  LEFT JOIN main.google_docs_parts p ON p.source_id=m.source AND p.segment_id=m.segment
  LEFT JOIN main.google_docs_publications d ON d.segment_id=m.segment AND d.ready_revision=m.revision
        AND d.updating=0 AND p.part<d.part_count
  LEFT JOIN main.source_receipts r ON r.source_id=m.source AND r.segment_id=m.segment
        AND r.revision=m.revision AND r.remote_state='ready' AND r.masking_policy=?1
  LEFT JOIN main.outbound_revisions o ON o.segment_id=m.segment AND o.revision=m.revision
        AND o.masking_policy=r.masking_policy AND o.sha256=r.sha256 AND d.segment_id IS NOT NULL
 ORDER BY m.segment,m.revision,m.source,p.document_id
 LIMIT 51
