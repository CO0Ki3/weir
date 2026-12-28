-- The hint still uses the old name, so MySQL rejects the query.
select id from orders force index (idx_user_created) where user_id = 7;
