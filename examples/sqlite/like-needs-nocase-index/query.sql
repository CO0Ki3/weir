-- LIKE ignores case and the index does not. Create it with COLLATE NOCASE,
-- or use GLOB 'Kim*' if the case matters.
select id from users where name like 'Kim%';
