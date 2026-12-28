CREATE TABLE users (
  id INTEGER PRIMARY KEY,
  email TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL
);
CREATE TABLE orders (
  id INTEGER PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users (id),
  status TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX idx_name ON users (name);
CREATE INDEX idx_user_created ON orders (user_id, created_at);
