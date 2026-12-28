-- The driver sends text as nvarchar, so SQL Server converts every `code`.
-- This happens with collations that start with SQL_, the default in many regions.
-- Declare the parameter as varchar, or the column as nvarchar.
-- params: @p0 nvarchar(4000)
select [id] from [orders] where [code] = @p0;
