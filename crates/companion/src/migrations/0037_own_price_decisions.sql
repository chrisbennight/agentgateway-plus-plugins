-- Whoever proposed a price may also approve or reject it: no rule needs a second person. These
-- two checks required someone else, on the proposal and on the price version its approval saves.
--
-- Only checks are dropped, so a companion of the previous release still running against this
-- database keeps working: it refuses a proposer's own decision itself.
ALTER TABLE price_proposals DROP CONSTRAINT price_proposals_check;
ALTER TABLE price_versions DROP CONSTRAINT price_versions_approved_by_another;
