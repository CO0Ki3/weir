-- No index starts with `status`, so every order is read.
select [id] from [orders] where [status] = 'REFUNDED';
