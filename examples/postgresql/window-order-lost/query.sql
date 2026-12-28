-- Without idx_created, every order is sorted before the first number is given.
select id, row_number() over (order by created_at) as n
from orders
limit 20;
