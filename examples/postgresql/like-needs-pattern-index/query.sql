-- A plain index serves LIKE only in a database with the C collation.
-- Create the index with text_pattern_ops instead.
select id from products where name like 'Desk%';
