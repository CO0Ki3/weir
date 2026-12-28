CREATE TABLE orders (
  id int PRIMARY KEY,
  user_id int NOT NULL,
  status varchar(20) NOT NULL,
  created_at timestamp NOT NULL
);
CREATE INDEX idx_user_created ON orders (user_id, created_at);
CREATE INDEX idx_created ON orders (created_at);
