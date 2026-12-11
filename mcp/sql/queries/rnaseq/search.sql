-- $1 dataset, $2 samples text[], $3 ops text[], $4 values real[], $5 limit bigint, $6 offset bigint.
-- Merge bounds per sample so each sample executes an indexable B-tree range scan on
-- rnaseq_expression_ds_sample_cover (eligible for Index-Only Scans once vacuumed), track matched
-- samples with a duplicate-safe bitmask (`MAX_CONDITIONS = 10` fits easily in bigint) so PostgreSQL
-- can HashAggregate without sorting, reuse matched_rows to build page values without re-scanning
-- mcp.rnaseq_expression, and look up gene symbols from feature only for the returned page.
with raw_cond as (
  select c.sample, c.op, c.v, c.n
  from unnest($2::text[], $3::text[], $4::real[]) with ordinality as c(sample, op, v, n)
),
sample_cond as (
  select sample,
         coalesce(max(v) filter (where op in ('gte', 'gt', 'eq')), '-infinity'::real) as lo,
         coalesce(min(v) filter (where op in ('lte', 'lt', 'eq')), 'infinity'::real) as hi,
         max(v) filter (where op = 'gt') as gt_v,
         min(v) filter (where op = 'lt') as lt_v,
         bool_or(n = 1) as is_first,
         (1::bigint << (row_number() over (order by sample) - 1)::int) as bit
  from raw_cond
  group by sample
),
matched_rows as materialized (
  select e.gene_id, e.sample, e.value, sc.is_first, sc.bit
  from sample_cond sc
  join mcp.rnaseq_expression e
    on e.dataset = $1
   and e.sample = sc.sample
   and e.value >= sc.lo
   and e.value <= sc.hi
  where sc.lo <= sc.hi
    and (sc.gt_v is null or e.value > sc.gt_v)
    and (sc.lt_v is null or e.value < sc.lt_v)
),
hits as (
  select gene_id,
         max(value) filter (where is_first) as first_value
  from matched_rows
  group by gene_id
  having bit_or(bit) = (select sum(bit)::bigint from sample_cond)
),
page as (
  select h.gene_id, h.first_value
  from hits h
  order by h.first_value desc, h.gene_id
  limit $5 offset $6
),
page_values as materialized (
  select mr.gene_id, json_object_agg(mr.sample, mr.value order by mr.sample)::text as values
  from matched_rows mr
  join page p on p.gene_id = mr.gene_id
  group by mr.gene_id
)
-- One row per page gene, or a single all-null row when the page is empty, so total is always present.
select p.gene_id, f.name as symbol, pv.values,
       (select count(*) from hits) as total
from (select 1) as one
left join page p on true
left join page_values pv on pv.gene_id = p.gene_id
left join lateral (
  select f2.name
  from feature f2
  join organism o2 using (organism_id)
  where f2.uniquename = p.gene_id and not f2.is_obsolete
  order by (o2.genus = 'Computational') asc nulls last, f2.is_analysis asc nulls last, f2.feature_id
  limit 1
) f on true
order by p.first_value desc nulls last, p.gene_id
