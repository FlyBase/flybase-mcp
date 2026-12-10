-- $1 external input IDs. $2 valid FlyBase ID pattern. $3 overflow-checked candidate row limit.
-- HGNC prefixes match only HGNC. Discard internal Chado identifiers before counting candidates.
with inputs as (
  select input, lower(left(input, 5) collate "C") = 'hgnc:' as hgnc
  from unnest($1::text[]) x(input)
),
candidates as (
  select distinct x.input, db.name as db, f.uniquename
  from inputs x
  join dbxref d on d.accession = case
    when x.hgnc then substr(x.input, 6)
    when x.input ~* '^(CG|CR|GA)[0-9]+(-[RP][A-Z]+)?$' then upper(x.input)
    else x.input
  end
  join db on db.db_id = d.db_id and db.name in ('FlyBase Annotation IDs', 'UniProt/Swiss-Prot', 'UniProt/TrEMBL', 'UniProt/GCRP', 'GB', 'GB_protein', 'REFSEQ', 'EntrezGene', 'HGNC')
  join feature_dbxref fd on fd.dbxref_id = d.dbxref_id and fd.is_current
  join feature f on f.feature_id = fd.feature_id and f.is_obsolete = false
  where (db.name = 'HGNC') = x.hgnc and f.uniquename collate "C" ~ $2
),
bounded as (
  -- Genes first when a UniProt accession also tags polypeptides.
  select * from candidates
  order by input, (left(uniquename, 4) = 'FBgn') desc, db, uniquename
  limit $3
)
select b.input, b.db, b.uniquename, canonical.name as symbol
from bounded b
join lateral (
  -- The same owning feature as resolve/id_status, including when only a projection carries the accession.
  select f.name from feature f join organism o using (organism_id)
  where f.uniquename = b.uniquename and not f.is_obsolete
  order by (o.genus = 'Computational') asc nulls last, f.is_analysis asc nulls last, f.feature_id
  limit 1
) canonical on true
order by b.input, (left(b.uniquename, 4) = 'FBgn') desc, b.db, b.uniquename
