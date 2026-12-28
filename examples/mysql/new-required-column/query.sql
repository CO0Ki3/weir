-- The version of the application that is still running does not know `currency`.
insert into orders (user_id, status, total, created_at) values (1, 'PENDING', 5000, now());
