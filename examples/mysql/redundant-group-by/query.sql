-- Each payment belongs to one order, so grouping by the payment changes nothing.
select o.id, max(p.amount)
from orders o
join payments p on p.order_id = o.id
group by p.id
order by o.id desc
limit 20;
