-- A CTE that is used twice is computed once, without the condition on `user_id`.
with recent as (
  select * from orders where total > 100
)
select a.id, b.id
from recent a
join recent b on b.id = a.id
where a.user_id = 7;
