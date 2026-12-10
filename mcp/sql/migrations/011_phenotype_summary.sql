-- Phenotype lookups for gene, allele, aberration, and balancer reports.
-- Most feature_genotype rows belong to stock genotypes with no phenstatement rows
-- (e.g., background marker alleles can appear in >50,000 stock genotypes with only a
-- few dozen phenstatements). Precomputing the phenotype-bearing (feature_id, genotype_id)
-- pairs and per-gene phenotype summary avoids scanning stock genotypes on default reports.
drop table if exists mcp.gene_phenotype_summary;
drop table if exists mcp.feature_phenotype_genotype;

create table mcp.feature_phenotype_genotype as
select distinct fg.feature_id, g.genotype_id, g.uniquename as genotype_uniquename
from public.feature_genotype fg
join public.genotype g on g.genotype_id = fg.genotype_id and g.uniquename not like 'OBSOLETE%'
where exists (select 1 from public.phenstatement ps where ps.genotype_id = g.genotype_id)
order by fg.feature_id, g.genotype_id;

create unique index feature_phenotype_genotype_pk
  on mcp.feature_phenotype_genotype (feature_id, genotype_id)
  include (genotype_uniquename);
analyze mcp.feature_phenotype_genotype;

create table mcp.gene_phenotype_summary as
with allele_genes as materialized (
  select distinct a.feature_id as allele_id, ar.object_id as gene_id
  from (select distinct feature_id from mcp.feature_phenotype_genotype) f
  join public.feature a on a.feature_id = f.feature_id and a.is_obsolete = false
  join public.feature_relationship ar on ar.subject_id = a.feature_id
  join public.cvterm art on art.cvterm_id = ar.type_id and art.name = 'alleleof'
),
gt_terms as materialized (
  select distinct ps.genotype_id,
         case when obs.name = 'unspecified' then cval.cvterm_id else obs.cvterm_id end as term_id
  from public.phenstatement ps
  join public.phenotype p on p.phenotype_id = ps.phenotype_id
  left join public.cvterm obs on obs.cvterm_id = p.observable_id
  left join public.cvterm cval on cval.cvterm_id = p.cvalue_id
)
select g.uniquename as gene_uniquename,
       t.name as term,
       (select db.name || ':' || d.accession
          from public.dbxref d
          join public.db on db.db_id = d.db_id
         where d.dbxref_id = t.dbxref_id) as term_id,
       count(distinct ag.allele_id)::bigint as allele_count
from mcp.feature_phenotype_genotype fpg
join allele_genes ag on ag.allele_id = fpg.feature_id
join gt_terms gt on gt.genotype_id = fpg.genotype_id
join public.feature g on g.feature_id = ag.gene_id
join public.cvterm t on t.cvterm_id = gt.term_id
where t.name <> 'unspecified'
group by g.uniquename, t.name, t.dbxref_id
order by g.uniquename, allele_count desc, t.name, term_id;

create index gene_phenotype_summary_gene_rank
  on mcp.gene_phenotype_summary (gene_uniquename, allele_count desc, term, term_id);
analyze mcp.gene_phenotype_summary;

-- 007_grants ran before these tables existed, so grant select here the same way.
do $$ begin
  if exists (select 1 from pg_roles where rolname = 'flybase_mcp') then
    execute 'grant select on mcp.feature_phenotype_genotype, mcp.gene_phenotype_summary to flybase_mcp';
  end if;
end $$;
