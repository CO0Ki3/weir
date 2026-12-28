-- MySQL stops at the fifth distinct row. MariaDB reads both sides first.
-- UNION ALL stops early on both.
select user_id from orders
union
select id from orders
limit 5;
