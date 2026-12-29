create table events (id bigint not null, created_on date not null, user_id bigint not null)
partition by range (created_on);
create table events_2025 (id bigint not null, created_on date not null, user_id bigint not null);
create table events_2026 (id bigint not null, created_on date not null, user_id bigint not null);
create table events_2027 (id bigint not null, created_on date not null, user_id bigint not null);
alter table only events attach partition events_2025 for values from ('2025-01-01') to ('2026-01-01');
alter table only events attach partition events_2026 for values from ('2026-01-01') to ('2027-01-01');
alter table only events attach partition events_2027 for values from ('2027-01-01') to ('2028-01-01');
alter table only events add constraint events_pkey primary key (id, created_on);
create index events_user on only events using btree (user_id);
