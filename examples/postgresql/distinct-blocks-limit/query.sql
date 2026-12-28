-- MySQL stops at the fifth distinct value. PostgreSQL reads every order first.
select distinct status from orders limit 5;
