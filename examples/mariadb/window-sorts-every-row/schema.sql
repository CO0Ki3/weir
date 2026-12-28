CREATE TABLE orders (
  id int NOT NULL PRIMARY KEY,
  user_id int NOT NULL,
  status varchar(20) NOT NULL,
  created_at datetime NOT NULL,
  KEY idx_user_created (user_id, created_at),
  KEY idx_created (created_at)
);
