create table users (
  id bigint not null auto_increment primary key,
  email varchar(100) not null,
  nickname varchar(30),
  unique key uk_email (email)
);
create table payments (
  id bigint not null auto_increment primary key,
  user_id bigint not null,
  method varchar(20) not null,
  amount int not null
);
