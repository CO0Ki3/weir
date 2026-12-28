-- `total` is NOT NULL and has no default.
insert into orders (user_id, status, created_at) values (1, 'PENDING', now());
