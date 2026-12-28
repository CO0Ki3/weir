-- The index holds `created_at`, not `date(created_at)`.
select id from orders where date(created_at) = '2026-01-01';
