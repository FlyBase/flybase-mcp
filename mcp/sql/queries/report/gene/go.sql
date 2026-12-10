-- $1 gene uniquename, $2 full (include negated annotations and reference_id).
select c.name as aspect, d.accession, t.name as term, fc.is_not,
  case when $2::boolean then (select pub.uniquename from pub where pub.pub_id = fc.pub_id) end as reference_id,
  props.evidence,
  coalesce(props.evidence_items, '{}'::text[]) as evidence_items,
  props.qualifier,
  coalesce(props.is_experimental, false) as is_experimental
from feature f
join feature_cvterm fc on fc.feature_id = f.feature_id and ($2::boolean or not fc.is_not)
join cvterm t on t.cvterm_id = fc.cvterm_id
join cv c on c.cv_id = t.cv_id and c.name in ('biological_process','molecular_function','cellular_component')
join dbxref d on d.dbxref_id = t.dbxref_id
left join lateral (
  select
    string_agg(p.value, '; ' order by p.rank, p.feature_cvtermprop_id) filter (where pt.name = 'evidence_code') as evidence,
    array_agg(p.value order by p.rank, p.feature_cvtermprop_id) filter (where pt.name = 'evidence_code') as evidence_items,
    string_agg(pt.name, '; ' order by p.rank, p.feature_cvtermprop_id) filter (where pt.name in ('enables','involved_in','located_in','part_of','contributes_to','colocalizes_with','acts_upstream_of','acts_upstream_of_positive_effect','acts_upstream_of_negative_effect','is_active_in')) as qualifier,
    bool_or(pt.name = 'evidence_code' and p.value ~* '^inferred from (mutant phenotype|direct assay|physical interaction|genetic interaction|expression pattern|experiment|high throughput)') as is_experimental
  from feature_cvtermprop p
  join cvterm pt on pt.cvterm_id = p.type_id
  where p.feature_cvterm_id = fc.feature_cvterm_id
) props on true
where f.uniquename = $1
order by c.name, is_experimental desc, t.name, fc.feature_cvterm_id
limit 1000
