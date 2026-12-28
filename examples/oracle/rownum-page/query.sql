-- The way to page before FETCH FIRST. It ends early only while an index gives the order.
select *
from (
  select o.*, rownum as r
  from (select id, status from orders order by created_at desc) o
  where rownum <= 40
)
where r > 20;
