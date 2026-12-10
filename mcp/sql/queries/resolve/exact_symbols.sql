-- $1 text[] of exact symbols/names/synonyms/annotation IDs, $2 species or null, $3 data_classes text[] or null.
-- Indexed lookup against mcp.name_index (current and historical symbols, full names, nicknames, and synonyms)
-- unioned with current FlyBase Annotation IDs (CG/CR/GA) for annotation-shaped inputs, with species and class
-- filters applied before ordering so competing matches are never dropped.
with raw_matches as (
  select x.input, n.entity_id, n.data_class, n.species, n.name as matched, n.name_kind, n.is_current, f.name as current_symbol
  from unnest($1::text[]) x(input)
  join mcp.name_index n on lower(n.name) = lower(x.input)
    and n.name_kind in ('symbol', 'fullname', 'nickname', 'synonym')
  left join lateral (
    select f2.name
    from feature f2
    join organism o2 using (organism_id)
    where f2.uniquename = n.entity_id and not f2.is_obsolete
    order by (o2.genus = 'Computational') asc nulls last, f2.is_analysis asc nulls last, f2.feature_id
    limit 1
  ) f on true
  where (
      $2::text is null
      or n.species = $2
      or (n.species is null and n.data_class <> 'gene')
      or ($2 = 'Dmel' and n.data_class = 'disease_model' and $3::text[] is not null and 'disease_model' = any($3::text[]))
    )
    and ($3::text[] is null or n.data_class = any($3::text[]))
  union all
  (
    select distinct on (x.input, f.uniquename)
      x.input,
      f.uniquename as entity_id,
      case left(f.uniquename, 4)
        when 'FBgn' then 'gene'
        when 'FBtr' then 'transcript'
        when 'FBpp' then 'polypeptide'
        else 'gene'
      end as data_class,
      canonical.species,
      d.accession as matched,
      'annotation_id'::text as name_kind,
      true as is_current,
      canonical.name as current_symbol
    from unnest($1::text[]) x(input)
    join db on db.name = 'FlyBase Annotation IDs'
    join dbxref d on d.db_id = db.db_id and d.accession = upper(x.input)
    join feature_dbxref fd on fd.dbxref_id = d.dbxref_id and fd.is_current = true
    join feature f on f.feature_id = fd.feature_id
      and f.is_obsolete = false
      and left(f.uniquename, 4) in ('FBgn', 'FBtr', 'FBpp')
    join organism o on o.organism_id = f.organism_id
    join lateral (
      select f2.name, o2.abbreviation as species
      from feature f2
      join organism o2 using (organism_id)
      where f2.uniquename = f.uniquename and not f2.is_obsolete
      order by (o2.genus = 'Computational') asc nulls last, f2.is_analysis asc nulls last, f2.feature_id
      limit 1
    ) canonical on true
    where x.input ~* '^(CG|CR|GA)[0-9]+(-[RP][A-Z]+)?$'
      and ($2::text is null or canonical.species = $2)
      and (
        $3::text[] is null
        or (case left(f.uniquename, 4)
              when 'FBgn' then 'gene'
              when 'FBtr' then 'transcript'
              when 'FBpp' then 'polypeptide'
              else 'gene'
            end) = any($3::text[])
      )
    order by x.input, f.uniquename, (o.genus = 'Computational') asc nulls last, f.is_analysis asc nulls last, f.feature_id
  )
)
select input, entity_id, data_class, species, matched, name_kind, is_current, current_symbol
from raw_matches
order by input,
  (species = 'Dmel') desc,
  is_current desc,
  (name_kind = 'annotation_id') desc,
  (name_kind = 'symbol') desc,
  (matched = input) desc,
  (data_class = 'gene') desc,
  entity_id,
  name_kind,
  matched
