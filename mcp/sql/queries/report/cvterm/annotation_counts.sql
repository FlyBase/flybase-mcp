-- $1 cvterm_id, $2 include descendants. Annotated entities by class: features (by type) through feature_cvterm,
-- alleles through phenotype statements (observable or phenotypic class), disease models through humanhealth_cvterm,
-- gene groups through grp_cvterm, libraries through library_cvterm.
-- Materializing `terms` and probing indexed tables with `= any(array(...))` lets PostgreSQL use B-tree array
-- lookups instead of full Merge Joins on broad subtrees; deduplicating `ph_gts` and `ph_fids` avoids repeated
-- primary-key lookups on `feature`.
with terms as materialized (
  select $1::int as cvterm_id
  union select descendant_id from mcp.cvterm_closure where $2::bool and ancestor_id = $1
),
hits as materialized (
  select distinct fc.feature_id
  from feature_cvterm fc
  where fc.cvterm_id = any(array(select cvterm_id from terms))
),
ph as (
  select p.phenotype_id from phenotype p where p.observable_id = any(array(select cvterm_id from terms))
  union
  select p.phenotype_id from phenotype p where p.cvalue_id = any(array(select cvterm_id from terms))
),
ph_gts as materialized (
  select distinct ps.genotype_id
  from phenstatement ps
  where ps.phenotype_id = any(array(select phenotype_id from ph))
),
ph_fids as materialized (
  select distinct fg.feature_id
  from feature_genotype fg
  where fg.genotype_id = any(array(select genotype_id from ph_gts))
)
select 'feature:' || ft.name as class, count(*)::bigint as n
from hits join feature f on f.feature_id = hits.feature_id and f.is_obsolete = false join cvterm ft on ft.cvterm_id = f.type_id
group by ft.name
union all
select 'allele:phenotype', count(*)::bigint
from ph_fids join feature a on a.feature_id = ph_fids.feature_id and left(a.uniquename, 4) = 'FBal'
union all
select 'disease_model', count(distinct hc.humanhealth_id) from humanhealth_cvterm hc where hc.cvterm_id = any(array(select cvterm_id from terms))
union all
select 'gene_group', count(distinct gc.grp_id) from grp_cvterm gc where gc.cvterm_id = any(array(select cvterm_id from terms))
union all
select 'library', count(distinct lc.library_id) from library_cvterm lc where lc.cvterm_id = any(array(select cvterm_id from terms))
order by n desc
