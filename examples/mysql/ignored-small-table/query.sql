-- No index on `continent`, but the table holds a fixed list. See weir.toml.
select id, name from countries where continent = 'Europe';

-- `orders` grows, so nothing is said about it there.
select id from orders where note = 'gift';

-- Neither side has an index to start from, and only one of them is small.
select o.id from orders o join countries c on c.name = o.note where c.continent = 'Europe' and o.country_id = 7;
