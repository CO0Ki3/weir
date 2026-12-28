create table t (id int not null primary key, g int not null, a int, b int, s varchar(40), d datetime2, j nvarchar(max));
create table c (id int not null primary key, t_id int not null, n int, name varchar(40));
create index ig on t (g);
create index iga on t (g, a);
create index ict on c (t_id);
