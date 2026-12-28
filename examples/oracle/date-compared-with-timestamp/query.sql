-- Drivers for Java send a timestamp for a date with a time. The column is then
-- converted for every row. Cast the value to DATE instead.
select id from orders where created_at >= timestamp '2026-01-01 00:00:00';
