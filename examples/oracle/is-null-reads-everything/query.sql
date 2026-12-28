-- The index on paid_at does not know the orders that were never paid.
select id from orders where paid_at is null;
