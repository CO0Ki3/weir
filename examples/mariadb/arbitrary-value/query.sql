-- MariaDB runs this by default and returns the status of some order.
select user_id, status, count(*)
from orders
group by user_id;
