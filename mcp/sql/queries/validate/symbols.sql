-- $1 text[] of symbols, names, synonyms, nicknames, or stock numbers, $2 species or null.
-- Matches current and historical symbols, full names, nicknames, synonyms, and stock numbers
-- in the name index so exact-case synonyms (e.g. `err` -> erratic) and wrong-case fallback
-- synonyms (e.g. `RUT` -> Adcy1) are ranked by Rust `name_tier`. $3 is the overflow-checked candidate row limit.
-- Cap candidates before the lateral feature lookup so large pages never probe feature for excess rows.
with bounded as (
  select x.input, n.entity_id, n.data_class, n.species, n.name as matched, n.name_kind, n.is_current
  from unnest($1::text[]) x(input)
  join mcp.name_index n on lower(n.name) = lower(x.input)
    and n.name_kind in ('symbol', 'fullname', 'nickname', 'synonym', 'stock_number')
  where $2::text is null or n.species = $2
  order by x.input, (n.species = 'Dmel') desc, (n.data_class = 'gene') desc, n.is_current desc, (n.name = x.input) desc, (n.name_kind = 'symbol') desc, n.entity_id, n.name_kind, n.name
  limit $3
)
select b.input, b.entity_id, b.species, b.matched, b.name_kind, b.is_current, f.name as current_symbol
from bounded b
left join lateral (
  select f2.name
  from feature f2
  join organism o2 using (organism_id)
  where f2.uniquename = b.entity_id and not f2.is_obsolete
  order by (o2.genus = 'Computational') asc nulls last, f2.is_analysis asc nulls last, f2.feature_id
  limit 1
) f on true
order by b.input, (b.species = 'Dmel') desc, (b.data_class = 'gene') desc, b.is_current desc, (b.matched = b.input) desc, (b.name_kind = 'symbol') desc, b.entity_id, b.name_kind, b.matched
