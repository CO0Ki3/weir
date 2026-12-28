-- Paging from before OFFSET existed. The condition on n ends the read early, but
-- only while an index gives the order.
select id, status
from (
  select id, status, row_number() over (order by created_at) as n
  from orders
) as page
where n > 20 and n <= 40;
