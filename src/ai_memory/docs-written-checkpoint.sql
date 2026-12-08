SELECT p.written_hash,p.indexed_hash,receipt.value,journal.value,docs.value,notebook.value
  FROM main.google_docs_parts p JOIN main.segments s ON s.id=p.segment_id
  JOIN main.google_docs_publications d ON d.segment_id=s.id AND d.updating=1
  JOIN main.sync_jobs j ON j.segment_id=s.id AND j.revision=s.revision
  JOIN main.outbound_revisions o ON o.segment_id=s.id AND o.revision=s.revision
  JOIN main.source_receipts prior ON prior.source_id=p.source_id AND prior.segment_id=s.id
  JOIN main.settings docs ON docs.key='docs_web_session'
  JOIN main.settings notebook ON notebook.key='notebook_id'
  LEFT JOIN main.checkpoints receipt ON receipt.key='docs-receipt:'||p.document_id
  JOIN main.checkpoints journal ON journal.key='docs-web:'||p.document_id
 WHERE p.segment_id=?1 AND s.revision=?2 AND j.id=?3 AND j.title=?4 AND o.sha256=?5
   AND p.part=?6 AND p.document_id=?7 AND p.source_id=?8
   AND o.masking_policy=?9 AND prior.masking_policy=?9 AND prior.remote_state='ready'
   AND s.state IN ('open','sealed') AND j.stage IN ('pending','blocked') AND j.new_source_id IS NULL
   AND p.creating=0 AND p.linking=0
   AND NOT EXISTS(SELECT 1 FROM main.settings WHERE key='cold_archive_plan')
   AND NOT EXISTS(SELECT 1 FROM main.segment_messages sm
       JOIN main.messages m ON m.id=sm.message_id JOIN main.conversations ch ON ch.id=m.conversation_id
       WHERE sm.segment_id=s.id AND ch.platform='chatgpt' AND substr(ch.external_id,1,4)='dot:')
