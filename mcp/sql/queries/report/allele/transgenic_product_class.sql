-- Join through gene.allele to use gene_allele_idx1 (fbal_id) + allele_transgenic_product_class_idx1 (allele_id).
select c.transgenic_product_class as name, c.so_id
from gene.allele a
join gene.allele_transgenic_product_class c on c.allele_id = a.id
where a.fbal_id = $1
