CREATE TABLE users (id ${id}, email varchar(100) NOT NULL UNIQUE);
CREATE TABLE orders (id ${id}, user_id integer NOT NULL, status varchar(20) NOT NULL, created_at ${time} NOT NULL, FOREIGN KEY (user_id) REFERENCES users (id));
CREATE INDEX idx_user_created ON orders (user_id, created_at);
