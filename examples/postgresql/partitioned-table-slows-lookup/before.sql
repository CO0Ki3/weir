create table events (id bigint not null, created_on date not null, user_id bigint not null);
alter table only events add constraint events_pkey primary key (id);
create index events_user on events using btree (user_id);
