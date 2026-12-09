-- $1 text[] of symbols, names, synonyms, or stock numbers, $2 species or null.
-- Matches current symbols/full names/stock numbers (case-insensitive) plus exact-case non-current synonyms
-- in the name index so case-sensitive Drosophila synonyms (e.g. `err` -> erratic) are not shadowed by
-- case-insensitive current symbols (e.g. `ERR`). $3 is the overflow-checked candidate row limit.
select x.input, n.entity_id, n.species, n.name as matched, n.name_kind, n.is_current, f.name as current_symbol
from unnest($1::text[]) x(input)
join mcp.name_index n on lower(n.name) = lower(x.input)
  and (n.is_current or n.name = x.input)
  and n.name_kind in ('symbol', 'fullname', 'stock_number')
left join feature f on f.uniquename = n.entity_id
where $2::text is null or n.species = $2
order by x.input, (n.species = 'Dmel') desc, (n.data_class = 'gene') desc, n.is_current desc, (n.name_kind = 'symbol') desc, n.entity_id, n.name_kind, n.name
limit $3
