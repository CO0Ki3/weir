-- The index still exists, but the optimizer must not use it.
select id from orders where user_id = 7;
