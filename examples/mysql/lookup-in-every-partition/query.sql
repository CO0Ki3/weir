-- Each partition has an index of its own, and nothing says where payment 7 is.
select amount from payments where id = 7;

-- The date leaves one partition.
select amount from payments where id = 7 and paid_on = '2026-03-01';
