-- Pull request opened for an approved proposal (ProposalPrOpened).
ALTER TABLE proposals_view ADD COLUMN pr_url TEXT, ADD COLUMN pr_number BIGINT;
