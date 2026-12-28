CREATE TABLE categories (
  id int NOT NULL PRIMARY KEY,
  parent_id int,
  name varchar(50) NOT NULL,
  KEY idx_parent (parent_id)
);
