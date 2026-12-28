-- MySQL converts every `sku` to a number before comparing. Quote the value.
select id from products where sku = 1234;
