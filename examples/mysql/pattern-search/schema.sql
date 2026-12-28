create table products (
  id bigint not null auto_increment primary key,
  sku varchar(20) not null,
  name varchar(200) not null,
  key idx_sku (sku),
  key idx_name (name)
);
