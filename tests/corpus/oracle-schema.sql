create table "T" ("ID" number(10,0) not null, "G" number(10,0) not null, "A" number(10,0), "B" number(10,0), "S" varchar2(40), "D" date, "J" clob);
create table "C" ("ID" number(10,0) not null, "T_ID" number(10,0) not null, "N" number(10,0), "NAME" varchar2(40));
alter table "T" add constraint "T_PK" primary key ("ID");
alter table "C" add constraint "C_PK" primary key ("ID");
create index "IG" on "T" ("G");
create index "IGA" on "T" ("G", "A");
create index "ICT" on "C" ("T_ID");
