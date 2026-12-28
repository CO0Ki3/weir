-- Runs once per user and scans every payment each time.
select u.id, (select max(p.amount) from payments p where p.user_id = u.id) as largest
from users u
where u.id < 100;
