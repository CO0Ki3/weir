-- `email` is unique, but PostgreSQL accepts this only for a primary key.
select email, nickname, count(*)
from users
group by email;
