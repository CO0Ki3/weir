-- Every order is grouped before the first 10 users are known.
select user_id, sum(total) as spent
from orders
group by user_id
order by spent desc
limit 10;
