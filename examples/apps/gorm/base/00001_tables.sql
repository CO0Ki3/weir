-- +goose Up
CREATE TABLE users (id serial PRIMARY KEY, email varchar(100) NOT NULL UNIQUE);
CREATE TABLE orders (id serial PRIMARY KEY, user_id integer NOT NULL REFERENCES users (id), status varchar(20) NOT NULL, created_at timestamptz NOT NULL);
CREATE INDEX idx_user_created ON orders (user_id, created_at);
