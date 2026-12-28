CREATE TABLE orders (
  id int NOT NULL PRIMARY KEY,
  user_id int NOT NULL,
  status varchar(20) NOT NULL
);
CREATE INDEX idx_user ON orders (user_id);
CREATE VIEW paid_orders AS SELECT id, user_id FROM orders WHERE status = 'PAID';
