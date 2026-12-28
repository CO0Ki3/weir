-- One index range cannot serve conditions on two different columns.
select id
from orders
where created_at >= '2026-01-01' or paid_at >= '2026-01-01';
