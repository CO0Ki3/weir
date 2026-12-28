create table orders (
  id bigint generated always as identity primary key,
  user_id bigint not null,
  status text not null,
  total integer not null,
  created_at timestamptz not null default now(),
  shipped_at timestamptz
);
create index idx_open on orders (user_id) where shipped_at is null;
