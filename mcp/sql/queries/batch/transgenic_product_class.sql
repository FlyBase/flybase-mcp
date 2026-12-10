-- Join through gene.allele to use gene_allele_idx1 (fbal_id) + allele_transgenic_product_class_idx1 (allele_id).
select a.fbal_id as id, array_to_string((array_agg(distinct c.transgenic_product_class order by c.transgenic_product_class))[1:50], '|') as value, count(distinct c.transgenic_product_class) as n
from gene.allele a
join gene.allele_transgenic_product_class c on c.allele_id = a.id
where a.fbal_id = any($1::text[])
group by a.fbal_id
