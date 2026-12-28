-- The index has this order, but window functions always sort. Number the rows in
-- the application, or around a subquery with the LIMIT.
select id, row_number() over (order by created_at) as n
from orders
order by created_at
limit 20;
