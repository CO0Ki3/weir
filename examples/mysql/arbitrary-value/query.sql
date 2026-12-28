-- Each user has many orders. Which `status` is returned is up to the server.
select user_id, status, count(*)
from orders
group by user_id;
