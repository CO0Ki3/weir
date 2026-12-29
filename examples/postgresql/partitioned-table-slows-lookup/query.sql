select id, created_on from events where user_id = $1;

select id from events where user_id = $1 and created_on >= $2;
