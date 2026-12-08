-- Only after resume_ambiguous_guard.sql returns true in the SAME immediate
-- owner transaction. Retain ID, attempt, prior inventory and error unchanged.
UPDATE main.sync_jobs SET stage='processing',failure_phase='finalize_uncertain'
WHERE id=:job AND stage=:stage AND failure_phase IS :phase
  AND NOT (stage='processing' AND failure_phase IS 'finalize_uncertain');
