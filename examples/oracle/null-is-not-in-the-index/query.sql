-- paid_at can be NULL, and such rows are missing from its index, so all orders are
-- sorted. Adding `where paid_at is not null` lets the index give the order.
select id from orders order by paid_at fetch first 20 rows only;
