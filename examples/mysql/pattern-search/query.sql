-- Neither a leading wildcard nor a regular expression can use the index on `name`.
select id from products where name like '%lamp';

select id from products where name regexp '(desk|floor) lamp';
