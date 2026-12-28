-- +goose Up
CREATE TABLE users (id int AUTO_INCREMENT PRIMARY KEY, email varchar(100) NOT NULL UNIQUE);
CREATE TABLE orders (id int AUTO_INCREMENT PRIMARY KEY, user_id integer NOT NULL, status varchar(20) NOT NULL, created_at datetime(3) NOT NULL, FOREIGN KEY (user_id) REFERENCES users (id));
CREATE INDEX idx_user_created ON orders (user_id, created_at);
