-- Covering index for rnaseq_profile_search so RPKM threshold scans are eligible
-- for Index-Only Scans (once the visibility map is populated by VACUUM/autovacuum)
-- without random heap fetches to read gene_id.
-- Replaces the narrower rnaseq_expression_ds_sample (dataset, sample, value)
-- from 005_rnaseq to avoid storing two overlapping indexes on ~2.7M rows.
-- Run ANALYZE before DROP INDEX so ACCESS EXCLUSIVE is not held across ANALYZE.
create index if not exists rnaseq_expression_ds_sample_cover
  on mcp.rnaseq_expression (dataset, sample, value) include (gene_id);
analyze mcp.rnaseq_expression;
drop index if exists mcp.rnaseq_expression_ds_sample;
