-- Every level of the tree looks for its children. Without an index on parent_id,
-- each of these lookups reads the whole table.
with recursive tree as (
  select id, name from categories where id = 1
  union all
  select c.id, c.name from categories c join tree on c.parent_id = tree.id
)
select id, name from tree;
