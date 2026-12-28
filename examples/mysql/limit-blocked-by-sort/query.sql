-- The sort keys come from two tables, and one index cannot cover both.
select o.id, u.email
from orders o
join users u on u.id = o.user_id
order by u.email, o.created_at desc
limit 20;
