-- The shorter index still finds the user, but no longer in order of time.
select top (20) [id] from [orders] where [user_id] = 7 order by [created_at] desc;
