create table products (
  id bigint generated always as identity primary key,
  sku text not null,
  name text not null
);
create index idx_name on products (name);
