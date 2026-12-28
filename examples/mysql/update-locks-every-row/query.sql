-- Without an index on `status`, InnoDB locks each order it looks at.
update orders set status = 'EXPIRED' where status = 'PENDING';
