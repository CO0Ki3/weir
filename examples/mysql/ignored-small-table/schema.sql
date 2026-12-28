create table countries (
  id int not null primary key,
  name varchar(100) not null,
  continent varchar(20) not null
);
create table orders (
  id bigint not null primary key,
  country_id int not null,
  note varchar(200) not null
);
