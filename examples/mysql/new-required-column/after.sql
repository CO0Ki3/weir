create table orders (
  id bigint not null auto_increment primary key,
  user_id bigint not null,
  status varchar(20) not null,
  total int not null,
  created_at datetime not null,
  paid_at datetime,
  currency char(3) not null,
  key idx_user_created (user_id, created_at)
);
