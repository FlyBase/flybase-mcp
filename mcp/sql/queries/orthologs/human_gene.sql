-- $1 a human gene symbol (NOTCH1) or HGNC accession (7881, from "HGNC:7881"). The Hsap ortholog features that match.
-- Human transgene records can carry the same organism, symbol and HGNC cross-reference.
-- Two indexed branches unioned: an OR across symbol and dbxref defeats both indexes and scans all 22k+ Hsap FBog rows.
-- `name_index` is unqualified so pooled sessions resolve `mcp.name_index` via search_path while temp-table tests can shadow it.
select f.uniquename, f.name as symbol
from name_index n
join feature f on f.uniquename = n.entity_id
  and f.is_obsolete = false
  and f.uniquename like 'FBog%'
  and lower(f.name) = lower('Hsap\' || $1)
where n.data_class = 'ortholog'
  and n.species = 'Hsap'
  and n.is_current = true
  and n.name_kind = 'symbol'
  and lower(n.name) = lower('Hsap\' || $1)
union
select f.uniquename, f.name as symbol
from db
join dbxref d on d.db_id = db.db_id and db.name = 'HGNC' and d.accession = $1
join feature_dbxref fd on fd.dbxref_id = d.dbxref_id and fd.is_current = true
join feature f on f.feature_id = fd.feature_id and f.is_obsolete = false and f.uniquename like 'FBog%'
join organism o on o.organism_id = f.organism_id and o.abbreviation = 'Hsap'
order by uniquename limit 10
