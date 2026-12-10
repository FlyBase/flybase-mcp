-- $1 feature_ids. Compute both references and pubmed_ids from a single mcp.feature_publications pass.
with fpubs as materialized (
  select f.uniquename as id, p.pub_id, p.uniquename as ref_id
  from feature f
  cross join lateral mcp.feature_publications(f.feature_id, f.uniquename like 'FBgn%') refs
  join pub p on p.pub_id = refs.pub_id
  where f.feature_id = any($1::integer[]) and f.is_obsolete = false
)
select 'references'::text as field, id,
       array_to_string((array_agg(distinct ref_id order by ref_id))[1:50], '|') as value,
       count(distinct ref_id) as n
from fpubs
group by id
union all
select 'pubmed_ids'::text as field, fp.id,
       array_to_string((array_agg(distinct d.accession order by d.accession))[1:50], '|') as value,
       count(distinct d.accession) as n
from fpubs fp
join pub_dbxref pd on pd.pub_id = fp.pub_id
join dbxref d on d.dbxref_id = pd.dbxref_id
join db on db.db_id = d.db_id and lower(db.name) = 'pubmed'
group by fp.id
