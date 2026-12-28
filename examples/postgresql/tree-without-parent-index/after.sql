CREATE TABLE categories (
  id int PRIMARY KEY,
  parent_id int,
  name varchar(50) NOT NULL
);
