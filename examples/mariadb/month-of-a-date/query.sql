-- MariaDB turns date() and year() into a range on the column, but not month().
select id from orders where month(created_at) = 12;
