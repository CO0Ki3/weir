-- MySQL cannot compare the two columns once their collations differ.
select i.id
from users u
join invitations i on i.email = u.email
where u.id = 7;
