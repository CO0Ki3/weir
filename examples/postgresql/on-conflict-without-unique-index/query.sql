-- ON CONFLICT needs a unique index on exactly these columns.
insert into users (email) values ('a@example.com')
on conflict (email) do update set nickname = excluded.nickname;
