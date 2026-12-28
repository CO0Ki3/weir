-- Users without an order get NULL for `status`, and WHERE drops them again.
select u.id, o.id
from users u
left join orders o on o.user_id = u.id
where u.id = 7 and o.status = 'PAID';
