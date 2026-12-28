-- The index lacks shipped orders, and this query does not exclude them.
select id from orders where user_id = 7;
