-- The branch drops the only index that starts with `user_id`.
select id, total from orders where user_id = 7;
