-- Every level of the tree looks for its children by parent_id.
select id, name, level
from categories
start with id = 1
connect by prior id = parent_id;
