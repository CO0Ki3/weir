-- Every order is sorted before the first 20 are known.
select top (20) [id] from [orders] order by [status], [created_at];
