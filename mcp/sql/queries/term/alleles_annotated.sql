-- $1 cvterm_id, $2 include descendants, $3 species or null, $4 fetch, $5 offset. `hits` = 200001 means the cap was reached and the tool refuses.
-- Alleles annotated to the term (or its descendants) through feature_cvterm (Disease Ontology models), with qualifiers, evidence, and reference count.
-- Materialized `matched` with `= any(array(...))`, LATERAL feature PK probe before the 200,001-row cap, and
-- post-page qualifier/evidence lookup via `array_agg(feature_cvterm_id)` to avoid rescanning `hits`.
with terms as materialized (select $1::int as cvterm_id union select descendant_id from mcp.cvterm_closure where $2::bool and ancestor_id = $1),
matched as materialized (
  select fc.feature_cvterm_id, fc.feature_id, fc.cvterm_id, fc.pub_id
  from feature_cvterm fc
  where fc.cvterm_id = any(array(select cvterm_id from terms)) and fc.is_not = false),
hits as materialized (
  select m.feature_cvterm_id, m.feature_id, m.cvterm_id, m.pub_id, f.uniquename, f.name, f.species
  from matched m cross join lateral (
    select f.uniquename, f.name, o.abbreviation as species from feature f join organism o on o.organism_id = f.organism_id
    where f.feature_id = m.feature_id and f.is_obsolete = false and left(f.uniquename, 4) = 'FBal' and ($3::text is null or o.abbreviation = $3) limit 1) f
  limit 200001),
hit_total as materialized (select count(*)::bigint as n from hits),
page as (
  select a.uniquename as id, (select n from hit_total) as hits, a.name as symbol, a.species,
    count(distinct a.pub_id) as reference_count, count(distinct a.cvterm_id) as terms,
    array_agg(a.feature_cvterm_id) as fc_ids
  from hits a
  group by a.feature_id, a.uniquename, a.name, a.species
  order by reference_count desc, a.name limit $4 offset $5),
decorated as (
  select p.id, p.hits, p.symbol, p.species, p.reference_count, p.terms,
    props.qualifiers, props.evidence
  from page p
  left join lateral (
    select
      string_agg(distinct prop.value, '; ') filter (where pt.name = 'qualifier') as qualifiers,
      string_agg(distinct prop.value, '; ') filter (where pt.name = 'evidence_code') as evidence
    from feature_cvtermprop prop
    join cvterm pt on pt.cvterm_id = prop.type_id
    where prop.feature_cvterm_id = any(p.fc_ids)
      and pt.name in ('qualifier', 'evidence_code')
  ) props on true
)
select * from (
  select * from decorated
  union all select null, (select n from hit_total), null, null, null, null, null, null where not exists (select 1 from page)
) out
order by reference_count desc nulls last, symbol
