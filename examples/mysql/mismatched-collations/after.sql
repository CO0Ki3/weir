create table users (
  id bigint not null auto_increment primary key,
  email varchar(100) not null,
  nickname varchar(30),
  unique key uk_email (email)
);
create table invitations (
  id bigint not null auto_increment primary key,
  email varchar(100) collate utf8mb4_general_ci not null,
  key idx_email (email)
);
