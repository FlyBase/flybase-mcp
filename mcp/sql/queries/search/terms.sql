-- $1 raw query, $2 fetch count, $3 offset, $4 query with LIKE wildcards escaped by backslash.
-- Union term-name and synonym-name matches so both branches use their GIN trigram indexes (migration 003).
with ids as (
  select t.cvterm_id
  from cvterm t
  where t.is_obsolete = 0 and t.name ilike ('%' || $4 || '%') escape '\'
  union
  select s.cvterm_id
  from cvtermsynonym s
  where s.name ilike ('%' || $4 || '%') escape '\'
)
select t.name, c.name as cv, d.accession, db.name as db, t.definition,
       case when lower(t.name) = lower($1) then 'exact' else 'substring' end as match_kind
from ids
join cvterm t on t.cvterm_id = ids.cvterm_id
join cv c on c.cv_id = t.cv_id
join dbxref d on d.dbxref_id = t.dbxref_id
join db on db.db_id = d.db_id
where t.is_obsolete = 0
order by (lower(t.name) = lower($1)) desc, length(t.name), t.name, t.cvterm_id
limit $2 offset $3
