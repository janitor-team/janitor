-- Repair last_run and change_set rows left stale by the run and
-- new_result_branch triggers before they refreshed last_run first.
-- Apply once to an existing database, after loading those triggers from
-- schema/state.sql.
BEGIN;

-- Point last_unabsorbed_run_id at runs whose branches came in after the run.
SELECT count(*) AS last_runs_refreshed
  FROM (SELECT DISTINCT codebase, campaign FROM run) AS runs,
  LATERAL refresh_last_run(runs.codebase, runs.campaign);

-- Reopen change sets marked done while a branch is still unpublished.
UPDATE change_set SET state = 'publishing'
  WHERE state = 'done'
    AND EXISTS (SELECT FROM change_set_unpublished WHERE change_set = change_set.id);

-- Move the others on, e.g. out of working once every candidate succeeded.
SELECT state, count(*)
  FROM (SELECT refresh_change_set_state(id) AS state FROM change_set WHERE state != 'done') AS refreshed
  GROUP BY state ORDER BY state;

COMMIT;
