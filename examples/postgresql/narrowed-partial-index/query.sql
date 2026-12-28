-- The new index is smaller, but this query also wants orders that are not open.
select id from orders where user_id = 7;
