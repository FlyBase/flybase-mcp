-- $1 raw query, $2 query with LIKE wildcards escaped, $3 cv names to search or null for all, $4 fetch, $5 whether FBbi/ChEBI are served from the release projection.
-- Union term-name and synonym-name matches so both branches use their GIN trigram indexes (migration 003); exact name first, then shorter names.
with ids as (
  select t.cvterm_id
  from cvterm t
  where t.is_obsolete = 0 and t.name ilike ('%' || $2 || '%') escape '\'
  union
  select s.cvterm_id
  from cvtermsynonym s
  where s.name ilike ('%' || $2 || '%') escape '\'
)
select t.cvterm_id, t.name, c.name as vocabulary, db.name || ':' || d.accession as term_id, t.definition,
  (select string_agg(s.name, '; ' order by s.name) from cvtermsynonym s where s.cvterm_id = t.cvterm_id) as synonyms,
  case when lower(t.name) = lower($1) then 'exact' when lower(t.name) like (lower($2) || '%') escape '\' then 'prefix' else 'substring' end as match_kind
from ids
join cvterm t on t.cvterm_id = ids.cvterm_id
join cv c on c.cv_id = t.cv_id
join dbxref d on d.dbxref_id = t.dbxref_id
join db on db.db_id = d.db_id
where t.is_obsolete = 0 and ($3::text[] is null or c.name = any($3::text[]))
  and (not $5::boolean or lower(db.name) not in ('chebi', 'fbbi'))
order by (lower(t.name) = lower($1)) desc, (lower(t.name) like (lower($2) || '%') escape '\') desc, length(t.name), t.name collate "C", (db.name || ':' || d.accession) collate "C"
limit $4
