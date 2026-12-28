-- No index starts with `status`, so every order is read.
select id, total from orders where status = 'REFUNDED';
