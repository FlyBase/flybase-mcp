-- Supporting index and derived lookup for reference search and species listing:
-- 1. pub_miniref_trgm pairs with pub_title_trgm (003_cvterm_closure) so search/references.sql
--    (title ILIKE ... OR miniref ILIKE ...) can use a BitmapOr index scan instead of a full pub seq scan.
-- 2. mcp.assembled_organism precomputes the small set of organisms with a non-obsolete golden_path
--    feature so species/list.sql does not scan >130,000 golden_path feature rows per uncached call.
create index if not exists pub_miniref_trgm on public.pub using gin (miniref gin_trgm_ops);

drop table if exists mcp.assembled_organism;
create table mcp.assembled_organism (
  organism_id integer primary key
);
insert into mcp.assembled_organism (organism_id)
select distinct f.organism_id
from public.feature f
join public.cvterm t on t.cvterm_id = f.type_id
where t.name = 'golden_path' and f.is_obsolete = false;
analyze mcp.assembled_organism;

-- 007_grants ran before this table existed, so grant select here the same way.
do $$ begin
  if exists (select 1 from pg_roles where rolname = 'flybase_mcp') then
    execute 'grant select on mcp.assembled_organism to flybase_mcp';
  end if;
end $$;
