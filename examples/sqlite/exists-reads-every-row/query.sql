-- Other databases start with the user and look up the orders. SQLite asks for
-- every order whether its user matches. A join avoids that.
select id
from orders
where exists (
  select 1 from users where users.id = orders.user_id and users.email = 'a@example.com'
) and status = 'PAID';
