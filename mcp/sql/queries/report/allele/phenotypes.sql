-- $1 feature identifier, $2 fetch, $3 offset.
-- Uses mcp.feature_phenotype_genotype (migration 011_phenotype_summary) to skip stock-only genotypes.
with gts as (
  select distinct fpg.genotype_id, fpg.genotype_uniquename as uniquename
  from feature a
  join mcp.feature_phenotype_genotype fpg on fpg.feature_id = a.feature_id
  where a.uniquename = $1
), statements as (
  select gts.genotype_id, gts.uniquename as genotype, p.phenotype_id, ps.phenstatement_id as statement_id,
    coalesce(nullif(obs.name, 'unspecified'), cval.name) as phenotype,
    case when obs.name is not null and obs.name <> 'unspecified' then obs.dbxref_id else cval.dbxref_id end as term_dbxref_id,
    nullif(e.uniquename, 'unspecified') as condition, pub.uniquename as reference, pub.miniref
  from gts join phenstatement ps on ps.genotype_id = gts.genotype_id
  join phenotype p on p.phenotype_id = ps.phenotype_id
  left join cvterm obs on obs.cvterm_id = p.observable_id
  left join cvterm cval on cval.cvterm_id = p.cvalue_id
  join pub on pub.pub_id = ps.pub_id
  left join environment e using (environment_id)
  order by phenotype, genotype, ps.phenstatement_id
  limit $2 offset $3
)
select s.genotype, s.phenotype, db.name || ':' || x.accession as term_id,
  qualifiers.names as qualifiers, coalesce(qualifiers.terms, '[]'::jsonb) as qualifier_terms,
  array(
    select distinct f.uniquename
    from feature_genotype fg join feature f using (feature_id)
    where fg.genotype_id = s.genotype_id
    order by f.uniquename
  ) as genotype_feature_ids,
  s.condition, s.reference, s.miniref
from statements s
left join dbxref x on x.dbxref_id = s.term_dbxref_id
left join db using (db_id)
left join lateral (
  select string_agg(ct.name, '; ' order by pc.rank, pc.phenotype_cvterm_id) as names,
    jsonb_agg(jsonb_build_object('id', d.name || ':' || q.accession, 'name', ct.name)
              order by pc.rank, pc.phenotype_cvterm_id) as terms
  from phenotype_cvterm pc join cvterm ct using (cvterm_id)
  left join dbxref q using (dbxref_id)
  left join db d using (db_id)
  where pc.phenotype_id = s.phenotype_id
) qualifiers on true
order by s.phenotype, s.genotype, s.statement_id
