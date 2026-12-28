CREATE TABLE categories (
  id int NOT NULL PRIMARY KEY,
  parent_id int,
  name varchar(50) NOT NULL
);
CREATE INDEX idx_parent ON categories (parent_id);
