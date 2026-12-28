create table orders (
  id bigint not null auto_increment primary key,
  user_id bigint not null,
  status varchar(20) not null,
  total int not null,
  created_at datetime not null,
  paid_at datetime,
  key idx_user_created (user_id, created_at)
);
create table payments (
  id bigint not null auto_increment primary key,
  order_id bigint not null,
  method varchar(20) not null,
  amount int not null,
  key idx_order (order_id)
);
