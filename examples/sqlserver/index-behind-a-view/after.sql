CREATE TABLE orders (
  id int NOT NULL PRIMARY KEY,
  user_id int NOT NULL,
  status varchar(20) NOT NULL
);
CREATE VIEW paid_orders AS SELECT id, user_id FROM orders WHERE status = 'PAID';
