-- $1 raw query, $2 species or null, $3 data_class or null, $4 query with LIKE wildcards escaped by backslash.
-- The alnum guard skips the trigram test for queries with no trigrams (it cannot match, and forces a seq scan).
-- Resolve current_symbol from feature after LIMIT 200 so broad prefix/trigram matches do not probe feature for discarded rows.
-- Order with Dmel preference and entity_id tie-break before LIMIT 200 so exact-tie populations keep preferred rows deterministically.
with top as (
  select n.entity_id, n.data_class, n.species, n.name, n.name_kind, n.is_current,
         similarity(n.name, $1) as sim,
         (lower(n.name) = lower($1)) as is_exact,
         (n.species = 'Dmel') is true as is_dmel
  from mcp.name_index n
  where (lower(n.name) = lower($1) or (n.name % $1 and $1 ~ '[[:alnum:]]') or lower(n.name) like (lower($4) || '%') escape '\')
    and ($2::text is null or n.species = $2)
    and ($3::text is null or n.data_class = $3)
  order by is_exact desc, n.is_current desc, sim desc, is_dmel desc, n.entity_id
  limit 200
)
select top.entity_id, top.data_class, top.species, top.name, top.name_kind, top.is_current,
       f.name as current_symbol, top.sim
from top
left join lateral (
  select f.name
  from feature f
  where f.uniquename = top.entity_id
  order by f.is_obsolete, f.is_analysis, f.feature_id
  limit 1
) f on true
order by top.is_exact desc, top.is_current desc, top.sim desc, top.is_dmel desc, top.entity_id
