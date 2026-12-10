-- $1 FBgn or FBal. Split-system combinations (FBco) built from alleles of the gene (or from the allele), with their stock counts.
-- Split into gene and allele branches so both use their indexes instead of scanning every split-system component.
with combos as (
  select c.fbco_id as id, c.symbol, c.stocks_count
  from feature g
  join gene.allele a on a.gene_id = g.feature_id
  join gene.split_system_combination_component_allele ca on ca.allele_id = a.id
  join gene.split_system_combination c on c.id = ca.split_system_combination_id
  where g.uniquename = $1
  union
  select c.fbco_id as id, c.symbol, c.stocks_count
  from gene.allele a
  join feature g on g.feature_id = a.gene_id
  join gene.split_system_combination_component_allele ca on ca.allele_id = a.id
  join gene.split_system_combination c on c.id = ca.split_system_combination_id
  where a.fbal_id = $1
)
select id, symbol, stocks_count, count(*) over() as total_combos
from combos
order by id limit 200
