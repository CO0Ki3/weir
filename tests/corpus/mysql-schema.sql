create table t (id int not null primary key, g int not null, a int, b int, s varchar(40), d datetime, j json, key ig (g), key iga (g,a), fulltext key ft (s));
create table c (id int not null primary key, t_id int not null, n int, name varchar(40), key ict (t_id));
create table u (id int not null, t_id int not null);
