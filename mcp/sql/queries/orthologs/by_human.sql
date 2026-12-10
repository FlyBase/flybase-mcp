-- $1 FBog of a human gene, $2 minimum score or null, $3 best matches only. Drosophila melanogaster genes it is
-- orthologous to, with the DIOPT detail block; score, filtering, and ordering as in by_gene.sql.
-- The HGNC accession comes from gene_human_orthologv2 (99.6% of pairs) and falls back to feature_dbxref at most once
-- only when hv.accession is null (avoiding ~650 dbxref lookups per human feature on the common path).
with raw_pairs as materialized (
  select h.feature_id as h_feature_id,
    g.uniquename as gene_id, g.name as symbol, fr.value as detail,
    hv.accession as hv_accession, hv.diopt_score as hv_score
  from feature h join feature_relationship fr on fr.subject_id = h.feature_id
  join cvterm rt on rt.cvterm_id = fr.type_id and rt.name = 'orthologous_to'
  join feature g on g.feature_id = fr.object_id and g.is_obsolete = false
  join organism o on o.organism_id = g.organism_id and o.abbreviation = 'Dmel'
  left join dataclass_relationship.gene_human_orthologv2 hv on hv.gene_id = g.uniquename and hv.ortholog_id = h.uniquename
  where h.uniquename = $1
), hgnc_fallback as (
  select d.accession
  from (select distinct h_feature_id from raw_pairs where hv_accession is null) need
  join feature_dbxref fd on fd.feature_id = need.h_feature_id and fd.is_current
  join dbxref d on d.dbxref_id = fd.dbxref_id join db on db.db_id = d.db_id and db.name = 'HGNC'
  order by d.accession limit 1
), pairs as (
  select rp.gene_id, rp.symbol, rp.detail,
    coalesce(dio.score, rp.hv_score,
             array_length(string_to_array(substring(rp.detail from 'diopt methods:\t([^\n]*)'), ','), 1)) as score,
    dio.omim_phenotypes,
    (rp.detail ~* 'diopt best_score:[ \t]*yes' or rp.detail ~* 'diopt best_score_rev:[ \t]*yes') as best
  from raw_pairs rp
  left join mcp.diopt_orthologs dio
    on dio.dmel_gene_id = rp.gene_id
   and dio.hgnc_id = 'HGNC:' || coalesce(rp.hv_accession, (select accession from hgnc_fallback))
)
select gene_id, symbol, detail, score, omim_phenotypes
from pairs
where ($2::int is null or score >= $2::int) and (not $3::bool or best)
order by score desc nulls last, symbol, gene_id limit 1001
