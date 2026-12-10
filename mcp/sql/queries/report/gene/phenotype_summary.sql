-- $1 gene uniquename, $2 fetch limit.
-- Backed by mcp.gene_phenotype_summary (migration 011_phenotype_summary).
select term, term_id, allele_count
from mcp.gene_phenotype_summary
where gene_uniquename = $1
order by allele_count desc, term, term_id
limit $2
